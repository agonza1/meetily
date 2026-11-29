use super::{assets, timeline::{Attribution, Timeline}, worker, SpeakerText, Turn, WordTime};
use crate::{api::api::MeetingTranscript, state::AppState};
use anyhow::{anyhow, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use std::{collections::{BTreeMap, BTreeSet}, os::unix::fs::MetadataExt, path::{Path, PathBuf}, sync::Mutex, time::Duration};
use tauri::{AppHandle, Emitter, Manager, Runtime, State};
use tokio_util::sync::CancellationToken;

const NO_AUDIO: &str = "No saved audio is available for this meeting.";
const MAX_SECONDS: u64 = 7200;
const PCM_BYTES_PER_SECOND: u64 = 16000 * 4;

#[derive(Clone, Serialize)]
struct Progress {
    meeting_id: String,
    stage: &'static str,
    current: u64,
    total: Option<u64>,
    error: Option<String>,
}

struct Job {
    cancel: CancellationToken,
    progress: Progress,
}

static ACTIVE: Mutex<Option<Job>> = Mutex::new(None);
static LAST: Mutex<Option<Progress>> = Mutex::new(None);
struct JobGuard;
impl Drop for JobGuard {
    fn drop(&mut self) { ACTIVE.lock().unwrap().take(); }
}

#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
struct AudioIdentity {
    name: String,
    device: u64,
    inode: u64,
    bytes: u64,
    modified: i64,
    modified_ns: i64,
}

fn identify_file(path: &Path) -> Result<AudioIdentity> {
    let meta = std::fs::metadata(path)?;
    ensure!(meta.is_file() && meta.len() > 0, NO_AUDIO);
    Ok(AudioIdentity {
        name: path.file_name().context(NO_AUDIO)?.to_string_lossy().into_owned(),
        device: meta.dev().into(), inode: meta.ino(), bytes: meta.len(),
        modified: meta.mtime(), modified_ns: meta.mtime_nsec(),
    })
}

#[derive(Serialize, Deserialize)]
struct Analysis {
    version: String,
    audio: AudioIdentity,
    turns: Vec<Turn>,
    names: BTreeMap<String, String>,
    next_id: u32,
}

#[derive(Serialize)]
pub(crate) struct SpeakerState {
    available: bool,
    installed: bool,
    automatic: bool,
    aligned: bool,
    speakers: BTreeMap<String, String>,
    turns: Vec<Turn>,
    job: Option<Progress>,
}

async fn meeting(pool: &SqlitePool, id: &str) -> Result<(Option<String>, Option<String>, Option<String>)> {
    Ok(sqlx::query_as("SELECT m.folder_path, m.speaker_audio_clock, a.analysis FROM meetings m LEFT JOIN meeting_speaker_analysis a ON a.meeting_id = m.id WHERE m.id = ?")
        .bind(id).fetch_one(pool).await?)
}

fn audio_path(folder: Option<&str>) -> Result<PathBuf> {
    let folder = Path::new(folder.context(NO_AUDIO)?);
    ensure!(folder.is_absolute() && folder.is_dir(), NO_AUDIO);
    super::super::retranscription::find_audio_file(folder).map_err(|_| anyhow!(NO_AUDIO))
}

fn pack_path<R: Runtime>(app: &AppHandle<R>) -> Result<PathBuf> {
    Ok(app.path().app_local_data_dir()?.join("speaker-models").join(assets::PACK))
}

fn trusted_clock(folder: Option<&str>, clock: Option<&str>) -> bool {
    if clock == Some("saved") { return true; }
    // Legacy import and retranscription rows use the decoded file clock. Live
    // VAD timestamps can drift against concatenated AAC checkpoints.
    folder.and_then(|path| std::fs::File::open(Path::new(path).join("metadata.json")).ok())
        .and_then(|file| serde_json::from_reader::<_, serde_json::Value>(std::io::Read::take(file, 256 * 1024)).ok())
        .is_some_and(|v| v["source"] == "import" || v["source"] == "retranscription" || v["retranscribed_at"].is_string())
}

fn read_analysis(json: Option<&str>) -> Option<Analysis> {
    json.and_then(|s| serde_json::from_str(s).ok())
}

async fn automatic(pool: &SqlitePool) -> Result<bool> {
    Ok(sqlx::query_scalar("SELECT analyze_after_save FROM speaker_preferences WHERE id = 1")
        .fetch_optional(pool).await?.unwrap_or(false))
}

#[tauri::command]
pub(crate) async fn speaker_state<R: Runtime>(app: AppHandle<R>, state: State<'_, AppState>, meeting_id: String) -> Result<SpeakerState, String> {
    let pool = state.db_manager.pool();
    let (folder, clock, json) = meeting(pool, &meeting_id).await.map_err(public_error)?;
    let audio = audio_path(folder.as_deref()).and_then(|path| identify_file(&path)).ok();
    let analysis = read_analysis(json.as_deref()).filter(|a| Some(&a.audio) == audio.as_ref());
    let (speakers, turns) = analysis.map_or_else(Default::default, |a| {
        let ids: BTreeSet<_> = a.turns.iter().map(|turn| turn.speaker.as_str()).collect();
        let names = a.names.into_iter().filter(|(id, _)| ids.contains(id.as_str())).collect();
        (names, a.turns)
    });
    Ok(SpeakerState {
        available: audio.is_some(), installed: pack_path(&app).is_ok_and(|p| assets::looks_installed(&p)),
        automatic: automatic(pool).await.map_err(public_error)?, aligned: trusted_clock(folder.as_deref(), clock.as_deref()),
        speakers, turns, job: ACTIVE.lock().unwrap().as_ref().map(|j| j.progress.clone())
            .or_else(|| LAST.lock().unwrap().as_ref().filter(|job| job.meeting_id == meeting_id).cloned()),
    })
}

#[tauri::command]
pub(crate) async fn speaker_set_automatic(state: State<'_, AppState>, enabled: bool) -> Result<(), String> {
    sqlx::query("INSERT INTO speaker_preferences (id, analyze_after_save) VALUES (1, ?) ON CONFLICT(id) DO UPDATE SET analyze_after_save = excluded.analyze_after_save")
        .bind(enabled).execute(state.db_manager.pool()).await.map_err(|_| "Could not save speaker preferences".to_string())?;
    Ok(())
}

fn public_error(e: anyhow::Error) -> String {
    if e.downcast_ref::<sqlx::Error>().is_some() {
        log::warn!("Local speaker database operation failed: {e}");
        return "Could not access saved speaker labels. Try again.".into();
    }
    e.to_string()
}

#[tauri::command]
pub(crate) async fn speaker_start<R: Runtime>(app: AppHandle<R>, meeting_id: String) -> Result<(), String> {
    start(app, meeting_id, true).map_err(public_error)
}

pub(crate) fn after_save<R: Runtime>(app: AppHandle<R>, meeting_id: String) {
    tauri::async_runtime::spawn(async move {
        let Some(state) = app.try_state::<AppState>() else { return; };
        if automatic(state.db_manager.pool()).await.unwrap_or(false)
            && pack_path(&app).is_ok_and(|p| assets::looks_installed(&p)) {
            let _ = start(app.clone(), meeting_id, false);
        }
    });
}

#[tauri::command]
pub(crate) fn speaker_cancel(meeting_id: String) {
    if let Some(job) = ACTIVE.lock().unwrap().as_ref().filter(|j| j.progress.meeting_id == meeting_id) {
        job.cancel.cancel();
    }
}

pub(crate) fn yield_to_transcription() {
    if let Some(job) = ACTIVE.lock().unwrap().as_ref() { job.cancel.cancel(); }
}

fn publish<R: Runtime>(app: &AppHandle<R>, id: &str, stage: &'static str, current: u64, total: Option<u64>, error: Option<String>) {
    let progress = Progress { meeting_id: id.to_owned(), stage, current, total, error };
    if let Some(job) = ACTIVE.lock().unwrap().as_mut() { job.progress = progress.clone(); }
    let _ = app.emit("speaker-progress", &progress);
}

fn start<R: Runtime>(app: AppHandle<R>, id: String, allow_download: bool) -> Result<()> {
    let cancel = CancellationToken::new();
    {
        let mut active = ACTIVE.lock().unwrap();
        ensure!(active.is_none(), "Another speaker analysis is already running.");
        *active = Some(Job { cancel: cancel.clone(), progress: Progress { meeting_id: id.clone(), stage: "preparing", current: 0, total: None, error: None } });
    }
    let guard = JobGuard;
    tauri::async_runtime::spawn(async move {
        let result = run(&app, &id, allow_download, &cancel).await;
        let progress = Progress { meeting_id: id, stage: match &result {
            Ok(()) => "complete", Err(_) if cancel.is_cancelled() => "cancelled", Err(_) => "failed",
        }, current: 0, total: None, error: if cancel.is_cancelled() { None } else { result.err().map(public_error) } };
        *LAST.lock().unwrap() = Some(progress.clone());
        drop(guard);
        let _ = app.emit("speaker-progress", &progress);
    });
    Ok(())
}

async fn run<R: Runtime>(app: &AppHandle<R>, id: &str, allow_download: bool, cancel: &CancellationToken) -> Result<()> {
    use super::super::{common::acquire_engine_lifecycle_lock, import::is_import_in_progress, recording_commands::recording_or_stopping, retranscription::is_retranscription_in_progress};
    let _engine_guard = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(anyhow!("Speaker analysis cancelled")),
        lock = acquire_engine_lifecycle_lock() => lock,
    };
    ensure!(!recording_or_stopping() && !is_import_in_progress() && !is_retranscription_in_progress(), "Wait for recording or transcription to finish, then retry speaker analysis.");
    let state = app.state::<AppState>();
    let pool = state.db_manager.pool();
    let (folder, _, _) = meeting(pool, id).await?;
    let audio = audio_path(folder.as_deref())?;
    let identity = identify_file(&audio).map_err(|_| anyhow!(NO_AUDIO))?;
    let pack = pack_path(app)?;
    assets::prepare(&pack, allow_download, cancel, |done, total| publish(app, id, "downloading", done, Some(total), None)).await
        .map_err(|e| { log::warn!("Local speaker pack setup failed: {e}"); anyhow!("Could not verify or download the local speaker pack. Check your connection and retry.") })?;

    let scratch = tempfile::tempdir_in(pack.parent().context("Speaker cache unavailable")?)?;
    let pcm = scratch.path().join("audio.wav");
    let duration = decode(&audio, &pcm, cancel, |elapsed| publish(app, id, "decoding", elapsed.as_secs(), None, None)).await?;
    let timeline = worker::analyze(&pack.join("speakrs"), &pack, &pcm, duration, cancel, |elapsed| {
        publish(app, id, "analyzing", elapsed.as_secs(), None, None);
    }).await.map_err(worker_error)?;
    ensure!(!timeline.turns().is_empty(), "No speakers were detected. Existing labels were kept.");
    ensure!(!cancel.is_cancelled(), "Speaker analysis cancelled");

    // Obtain the write lock before reading names. A rename that completed while
    // inference was running must be included in the result, not overwritten.
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let (current_folder, prev): (Option<String>, Option<String>) = sqlx::query_as("SELECT m.folder_path, a.analysis FROM meetings m LEFT JOIN meeting_speaker_analysis a ON a.meeting_id = m.id WHERE m.id = ?")
        .bind(id).fetch_one(&mut *tx).await?;
    ensure!(current_folder == folder && audio_path(current_folder.as_deref()).and_then(|p| identify_file(&p)).ok().as_ref() == Some(&identity), "Saved audio changed. Reopen the meeting and retry.");
    let analysis = stabilize(identity, timeline.turns(), read_analysis(prev.as_deref()));
    sqlx::query("INSERT INTO meeting_speaker_analysis (meeting_id, analysis) VALUES (?, ?) ON CONFLICT(meeting_id) DO UPDATE SET analysis = excluded.analysis")
        .bind(id).bind(serde_json::to_string(&analysis)?).execute(&mut *tx).await?;
    ensure!(!cancel.is_cancelled(), "Speaker analysis cancelled");
    tx.commit().await?;
    Ok(())
}

