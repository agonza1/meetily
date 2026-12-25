use super::timeline::Timeline;
use std::{path::Path, process::Stdio, time::Duration};
use tokio::{io::AsyncReadExt, process::Command, time::Instant};
use tokio_util::sync::CancellationToken;

const RTTM_FILE_ID: &str = "meeting";
const MAX_RTTM_BYTES: usize = 16 * 1024 * 1024;
const MAX_ANALYSIS_TIME: Duration = Duration::from_secs(15 * 60);

#[derive(Debug, PartialEq, Eq)]
pub(super) enum AnalysisError {
    Cancelled,
    TimedOut,
    WorkerFailed,
    OutputTooLarge,
    InvalidOutput,
}

/// The caller supplies a verified local pack and PCM on the saved-audio clock.
pub(super) async fn analyze(
    helper: &Path,
    model_dir: &Path,
    audio: &Path,
    duration: f64,
    cancel: &CancellationToken,
    progress: impl FnMut(Duration),
) -> Result<Timeline, AnalysisError> {
    if ![helper, model_dir, audio].iter().all(|path| path.is_absolute()) {
        return Err(AnalysisError::WorkerFailed);
    }
    let mut command = Command::new(helper);
    command
        .args(["diarize", "--mode", "cpu", "--model-dir"])
        .arg(model_dir)
        .args(["--file-id", RTTM_FILE_ID, "--"])
        .arg(audio)
        .env_clear()
        .env("HF_HUB_OFFLINE", "1");
    let bytes = capture(command, cancel, MAX_ANALYSIS_TIME, progress).await?;
    let rttm = std::str::from_utf8(&bytes).map_err(|_| AnalysisError::InvalidOutput)?;
    audio_timeline(rttm, duration)
}

pub(super) fn audio_timeline(rttm: &str, duration: f64) -> Result<Timeline, AnalysisError> {
    if !duration.is_finite() || duration <= 0.0 {
        return Err(AnalysisError::InvalidOutput);
    }
    let timeline = Timeline::from_rttm(rttm, RTTM_FILE_ID).map_err(|_| AnalysisError::InvalidOutput)?;
    let rate = f64::from(super::super::decoder::BATCH_SAMPLE_RATE);
    let audio_end = (duration * rate).round() as u64;
    if timeline.turns().iter().all(|turn| turn.end <= audio_end) {
        return Ok(timeline);
    }

    // Speakrs v0.8.1 CPU analyzes ten-second windows at one-second steps,
    // zero-padding the final window. Allow its padded tail and clip to real audio.
    let padded_duration = if duration <= 10.0 { 10.0 } else { duration.floor() + 1.0 };
    let output_limit = ((padded_duration + 0.1) * rate).round() as u64;
    if timeline.turns().iter().any(|turn| turn.end > output_limit) {
        return Err(AnalysisError::InvalidOutput);
    }
    let mut turns = timeline.turns().to_vec();
    turns.retain(|turn| turn.start < audio_end);
    for turn in &mut turns {
        turn.end = turn.end.min(audio_end);
    }
    Ok(Timeline::from_turns(turns))
}

pub(super) async fn capture(
    mut command: Command,
    cancel: &CancellationToken,
    timeout: Duration,
    mut progress: impl FnMut(Duration),
) -> Result<Vec<u8>, AnalysisError> {
    if cancel.is_cancelled() {
        return Err(AnalysisError::Cancelled);
    }
    let mut child = command
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| AnalysisError::WorkerFailed)?;
    let mut stdout = child
        .stdout
        .take()
        .expect("the helper was spawned with piped stdout")
        .take((MAX_RTTM_BYTES + 1) as u64);

    let started = Instant::now();
    let mut heartbeat = tokio::time::interval(Duration::from_secs(1));
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let result = {
        let collect = async {
            let mut bytes = Vec::new();
            stdout
                .read_to_end(&mut bytes)
                .await
                .map_err(|_| AnalysisError::WorkerFailed)?;
            if bytes.len() > MAX_RTTM_BYTES {
                return Err(AnalysisError::OutputTooLarge);
            }
            let status = child.wait().await.map_err(|_| AnalysisError::WorkerFailed)?;
            if !status.success() {
                return Err(AnalysisError::WorkerFailed);
            }
            Ok(bytes)
        };
        let deadline = tokio::time::sleep_until(started + timeout);
        tokio::pin!(collect, deadline);
        loop {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => break Err(AnalysisError::Cancelled),
                _ = &mut deadline => break Err(AnalysisError::TimedOut),
                result = &mut collect => break result,
                _ = heartbeat.tick() => progress(started.elapsed()),
            }
        }
    };
    if result.is_err() {
        // The pinned CPU helper uses threads, not subprocesses. Reap it before retry.
        let _ = child.start_kill();
        child.wait().await.map_err(|_| AnalysisError::WorkerFailed)?;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn padded_speaker_turns_stop_at_the_last_audio_sample() {
        let timeline = audio_timeline(concat!(
            "SPEAKER meeting 1 10 1 <NA> <NA> earlier <NA> <NA>\n",
            "SPEAKER meeting 1 123 2.969094 <NA> <NA> last <NA> <NA>\n",
            "SPEAKER meeting 1 125.1 0.2 <NA> <NA> padding <NA> <NA>\n",
        ), 125.0).unwrap();
        let turns = timeline.turns();
        assert_eq!(turns.len(), 2);
        assert_eq!((turns[0].start, turns[0].end), (160_000, 176_000));
        assert_eq!((turns[1].start, turns[1].end), (1_968_000, 2_000_000));
        assert_eq!(turns[1].speaker, "last");

        let short = audio_timeline(
            "SPEAKER meeting 1 0.1 0.7 <NA> <NA> last <NA> <NA>\n", 0.573,
        ).unwrap();
        assert_eq!(short.turns()[0].end, 9168);
        assert!(matches!(audio_timeline(
            "SPEAKER meeting 1 123 4 <NA> <NA> bad <NA> <NA>\n", 125.0,
        ), Err(AnalysisError::InvalidOutput)));
    }

    #[tokio::test]
    async fn accepts_output_only_on_successful_exit() {
        for status in ["0", "1"] {
            let mut command = Command::new("/bin/sh");
            command.args(["-c", "printf 'result'; exit \"$1\"", "sh", status]);
            let result = capture(command, &CancellationToken::new(), Duration::from_secs(5), |_| {})
                .await;
            if status == "0" {
                assert_eq!(result.unwrap(), b"result");
            } else {
                assert_eq!(result.unwrap_err(), AnalysisError::WorkerFailed);
            }
        }
    }

    #[tokio::test]
    async fn cancel_and_deadline_end_the_worker() {
        for requested in [true, false] {
            let cancel = CancellationToken::new();
            let mut command = Command::new("/bin/sleep");
            command.arg("10");
            let result = capture(command, &cancel, Duration::from_secs(1), |_| {
                if requested {
                    cancel.cancel();
                }
            })
            .await;
            assert_eq!(
                result.unwrap_err(),
                if requested { AnalysisError::Cancelled } else { AnalysisError::TimedOut },
            );
        }
    }
}
