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
    let timeline = Timeline::from_rttm(rttm, RTTM_FILE_ID).map_err(|_| AnalysisError::InvalidOutput)?;
    if timeline.turns().iter().any(|turn| turn.end as f64 / 16000.0 > duration + 0.1) {
        return Err(AnalysisError::InvalidOutput);
    }
    Ok(timeline)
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