async fn decode(audio: &Path, wav: &Path, cancel: &CancellationToken, progress: impl FnMut(Duration)) -> Result<f64> {
    let ffmpeg = super::super::ffmpeg::find_local_ffmpeg_path().context("Local audio decoder unavailable")?;
    let mut command = tokio::process::Command::new(ffmpeg);
    command.args(["-nostdin", "-v", "error", "-xerror", "-protocol_whitelist", "file", "-i"]).arg(audio)
        .args(["-map", "0:a:0", "-ac", "1", "-ar", "16000", "-c:a", "pcm_f32le", "-t", "7201", "-f", "wav"]).arg(wav);
    worker::capture(command, cancel, Duration::from_secs(120), progress).await.map_err(worker_error)?;
    let bytes = tokio::fs::metadata(wav).await?.len();
    ensure!(bytes <= MAX_SECONDS * PCM_BYTES_PER_SECOND + 256, "Speaker analysis supports recordings up to two hours.");
    Ok(bytes as f64 / PCM_BYTES_PER_SECOND as f64)
}

fn worker_error(error: worker::AnalysisError) -> anyhow::Error {
    use worker::AnalysisError::*;
    anyhow!(match error {
        Cancelled => "Speaker analysis cancelled.",
        TimedOut => "Local speaker analysis timed out. Your recording, text and prior labels were kept.",
        _ => "Local speaker analysis failed. Your recording, text and prior labels were kept.",
    })
}

fn stabilize(audio: AudioIdentity, new_turns: &[Turn], previous: Option<Analysis>) -> Analysis {
    let previous = previous.filter(|a| a.audio == audio);
    let signature = |turns: &[Turn]| {
        let mut by_id: BTreeMap<String, Vec<(u64, u64)>> = BTreeMap::new();
        for t in turns { by_id.entry(t.speaker.clone()).or_default().push((t.start, t.end)); }
        by_id
    };
    let new_signatures = signature(new_turns);
    let mut new_counts = BTreeMap::new();
    for intervals in new_signatures.values() { *new_counts.entry(intervals).or_insert(0) += 1; }
    let mut old_by_signature: BTreeMap<_, Vec<_>> = BTreeMap::new();
    if let Some(old) = previous.as_ref() {
        for (id, intervals) in signature(&old.turns) { old_by_signature.entry(intervals).or_default().push(id); }
    }
    let mut next_id = previous.as_ref().map_or(1, |a| a.next_id);
    let mut names = previous.map_or_else(BTreeMap::new, |a| a.names);
    let mut used = BTreeSet::new();
    let mut mapping = BTreeMap::<&str, String>::new();
    let mut turns = Vec::with_capacity(new_turns.len());
    for t in new_turns {
        let id = mapping.entry(&t.speaker).or_insert_with(|| {
            let intervals = &new_signatures[&t.speaker];
            if let Some(ids) = old_by_signature.get(intervals).filter(|ids| ids.len() == 1) {
                if new_counts[intervals] == 1 && used.insert(ids[0].clone()) {
                    return ids[0].clone();
                }
            }
            let id = format!("speaker-{next_id}");
            names.insert(id.clone(), format!("Speaker {next_id}"));
            next_id += 1;
            id
        });
        turns.push(Turn { speaker: id.clone(), ..t.clone() });
    }
    Analysis { version: assets::PACK.into(), audio, turns, names, next_id }
}

#[tauri::command]
pub(crate) async fn speaker_rename(state: State<'_, AppState>, meeting_id: String, speaker_id: String, name: String) -> Result<(), String> {
    async fn rename(pool: &SqlitePool, meeting_id: &str, speaker_id: &str, name: &str) -> Result<()> {
        let name = name.trim();
        ensure!(!name.is_empty() && name.chars().count() <= 80 && !name.chars().any(char::is_control), "Enter a speaker name of 1 to 80 characters.");
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
        let json: Option<String> = sqlx::query_scalar("SELECT analysis FROM meeting_speaker_analysis WHERE meeting_id = ?")
            .bind(meeting_id).fetch_optional(&mut *tx).await?;
        let mut analysis = read_analysis(json.as_deref()).context("No saved speakers for this meeting.")?;
        ensure!(analysis.turns.iter().any(|turn| turn.speaker == speaker_id), "This speaker is no longer in the current analysis.");
        analysis.names.insert(speaker_id.into(), name.into());
        sqlx::query("UPDATE meeting_speaker_analysis SET analysis = ? WHERE meeting_id = ?")
            .bind(serde_json::to_string(&analysis)?).bind(meeting_id).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }
    rename(state.db_manager.pool(), &meeting_id, &speaker_id, &name).await.map_err(public_error)
}

pub(crate) async fn decorate(pool: &SqlitePool, id: &str, rows: &mut [MeetingTranscript]) -> Result<()> {
    if rows.is_empty() { return Ok(()); }
    let (folder, clock, json) = meeting(pool, id).await?;
    let Some(analysis) = read_analysis(json.as_deref()) else { return Ok(()); };
    if audio_path(folder.as_deref()).and_then(|p| identify_file(&p)).ok().as_ref() != Some(&analysis.audio) { return Ok(()); }
    let aligned = trusted_clock(folder.as_deref(), clock.as_deref());
    let timeline = Timeline::from_turns(analysis.turns);
    let times: BTreeMap<String, String> = if aligned {
        let ids = serde_json::to_string(&rows.iter().map(|row| &row.id).collect::<Vec<_>>())?;
        sqlx::query_as("SELECT id, speaker_word_times FROM transcripts WHERE meeting_id = ? AND speaker_word_times IS NOT NULL AND id IN (SELECT value FROM json_each(?))")
            .bind(id).bind(ids).fetch_all(pool).await?.into_iter().collect()
    } else { BTreeMap::new() };
    for row in rows {
        let times: Option<super::TextBoundWordTimes> = times.get(&row.id).and_then(|raw| serde_json::from_str(raw).ok());
        let words = times.as_ref().and_then(|times| times.for_text(&row.text));
        let bounds = aligned.then(|| row.audio_start_time.zip(row.audio_end_time)).flatten();
        row.speaker_text = Some(annotate(&timeline, &analysis.names, &row.text, bounds, words));
    }
    Ok(())
}

fn annotate(timeline: &Timeline, names: &BTreeMap<String, String>, text: &str, bounds: Option<(f64, f64)>, words: Option<&[WordTime]>) -> Vec<SpeakerText> {
    let label = |attr: Attribution<'_>| match attr {
        Attribution::Speaker(id) => names.get(id).cloned().unwrap_or_else(|| "Unknown".into()),
        Attribution::Overlap => "Overlap".into(),
        Attribution::Unknown => "Unknown".into(),
    };
    if let (Some((start, end)), Some(words)) = (bounds, words) {
        if words.first().is_some_and(|word| word.byte == 0)
            && words.iter().all(|w| w.byte < text.len() && text.is_char_boundary(w.byte) && (start..end).contains(&(w.sample as f64 / 16000.0)))
            && words.windows(2).all(|w| w[0].byte < w[1].byte && w[0].sample <= w[1].sample) {
            let mut groups: Vec<SpeakerText> = Vec::new();
            for (i, word) in words.iter().enumerate() {
                let at = word.sample as f64 / 16000.0;
                let word_end = words.get(i + 1).map_or(text.len(), |w| w.byte);
                // Start-only clocks are uncertain around a turn; this is a probe, not a word end.
                let name = label(timeline.attribute((at - 0.04).max(0.0), (at + 0.08).min(end)));
                let part = &text[word.byte..word_end];
                if let Some(last) = groups.last_mut().filter(|last| last.label == name) { last.text.push_str(part); }
                else { groups.push(SpeakerText { label: name, text: part.into() }); }
            }
            return groups;
        }
    }
    vec![SpeakerText { label: label(bounds.map_or(Attribution::Unknown, |(start, end)| timeline.attribute(start, end))), text: text.into() }]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn glossary_rewrite_in_authoritative_save_preserves_neighbor_attribution() {
        use crate::{audio::diarization::TextBoundWordTimes, database::repositories::transcript::{MlxFinalizedRecording, PendingMlxFinal, TranscriptsRepository}};

        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        let folder = tempfile::tempdir().unwrap();
        let audio = folder.path().join("audio.wav");
        std::fs::write(&audio, b"file identity fixture, never decoded").unwrap();
        let transcript = folder.path().join("transcripts.json");
        std::fs::write(&transcript, br#"{"segments":[{"text":"Live caption"}]}"#).unwrap();
        let corrected = "Acme Corporation ships";
        let mut tx = pool.begin().await.unwrap();
        let rule: crate::glossary::Remember = serde_json::from_value(serde_json::json!({
            "heardAs": "Acme", "corrected": "Acme Corporation", "startByte": 0,
        })).unwrap();
        rule.validate_edit("Acme ships", corrected).unwrap();
        rule.insert(&mut tx).await.unwrap();
        let second_rule: crate::glossary::Remember = serde_json::from_value(serde_json::json!({
            "heardAs": "Acme Corporation", "corrected": "Should not cascade", "startByte": 0,
        })).unwrap();
        second_rule.insert(&mut tx).await.unwrap();
        tx.commit().await.unwrap();

        let mut segments = crate::audio::common::create_transcript_segments(&[
            ("Acme ships".into(), 1000.0, 4000.0),
            ("Next item".into(), 4000.0, 8000.0),
        ]);
        for (segment, samples) in segments.iter_mut().zip([[16000, 40000], [64000, 104000]]) {
            segment.speaker_word_times = Some(TextBoundWordTimes::new(&segment.text, vec![
                WordTime { byte: 0, sample: samples[0] }, WordTime { byte: 4, sample: samples[1] },
            ]));
        }
        let sources = serde_json::to_value(&segments).unwrap();
        let finalized = MlxFinalizedRecording::persist(&pool, folder.path(), segments).await.unwrap().unwrap();
        let (receipt, handoff) = finalized.handoff();
        assert_eq!(handoff[0].text, corrected);
        assert!(handoff[0].speaker_word_times.is_none());
        assert!(handoff[1].speaker_word_times.is_some());
        let bytes = std::fs::read(&transcript).unwrap();
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM meetings").fetch_one(&pool).await.unwrap();
        assert_eq!(count, 0);
        let pending = PendingMlxFinal::default();
        pending.publish(finalized);
        let id = pending.take(receipt, folder.path().to_str()).unwrap().save(&pool, "Fixture").await.unwrap();
        assert!(pending.take(receipt, folder.path().to_str()).is_none());
        assert_eq!(std::fs::read(transcript).unwrap(), bytes);
        let clock: String = sqlx::query_scalar("SELECT speaker_audio_clock FROM meetings WHERE id = ?")
            .bind(&id).fetch_one(&pool).await.unwrap();
        assert_eq!(clock, "saved");
        type Row = (String, String, String, f64, f64, f64, Option<String>);
        let stored: Vec<Row> = sqlx::query_as("SELECT id, transcript, timestamp, audio_start_time, audio_end_time, duration, speaker_word_times FROM transcripts WHERE meeting_id = ? ORDER BY audio_start_time")
            .bind(&id).fetch_all(&pool).await.unwrap();
        assert_eq!(stored.len(), 2);
        assert_eq!(stored[0].1, corrected);
        assert!(corrected.is_char_boundary(4) && stored[0].6.is_none());
        assert_eq!(stored[1].1, "Next item");
        assert!(stored[1].6.is_some());
        let exported: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        for (i, row) in stored.iter().enumerate() {
            let source = &sources[i];
            let output = &exported["segments"][i];
            assert_eq!(output["id"], source["id"]);
            assert_eq!(output["text"], row.1);
            assert_eq!(output["timestamp"], row.2);
            assert_eq!(output["timestamp"], source["timestamp"]);
            assert_eq!(output["audio_start_time"], row.3);
            assert_eq!(output["audio_end_time"], row.4);
            assert_eq!(output["duration"], row.5);
            for key in ["audio_start_time", "audio_end_time", "duration"] {
                assert_eq!(output[key], source[key]);
            }
        }

        let timeline = Timeline::from_rttm(concat!(
            "SPEAKER meeting 1 0 2 <NA> <NA> A <NA> <NA>\n",
            "SPEAKER meeting 1 2 4 <NA> <NA> B <NA> <NA>\n",
            "SPEAKER meeting 1 6 3 <NA> <NA> A <NA> <NA>\n",
        ), "meeting").unwrap();
        let analysis = stabilize(identify_file(&audio).unwrap(), timeline.turns(), None);
        sqlx::query("INSERT INTO meeting_speaker_analysis (meeting_id, analysis) VALUES (?, ?)")
            .bind(&id).bind(serde_json::to_string(&analysis).unwrap()).execute(&pool).await.unwrap();
        let mut rows: Vec<_> = stored.iter().map(|r| MeetingTranscript {
            id: r.0.clone(), text: r.1.clone(), timestamp: r.2.clone(),
            audio_start_time: Some(r.3), audio_end_time: Some(r.4), duration: Some(r.5), speaker_text: None,
        }).collect();
        decorate(&pool, &id, &mut rows).await.unwrap();
        let parts = |row: &MeetingTranscript| row.speaker_text.as_ref().unwrap().iter()
            .map(|part| (part.label.clone(), part.text.clone())).collect::<Vec<_>>();
        assert_eq!(parts(&rows[0]), [("Unknown".into(), corrected.into())]);
        assert_eq!(parts(&rows[1]), [("Speaker 2".into(), "Next".into()), ("Speaker 1".into(), " item".into())]);

        let mut tx = pool.begin().await.unwrap();
        assert!(TranscriptsRepository::update_text_in_transaction(&mut tx, &id, &rows[1].id, "Next item", "Next agenda item").await.unwrap());
        tx.commit().await.unwrap();
        let edited: Row = sqlx::query_as("SELECT id, transcript, timestamp, audio_start_time, audio_end_time, duration, speaker_word_times FROM transcripts WHERE id = ?")
            .bind(&rows[1].id).fetch_one(&pool).await.unwrap();
        assert_eq!(edited, (stored[1].0.clone(), "Next agenda item".into(), stored[1].2.clone(), 4.0, 8.0, 4.0, None));
        rows[1].text = edited.1;
        decorate(&pool, &id, &mut rows).await.unwrap();
        assert_eq!(parts(&rows[1]), [("Unknown".into(), "Next agenda item".into())]);
    }

    #[test]
    fn glossary_replacement_before_a_turn_falls_back_without_splitting_text() {
        let timeline = Timeline::from_rttm(concat!(
            "SPEAKER meeting 1 0 2 <NA> <NA> A <NA> <NA>\n",
            "SPEAKER meeting 1 2 3 <NA> <NA> B <NA> <NA>\n",
        ), "meeting").unwrap();
        let names = BTreeMap::from([("A".into(), "Alex".into()), ("B".into(), "Bea".into())]);
        let original = "Acme ships";
        let timing = crate::audio::diarization::TextBoundWordTimes::new(original, vec![
            WordTime { byte: 0, sample: 16000 },
            WordTime { byte: 4, sample: 40000 },
        ]);
        let bounds = Some((1.0, 4.0));
        let original_groups = annotate(&timeline, &names, original, bounds, timing.for_text(original));
        assert_eq!(original_groups.iter().map(|part| part.label.as_str()).collect::<Vec<_>>(), ["Alex", "Bea"]);

        let corrected = "Acme Corporation ships";
        let groups = annotate(&timeline, &names, corrected, bounds, timing.for_text(corrected));
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].label, "Unknown");
        assert_eq!(groups[0].text, corrected);
    }

    #[test]
    fn word_groups_leave_overlap_and_keep_the_exact_text() {
        let timeline = Timeline::from_rttm(concat!(
            "SPEAKER meeting 1 0 5 <NA> <NA> A <NA> <NA>\n",
            "SPEAKER meeting 1 4 5 <NA> <NA> B <NA> <NA>\n",
        ), "meeting").unwrap();
        let names = BTreeMap::from([("A".into(), "Alex".into()), ("B".into(), "Bea".into())]);
        let text = "Hello, bonjour friend.";
        let words = [WordTime { byte: 0, sample: 16000 }, WordTime { byte: 6, sample: 72000 }, WordTime { byte: 14, sample: 96000 }];
        let groups = annotate(&timeline, &names, text, Some((1.0, 9.0)), Some(&words));
        assert_eq!(groups.iter().map(|p| p.label.as_str()).collect::<Vec<_>>(), ["Alex", "Overlap", "Bea"]);
        assert_eq!(groups.iter().map(|p| p.text.as_str()).collect::<String>(), text);
        let edited = "Manually revised passage.";
        let groups = annotate(&timeline, &names, edited, Some((1.0, 9.0)), None);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].label, "Overlap");
        assert_eq!(groups[0].text, edited);
        assert_eq!(annotate(&timeline, &names, edited, None, None)[0].label, "Unknown");
    }

    #[test]
    fn retry_preserves_names_under_a_helper_label_permutation() {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), "audio").unwrap();
        let audio = identify_file(file.path()).unwrap();
        let mut turns = vec![Turn { start: 10, end: 400, speaker: "A".into() }, Turn { start: 500, end: 700, speaker: "B".into() }];
        let mut first = stabilize(audio.clone(), &turns, None);
        first.names.insert("speaker-1".into(), "Alex".into());
        turns[0].speaker = "B".into();
        turns[1].speaker = "A".into();
        let second = stabilize(audio, &turns, Some(first));
        assert_eq!(second.turns[0].speaker, "speaker-1");
        assert_eq!(second.names["speaker-1"], "Alex");
    }

    #[tokio::test]
    async fn migration_preserves_text_and_discards_edited_word_offsets() {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        sqlx::query("INSERT INTO meetings (id, title, created_at, updated_at) VALUES ('m', 'Meeting', 'now', 'now')").execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO transcripts (id, meeting_id, transcript, timestamp, audio_start_time, speaker_word_times) VALUES ('t', 'm', 'first', 'now', 24.0, '[]')").execute(&pool).await.unwrap();
        sqlx::query("UPDATE transcripts SET transcript = 'edited' WHERE id = 't'").execute(&pool).await.unwrap();
        let row: (String, f64, Option<String>) = sqlx::query_as("SELECT transcript, audio_start_time, speaker_word_times FROM transcripts WHERE id = 't'").fetch_one(&pool).await.unwrap();
        assert_eq!(row, ("edited".into(), 24.0, None));
    }

    #[tokio::test]
    #[ignore = "requires public synthetic fixtures and downloads the pinned pack into a temporary directory"]
    async fn pinned_cpu_pack_saved_audio_and_cancellation() {
        let fixtures = PathBuf::from(std::env::var_os("MEETILY_SPEAKER_FIXTURES").expect("set MEETILY_SPEAKER_FIXTURES"));
        let sandbox = tempfile::tempdir().unwrap();
        let pack = sandbox.path().join(assets::PACK);
        let cancel = CancellationToken::new();
        assets::prepare(&pack, true, &cancel, |_, _| {}).await.unwrap();
        assets::prepare(&pack, false, &cancel, |_, _| {}).await.unwrap();
        for (name, count) in [("two", 2), ("three", 3), ("overlap", 3)] {
            // A saved AAC recording and imported WAV both exercise the local decode path.
            let source = if name == "two" {
                let aac = sandbox.path().join("saved audio.mp4");
                let status = std::process::Command::new(super::super::super::ffmpeg::find_local_ffmpeg_path().unwrap())
                    .args(["-nostdin", "-v", "error", "-i"]).arg(fixtures.join("two.wav"))
                    .args(["-c:a", "aac"]).arg(&aac).status().unwrap();
                assert!(status.success());
                aac
            } else { fixtures.join(format!("{name}.wav")) };
            let wav = sandbox.path().join(format!("{name}.wav"));
            let duration = decode(&source, &wav, &cancel, |_| {}).await.unwrap();
            let timeline = worker::analyze(&pack.join("speakrs"), &pack, &wav, duration, &cancel, |_| {}).await.unwrap();
            assert_eq!(timeline.turns().iter().map(|t| &t.speaker).collect::<BTreeSet<_>>().len(), count);
            assert!(timeline.turns().windows(2).all(|w| w[0].start <= w[1].start));
            if name == "overlap" { assert_eq!(timeline.attribute(10.0, 10.2), Attribution::Overlap); }
        }
        let long = fixtures.join("long.wav");
        let result = worker::analyze(&pack.join("speakrs"), &pack, &long, 569.0, &cancel, |elapsed| {
            if elapsed.as_secs() >= 2 { cancel.cancel(); }
        }).await;
        assert_eq!(result.unwrap_err(), worker::AnalysisError::Cancelled);
    }
}
