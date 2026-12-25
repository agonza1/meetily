use super::{assets, echo, timeline::{Attribution, SourceSpan, Timeline}, worker, SpeakerKind, SpeakerText, Turn, WordTime};
use super::super::source_tracks;
use crate::{api::api::MeetingTranscript, state::AppState};
use anyhow::{anyhow, ensure, Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use serde::{Deserialize, Serialize};
use sqlx::{Executor, Sqlite, SqliteConnection, SqlitePool};
use std::{collections::{BTreeMap, BTreeSet, VecDeque}, os::unix::fs::MetadataExt, path::{Path, PathBuf}, sync::Mutex, time::Duration};
use tauri::{AppHandle, Emitter, Manager, Runtime, State};
use tokio_util::sync::CancellationToken;

#[path = "voice_memory.rs"]
mod voice_memory;
pub(crate) use voice_memory::*;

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
const MAX_PENDING: usize = 32;
const MAX_RECENT: usize = 128;

#[derive(Clone, PartialEq, Eq)]
struct SavedResult {
    id: String,
    row: String,
    audio: AudioIdentity,
    clock: AudioClock,
}

#[derive(Default)]
struct AutomaticQueue {
    pending: VecDeque<SavedResult>,
    recent: VecDeque<SavedResult>,
    draining: bool,
    opt_out_epoch: u64,
    admission_revision: u64,
}

impl AutomaticQueue {
    fn enqueue(&mut self, saved: SavedResult) -> std::result::Result<bool, SavedResult> {
        if self.recent.contains(&saved) { return Ok(false); }
        self.pending.retain(|item| item.id != saved.id);
        if self.pending.len() == MAX_PENDING { return Err(saved); }
        if self.recent.len() == MAX_RECENT { self.recent.pop_front(); }
        self.recent.push_back(saved.clone());
        self.pending.push_back(saved);
        self.admission_revision = self.admission_revision.wrapping_add(1);
        Ok(true)
    }
}

static AUTOMATIC_QUEUE: std::sync::LazyLock<Mutex<AutomaticQueue>> =
    std::sync::LazyLock::new(|| Mutex::new(AutomaticQueue::default()));
static PREFERENCES_WRITE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
// Count recording starts before they wait for the engine lock. Otherwise a
// start could yield to speakers just before a pending speaker job takes over.
static STARTING: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
pub(crate) struct RecordingStart;
impl Drop for RecordingStart {
    fn drop(&mut self) { STARTING.fetch_sub(1, std::sync::atomic::Ordering::SeqCst); }
}

pub(crate) fn recording_starting() -> RecordingStart {
    STARTING.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    yield_to_transcription();
    RecordingStart
}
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
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    assignments: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    cleared_assignments: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    passage_assignments: BTreeMap<String, BTreeMap<String, String>>,
    #[serde(default)]
    stream: Option<SpeechStream>,
    #[serde(default)]
    clock: Option<AudioClock>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source: Option<(AudioIdentity, Vec<SourceSpan>)>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    voice_reviews: BTreeMap<String, voice_memory::Review>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    voice_consent_revision: Option<uuid::Uuid>,
}

impl Analysis {
    fn visible_names(&self) -> BTreeMap<String, String> {
        let ids: BTreeSet<_> = self.turns.iter().map(|turn| &turn.speaker).chain(assigned_speakers(self)).collect();
        self.names.iter().filter(|(id, _)| ids.contains(id)).map(|(id, name)| (id.clone(), name.clone())).collect()
    }

    fn attachment_timeline(&self, folder: Option<&str>) -> Timeline {
        let spans = self.source.as_ref().filter(|(identity, _)| {
            folder.and_then(|dir| identify_file(&Path::new(dir).join(source_tracks::FILE_NAME)).ok())
                .as_ref() == Some(identity)
        }).map_or_else(Vec::new, |(_, spans)| spans.clone());
        Timeline::from_turns(self.turns.clone()).with_source_spans(spans)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum AudioClock { Live, Mlx, Batch }

impl AudioClock {
    fn new(clock: Option<&str>, legacy: bool) -> Self {
        if clock == Some("mlx") { Self::Mlx }
        else if batch_clock(clock) || legacy { Self::Batch }
        else { Self::Live }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum SpeechStream {
    First,
    BatchAuto16k,
    PcmWave16k,
    BatchAuto,
    PcmWave,
    NativeSingle,
    UnverifiedBatchAuto,
    Unverified,
}

fn batch_clock(clock: Option<&str>) -> bool {
    matches!(clock, Some("batch" | "saved"))
}

async fn stream_for(audio: &Path, clock: Option<&str>, legacy_batch: bool, cancel: &CancellationToken) -> SpeechStream {
    use super::super::decoder::needs_ffmpeg_conversion;
    if clock == Some("mlx") || !(batch_clock(clock) || legacy_batch) {
        SpeechStream::First
    } else if needs_ffmpeg_conversion(audio) {
        if batch_output_is_16k(audio, cancel).await {
            SpeechStream::BatchAuto16k
        } else {
            SpeechStream::UnverifiedBatchAuto
        }
    } else if {
        let path = audio.to_owned();
        tokio::task::spawn_blocking(move || super::pcm_clock::verified_batch_pcm_wave(&path)).await.unwrap_or(false)
    } {
        SpeechStream::PcmWave16k
    } else {
        SpeechStream::Unverified
    }
}

async fn batch_output_is_16k(audio: &Path, cancel: &CancellationToken) -> bool {
    use super::super::decoder::{BATCH_SAMPLE_RATE, FFMPEG_BATCH_CODEC, FFMPEG_BATCH_SELECTION};
    let Some(ffmpeg) = super::super::ffmpeg::find_local_ffmpeg_path() else { return false; };
    let mut command = tokio::process::Command::new(ffmpeg);
    // Inspect the output rate of the batch ASR converter, before any downmix or
    // resampling. Only its native 16 kHz output bypasses Rubato in batch ASR.
    command.args(["-nostdin", "-v", "error", "-protocol_whitelist", "file", "-i"]).arg(audio)
        .args([FFMPEG_BATCH_SELECTION, "-acodec", FFMPEG_BATCH_CODEC, "-t", "0", "-f", "framecrc", "pipe:1"]);
    let Ok(output) = worker::capture(command, cancel, Duration::from_secs(5), |_| {}).await else { return false; };
    let mut rates = output.split(|byte| *byte == b'\n').filter(|line| line.starts_with(b"#sample_rate "));
    rates.next() == Some(format!("#sample_rate 0: {BATCH_SAMPLE_RATE}").as_bytes()) && rates.next().is_none()
}

fn aligned(analysis: &Analysis, clock: Option<&str>, legacy_batch: bool) -> bool {
    match analysis.stream {
        Some(SpeechStream::First) => clock == Some("mlx"),
        Some(SpeechStream::BatchAuto16k | SpeechStream::PcmWave16k) => clock != Some("mlx") && (batch_clock(clock) || legacy_batch),
        // Old analyses lack rate evidence. Keep their names and timeline, not text attribution.
        _ => false,
    }
}

#[derive(Serialize)]
pub(crate) struct SpeakerState {
    available: bool,
    installed: bool,
    automatic: bool,
    automatic_retry: bool,
    aligned: bool,
    alignment_notice: Option<&'static str>,
    speakers: BTreeMap<String, String>,
    display_names: BTreeMap<String, String>,
    turns: Vec<Turn>,
    confirmed_voice_groups: Vec<String>,
    voice_enrollment_tokens: BTreeMap<String, String>,
    job: Option<Progress>,
}

async fn meeting<'e>(db: impl Executor<'e, Database = Sqlite>, id: &str) -> Result<(Option<String>, Option<String>, Option<String>)> {
    Ok(sqlx::query_as("SELECT m.folder_path, m.speaker_audio_clock, a.analysis FROM meetings m LEFT JOIN meeting_speaker_analysis a ON a.meeting_id = m.id WHERE m.id = ?")
        .bind(id).fetch_one(db).await?)
}

fn audio_path(folder: Option<&str>) -> Result<PathBuf> {
    let folder = Path::new(folder.context(NO_AUDIO)?);
    ensure!(folder.is_absolute() && folder.is_dir(), NO_AUDIO);
    super::super::retranscription::find_audio_file(folder).map_err(|_| anyhow!(NO_AUDIO))
}

fn pack_path<R: Runtime>(app: &AppHandle<R>) -> Result<PathBuf> {
    #[cfg(test)]
    if let Some(path) = app.try_state::<TestPackPath>() { return Ok(path.0.clone()); }
    Ok(app.path().app_local_data_dir()?.join("speaker-models").join(assets::PACK))
}

#[cfg(test)]
struct TestPackPath(PathBuf);

fn legacy_batch(folder: Option<&str>) -> bool {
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
        .fetch_optional(pool).await?.unwrap_or(true))
}

async fn automatic_candidate(pool: &SqlitePool, id: &str, installed: bool) -> Result<Option<SavedResult>> {
    if !installed || !automatic(pool).await? { return Ok(None); }
    let Some((folder, clock, json, row)) = sqlx::query_as::<_, (Option<String>, Option<String>, Option<String>, String)>(
        "SELECT m.folder_path, m.speaker_audio_clock, a.analysis, t.id
         FROM meetings m JOIN transcripts t ON t.meeting_id = m.id
         LEFT JOIN meeting_speaker_analysis a ON a.meeting_id = m.id
         WHERE m.id = ? AND trim(t.transcript, char(9,10,11,12,13,32)) <> ''
         ORDER BY t.rowid LIMIT 1"
    ).bind(id).fetch_optional(pool).await? else { return Ok(None); };
    let Ok(audio) = audio_path(folder.as_deref()).and_then(|p| identify_file(&p)) else { return Ok(None); };
    let legacy = clock.is_none() && legacy_batch(folder.as_deref());
    let clock_kind = AudioClock::new(clock.as_deref(), legacy);
    // Turns are keyed to the audio and clock, not the transcript rows. Reuse
    // them after replacement if they still fit, without upgrading attribution.
    if read_analysis(json.as_deref()).is_some_and(|a| a.audio == audio && uses_clock(&a, clock.as_deref(), legacy)) {
        return Ok(None);
    }
    Ok(Some(SavedResult { id: id.into(), row, audio, clock: clock_kind }))
}

// A previous analysis for the same audio and clock remains usable after a
// transcript replacement; an old queue warning should not obscure it.
fn uses_clock(analysis: &Analysis, clock: Option<&str>, legacy: bool) -> bool {
    !analysis.turns.is_empty()
        && (analysis.clock == Some(AudioClock::new(clock, legacy))
            || (analysis.clock.is_none() && aligned(analysis, clock, legacy)))
}

async fn record_queue_full(pool: &SqlitePool, saved: &SavedResult) -> Result<bool> {
    // Keep the notice with this transcript. A late callback cannot mark a
    // replacement transcript, and the UI can recover the notice after restart.
    let updated = sqlx::query("UPDATE meetings SET speaker_retry_row = ? WHERE id = ? AND ? = (
        SELECT id FROM transcripts WHERE meeting_id = meetings.id
        AND trim(transcript, char(9,10,11,12,13,32)) <> '' ORDER BY rowid LIMIT 1
    )").bind(&saved.row).bind(&saved.id).bind(&saved.row).execute(pool).await?;
    Ok(updated.rows_affected() > 0)
}

async fn needs_queue_retry(pool: &SqlitePool, id: &str) -> Result<bool> {
    Ok(sqlx::query_scalar("SELECT COALESCE(speaker_retry_row = (
        SELECT id FROM transcripts WHERE meeting_id = meetings.id
        AND trim(transcript, char(9,10,11,12,13,32)) <> '' ORDER BY rowid LIMIT 1
    ), 0) FROM meetings WHERE id = ?").bind(id).fetch_one(pool).await?)
}

#[tauri::command]
pub(crate) async fn speaker_state<R: Runtime>(app: AppHandle<R>, state: State<'_, AppState>, meeting_id: String) -> Result<SpeakerState, String> {
    let pool = state.db_manager.pool();
    let (folder, clock, json) = meeting(pool, &meeting_id).await.map_err(public_error)?;
    let audio = audio_path(folder.as_deref()).and_then(|path| identify_file(&path)).ok();
    let analysis = read_analysis(json.as_deref()).filter(|a| Some(&a.audio) == audio.as_ref());
    let legacy = clock.is_none() && legacy_batch(folder.as_deref());
    let aligned = analysis.as_ref().is_some_and(|a| aligned(a, clock.as_deref(), legacy));
    let alignment_notice = analysis.as_ref().filter(|_| !aligned).map(|a| {
        if a.stream.is_none() || (batch_clock(clock.as_deref()) && a.stream == Some(SpeechStream::First)) {
            "Analyze again to verify which audio track matches this transcript."
        } else if matches!(a.stream, Some(SpeechStream::NativeSingle | SpeechStream::PcmWave | SpeechStream::BatchAuto | SpeechStream::Unverified | SpeechStream::UnverifiedBatchAuto)) {
            "The audio clock could not be verified. Numbered suggestions may need correction. Confirm a suggestion or choose a speaker from the transcript."
        } else {
            "This transcript does not have a verified saved-audio clock. Automatic labels appear in the audio timeline. Use Assign speaker on a transcript row to choose a speaker."
        }
    });
    let installed = pack_installed(&app);
    let automatic = automatic(pool).await.map_err(public_error)?;
    let automatic_retry = automatic && installed && audio.is_some()
        && !analysis.as_ref().is_some_and(|a| uses_clock(a, clock.as_deref(), legacy))
        && needs_queue_retry(pool, &meeting_id).await.map_err(public_error)?;
    let voice_enrollment_tokens = analysis.as_ref().filter(|_| aligned)
        .and_then(|a| voice_memory::enrollment_tokens(&meeting_id, a).ok()).unwrap_or_default();
    let (speakers, turns, confirmed_voice_groups) = analysis.map_or_else(Default::default, |a| {
        let confirmed = voice_memory::confirmed_groups(&a);
        let names = a.visible_names();
        (names, a.turns, confirmed)
    });
    let display_names = display_names(&speakers);
    Ok(SpeakerState {
        available: audio.is_some(), installed, automatic, automatic_retry, aligned, alignment_notice,
        speakers, display_names, turns, confirmed_voice_groups, voice_enrollment_tokens, job: current_progress(&meeting_id),
    })
}

#[tauri::command]
pub(crate) async fn speaker_set_automatic<R: Runtime>(app: AppHandle<R>, state: State<'_, AppState>, enabled: bool) -> Result<(), String> {
    let _preferences_guard = PREFERENCES_WRITE.lock().await;
    sqlx::query("INSERT INTO speaker_preferences (id, analyze_after_save) VALUES (1, ?) ON CONFLICT(id) DO UPDATE SET analyze_after_save = excluded.analyze_after_save")
        .bind(enabled).execute(state.db_manager.pool()).await.map_err(|_| "Could not save speaker preferences".to_string())?;
    if !enabled {
        let pending = {
            let mut queue = AUTOMATIC_QUEUE.lock().unwrap();
            queue.opt_out_epoch = queue.opt_out_epoch.wrapping_add(1);
            std::mem::take(&mut queue.pending)
        };
        for saved in pending { let _ = app.emit("speaker-progress", status(&saved.id, "skipped")); }
    }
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
    let cancel = {
        let queue = AUTOMATIC_QUEUE.lock().unwrap();
        let mut active = ACTIVE.lock().unwrap();
        if active.is_some() || queue.pending.iter().any(|item| item.id == meeting_id) {
            return Err("Speaker analysis is already running or queued.".into());
        }
        activate(&mut active, &meeting_id)
    };
    tauri::async_runtime::spawn(async move {
        let guard = JobGuard;
        let result = run_manual(&app, &meeting_id, &cancel).await;
        finish(&app, &meeting_id, result, &cancel, guard);
    });
    Ok(())
}

pub(crate) fn after_save<R: Runtime>(app: AppHandle<R>, meeting_id: String) {
    if !pack_installed(&app) { return; }
    let epoch = AUTOMATIC_QUEUE.lock().unwrap().opt_out_epoch;
    tauri::async_runtime::spawn(async move {
        let Some(state) = app.try_state::<AppState>() else { return; };
        let pool = state.db_manager.pool();
        match admit_automatic(epoch, || automatic_candidate(pool, &meeting_id, true)).await {
            Ok(Some(launch)) => {
                let _ = app.emit("speaker-progress", status(&meeting_id, "queued"));
                if launch { drain_automatic(&app, pool).await; }
            }
            Ok(None) => {}
            Err(saved) => match record_queue_full(pool, &saved).await {
                Ok(true) => { let _ = app.emit("speaker-progress", status(&meeting_id, "skipped")); }
                Ok(false) => {}
                Err(error) => log::warn!("Could not save local speaker queue status: {error}"),
            }
        }
    });
}

async fn admit_automatic<F>(
    epoch: u64, mut lookup: impl FnMut() -> F,
) -> std::result::Result<Option<bool>, SavedResult>
where
    F: std::future::Future<Output = Result<Option<SavedResult>>>,
{
    let mut revision = AUTOMATIC_QUEUE.lock().unwrap().admission_revision;
    loop {
        let saved = match lookup().await {
            Ok(Some(saved)) => saved,
            Ok(None) => return Ok(None),
            Err(error) => { log::warn!("Could not check automatic speaker eligibility: {error}"); return Ok(None); }
        };
        let mut queue = AUTOMATIC_QUEUE.lock().unwrap();
        if queue.opt_out_epoch != epoch { return Ok(None); }
        // A lookup may have read an older transcript than a callback that
        // already enqueued. Read SQLite again before replacing any pending job.
        if queue.admission_revision != revision {
            revision = queue.admission_revision;
            continue;
        }
        if !queue.enqueue(saved)? { return Ok(None); }
        return Ok(Some(!std::mem::replace(&mut queue.draining, true)));
    }
}

#[tauri::command]
pub(crate) fn speaker_cancel<R: Runtime>(app: AppHandle<R>, meeting_id: String) {
    let mut queue = AUTOMATIC_QUEUE.lock().unwrap();
    let before = queue.pending.len();
    queue.pending.retain(|item| item.id != meeting_id);
    if let Some(job) = ACTIVE.lock().unwrap().as_ref().filter(|j| j.progress.meeting_id == meeting_id) {
        job.cancel.cancel();
    }
    if queue.pending.len() != before {
        let progress = status(&meeting_id, "cancelled");
        *LAST.lock().unwrap() = Some(progress.clone());
        drop(queue);
        let _ = app.emit("speaker-progress", progress);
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

fn status(id: &str, stage: &'static str) -> Progress {
    Progress { meeting_id: id.into(), stage, current: 0, total: None, error: None }
}

fn current_progress(id: &str) -> Option<Progress> {
    let queue = AUTOMATIC_QUEUE.lock().unwrap();
    let active = ACTIVE.lock().unwrap();
    if let Some(job) = active.as_ref().filter(|job| job.progress.meeting_id == id) {
        return Some(job.progress.clone());
    }
    if queue.pending.iter().any(|item| item.id == id) { return Some(status(id, "queued")); }
    active.as_ref().map(|job| job.progress.clone())
        .or_else(|| LAST.lock().unwrap().as_ref().filter(|job| job.meeting_id == id).cloned())
}

fn activate(active: &mut Option<Job>, id: &str) -> CancellationToken {
    let cancel = CancellationToken::new();
    *active = Some(Job { cancel: cancel.clone(), progress: status(id, "preparing") });
    cancel
}

fn finish<R: Runtime>(app: &AppHandle<R>, id: &str, result: Result<()>, cancel: &CancellationToken, guard: JobGuard) {
    let mut progress = status(id, match &result {
        Ok(()) => "complete", Err(_) if cancel.is_cancelled() => "cancelled", Err(_) => "failed",
    });
    if !cancel.is_cancelled() { progress.error = result.err().map(public_error); }
    *LAST.lock().unwrap() = Some(progress.clone());
    drop(guard);
    let _ = app.emit("speaker-progress", progress);
}

fn pack_installed<R: Runtime>(app: &AppHandle<R>) -> bool {
    pack_path(app).is_ok_and(|p| assets::looks_installed(&p))
}

fn transcription_busy() -> bool {
    use super::super::{import::is_import_in_progress, recording_commands::recording_or_stopping, retranscription::is_retranscription_in_progress};
    STARTING.load(std::sync::atomic::Ordering::SeqCst) != 0
        || recording_or_stopping() || is_import_in_progress() || is_retranscription_in_progress()
}

async fn drain_automatic<R: Runtime>(app: &AppHandle<R>, pool: &SqlitePool) {
    loop {
        let saved = {
            let mut queue = AUTOMATIC_QUEUE.lock().unwrap();
            let Some(saved) = queue.pending.front() else { queue.draining = false; return; };
            saved.clone()
        };
        if !try_automatic(app, pool, &saved).await {
            // Wait only while work is queued, without holding either slot.
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }
}

async fn try_automatic<R: Runtime>(app: &AppHandle<R>, pool: &SqlitePool, saved: &SavedResult) -> bool {
    if transcription_busy() || ACTIVE.lock().unwrap().is_some() { return false; }
    let Ok(preferences_guard) = PREFERENCES_WRITE.try_lock() else { return false; };
    let Some(_engine_guard) = super::super::common::try_acquire_engine_lifecycle_lock() else { return false; };
    let candidate = automatic_candidate(pool, &saved.id, pack_installed(app)).await;
    let eligible = matches!(&candidate, Ok(Some(current)) if current == saved);
    let cancel = {
        let mut queue = AUTOMATIC_QUEUE.lock().unwrap();
        let mut active = ACTIVE.lock().unwrap();
        if queue.pending.front() != Some(saved) { return true; }
        // Recording intent and batch flags are published before yielding to
        // ACTIVE, so a racing ASR start either wins here or cancels the worker.
        if transcription_busy() || active.is_some() { return false; }
        queue.pending.pop_front();
        eligible.then(|| activate(&mut active, &saved.id))
    };
    drop(preferences_guard);
    if let Some(cancel) = cancel {
        let guard = JobGuard;
        publish(app, &saved.id, "preparing", 0, None, None);
        let result = run(app, &saved.id, false, &cancel).await;
        finish(app, &saved.id, result, &cancel, guard);
    } else {
        let mut progress = status(&saved.id, "skipped");
        if let Err(error) = candidate {
            progress.stage = "failed";
            progress.error = Some(public_error(error));
            *LAST.lock().unwrap() = Some(progress.clone());
        }
        let _ = app.emit("speaker-progress", progress);
    }
    true
}

async fn run_manual<R: Runtime>(app: &AppHandle<R>, id: &str, cancel: &CancellationToken) -> Result<()> {
    let _engine_guard = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(anyhow!("Speaker analysis cancelled")),
        lock = super::super::common::acquire_engine_lifecycle_lock() => lock,
    };
    ensure!(!transcription_busy(), "Wait for recording or transcription to finish, then retry speaker analysis.");
    run(app, id, true, cancel).await
}

async fn run<R: Runtime>(app: &AppHandle<R>, id: &str, allow_download: bool, cancel: &CancellationToken) -> Result<()> {
    ensure!(!cancel.is_cancelled(), "Speaker analysis cancelled");
    let state = app.state::<AppState>();
    let pool = state.db_manager.pool();
    let (folder, clock, _) = meeting(pool, id).await?;
    let audio = audio_path(folder.as_deref())?;
    let legacy = clock.is_none() && legacy_batch(folder.as_deref());
    let identity = identify_file(&audio).map_err(|_| anyhow!(NO_AUDIO))?;
    let stream = stream_for(&audio, clock.as_deref(), legacy, cancel).await;
    let pack = pack_path(app)?;
    assets::prepare(&pack, allow_download, cancel, |done, total| publish(app, id, "downloading", done, Some(total), None)).await
        .map_err(|e| { log::warn!("Local speaker pack setup failed: {e}"); anyhow!("Could not verify or download the local speaker pack. Check your connection and retry.") })?;

    let scratch = tempfile::tempdir_in(pack.parent().context("Speaker cache unavailable")?)?;
    let pcm = scratch.path().join("audio.wav");
    let duration = decode(&audio, &pcm, stream, cancel, |elapsed| publish(app, id, "decoding", elapsed.as_secs(), None, None)).await?;
    let mut input = None;
    // Recovered recordings can use the first stream without the same saved-audio clock.
    if clock.as_deref() == Some("mlx") && audio.file_name().is_some_and(|name| name == "audio.mp4") {
        let paired = audio.with_file_name(source_tracks::FILE_NAME);
        let prepared = scratch.path().join("echo-reduced.wav");
        let preparation_cancel = cancel.clone();
        if let Some(prepared) = tokio::task::spawn_blocking(move || {
            let before = identify_file(&paired).ok()?;
            echo::prepare(&paired, &prepared, duration, || preparation_cancel.is_cancelled())?;
            (identify_file(&paired).ok()? == before).then_some(prepared)
        }).await.ok().flatten() {
            input = Some(prepared);
        }
    }
    let helper = pack.join("speakrs");
    let progress = |elapsed: Duration| publish(app, id, "analyzing", elapsed.as_secs(), None, None);
    let mut result = worker::analyze(&helper, &pack, input.as_deref().unwrap_or(&pcm), duration, cancel, progress).await;
    if input.is_some() && (matches!(result, Err(worker::AnalysisError::InvalidOutput))
        || result.as_ref().is_ok_and(|timeline| timeline.turns().is_empty())) {
        result = worker::analyze(&helper, &pack, &pcm, duration, cancel, progress).await;
    }
    let timeline = result.map_err(worker_error)?;
    ensure!(!timeline.turns().is_empty(), "No speakers were detected. Existing labels were kept.");
    let source_path = source_tracks::capture_clock_path(&audio);
    let source_cancel = cancel.clone();
    let source = if audio.file_name().is_some_and(|name| name == "audio.mp4") {
        tokio::task::spawn_blocking(move || {
            let identity = identify_file(&source_path).ok()?;
            let activity = source_tracks::activity(&source_path, duration, || source_cancel.is_cancelled())?;
            (identify_file(&source_path).ok()? == identity).then_some((identity, activity))
        }).await.ok().flatten()
    } else { None };
    ensure!(!cancel.is_cancelled(), "Speaker analysis cancelled");

    // Obtain the write lock before reading names. A rename that completed while
    // inference was running must be included in the result, not overwritten.
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let (current_folder, current_clock, prev): (Option<String>, Option<String>, Option<String>) = sqlx::query_as("SELECT m.folder_path, m.speaker_audio_clock, a.analysis FROM meetings m LEFT JOIN meeting_speaker_analysis a ON a.meeting_id = m.id WHERE m.id = ?")
        .bind(id).fetch_one(&mut *tx).await?;
    ensure!(current_folder == folder && current_clock == clock && audio_path(current_folder.as_deref()).and_then(|p| identify_file(&p)).ok().as_ref() == Some(&identity), "Saved audio changed. Reopen the meeting and retry.");
    let previous = read_analysis(prev.as_deref());
    let prior_review_timeline = previous.as_ref().filter(|a| !a.voice_reviews.is_empty())
        .map(voice_memory::review_timeline).transpose()?;
    let mut analysis = stabilize(identity, timeline.turns(), previous);
    if let Some((identity, activity)) = source {
        let spans = Timeline::from_turns(analysis.turns.clone()).source_spans(&activity);
        if !spans.is_empty() { analysis.source = Some((identity, spans)); }
    }
    analysis.stream = Some(stream);
    analysis.clock = Some(AudioClock::new(clock.as_deref(), legacy));
    if let Some(prior) = prior_review_timeline {
        if voice_memory::review_timeline(&analysis)? != prior {
            voice_memory::retain_review_scope(&mut analysis.names, &mut analysis.voice_reviews, &[]);
        }
    }
    sqlx::query("INSERT INTO meeting_speaker_analysis (meeting_id, analysis) VALUES (?, ?) ON CONFLICT(meeting_id) DO UPDATE SET analysis = excluded.analysis")
        .bind(id).bind(serde_json::to_string(&analysis)?).execute(&mut *tx).await?;
    ensure!(!cancel.is_cancelled(), "Speaker analysis cancelled");
    sqlx::query("UPDATE meetings SET speaker_retry_row = NULL WHERE id = ?")
        .bind(id).execute(&mut *tx).await?;
    ensure!(!cancel.is_cancelled(), "Speaker analysis cancelled");
    tx.commit().await?;
    Ok(())
}

async fn decode(audio: &Path, wav: &Path, stream: SpeechStream, cancel: &CancellationToken, progress: impl FnMut(Duration)) -> Result<f64> {
    let ffmpeg = super::super::ffmpeg::find_local_ffmpeg_path().context("Local audio decoder unavailable")?;
    let mut command = tokio::process::Command::new(ffmpeg);
    command.args(["-nostdin", "-v", "error", "-xerror", "-protocol_whitelist", "file", "-i"]).arg(audio);
    if matches!(stream, SpeechStream::BatchAuto16k | SpeechStream::UnverifiedBatchAuto) {
        command.arg(super::super::decoder::FFMPEG_BATCH_SELECTION);
    } else {
        command.args(["-map", "0:a:0"]);
    }
    command.args(["-ac", "1", "-ar", "16000", "-c:a", "pcm_f32le", "-t", "7201", "-f", "wav"]).arg(wav);
    worker::capture(command, cancel, Duration::from_secs(120), progress).await.map_err(worker_error)?;
    decoded_duration(wav)
}

fn decoded_duration(wav: &Path) -> Result<f64> {
    let bytes = std::fs::metadata(wav)?.len();
    ensure!(bytes <= MAX_SECONDS * PCM_BYTES_PER_SECOND + 256, "Speaker analysis supports recordings up to two hours.");
    let wav_format = super::super::decoder::probe_audio(wav)?;
    let params = &wav_format.default_track().context("Speaker analysis audio track is missing")?.codec_params;
    let frames = params.n_frames.context("Speaker analysis audio length is missing")?;
    let rate = super::super::decoder::BATCH_SAMPLE_RATE;
    ensure!(params.sample_rate == Some(rate) && frames <= MAX_SECONDS * u64::from(rate),
        "Speaker analysis supports recordings up to two hours.");
    Ok(frames as f64 / f64::from(rate))
}

#[cfg(test)]
#[test]
fn decoded_duration_ignores_wave_header_at_thirty_minutes() {
    use std::io::Write;
    let mut wav = tempfile::NamedTempFile::new().unwrap();
    let frames = 1800 * 16000;
    let bytes = frames * 4;
    wav.write_all(&source_tracks::float_wav_header(bytes, 1, 16000)).unwrap();
    wav.as_file().set_len(u64::from(bytes) + 44).unwrap();
    assert_eq!(decoded_duration(wav.path()).unwrap(), 1800.0);
    let timeline = worker::audio_timeline(
        "SPEAKER meeting 1 1799 1.9 <NA> <NA> last <NA> <NA>\n", 1800.0,
    ).unwrap();
    assert_eq!(timeline.turns()[0].end, u64::from(frames));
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
    let previous_matching = previous.as_ref().map(|old| {
        Timeline::from_turns(new_turns.to_vec()).matching_speakers(&Timeline::from_turns(old.turns.clone()))
    }).unwrap_or_default();
    let mut next_id = previous.as_ref().map_or(1, |a| a.next_id);
    let (mut names, assignments, cleared_assignments, passage_assignments, mut voice_reviews) = previous
        .map_or_else(Default::default, |a| (a.names, a.assignments, a.cleared_assignments, a.passage_assignments, a.voice_reviews));
    let mut used: BTreeSet<_> = old_by_signature.iter()
        .filter(|(spans, ids)| ids.len() == 1 && new_counts.get(*spans) == Some(&1))
        .map(|(_, ids)| ids[0].clone()).collect();
    let mut matching = previous_matching;
    let mut mapping = BTreeMap::<&str, String>::new();
    let mut turns = Vec::with_capacity(new_turns.len());
    for t in new_turns {
        let id = mapping.entry(&t.speaker).or_insert_with(|| {
            let intervals = &new_signatures[&t.speaker];
            if let Some(ids) = old_by_signature.get(intervals).filter(|ids| ids.len() == 1) {
                if new_counts[intervals] == 1 { return ids[0].clone(); }
            }
            if let Some(id) = matching.remove(&t.speaker).filter(|id| used.insert(id.clone())) {
                return id;
            }
            let id = format!("speaker-{next_id}");
            names.insert(id.clone(), format!("Speaker {next_id}"));
            next_id += 1;
            id
        });
        turns.push(Turn { speaker: id.clone(), ..t.clone() });
    }
    voice_memory::retain_review_scope(&mut names, &mut voice_reviews, &turns);
    Analysis { version: assets::PACK.into(), audio, turns, names, next_id, assignments, cleared_assignments, passage_assignments, stream: None, clock: None, source: None, voice_reviews, voice_consent_revision: Some(uuid::Uuid::new_v4()) }
}

fn speaker_name(name: &str) -> Result<&str> {
    let name = name.trim();
    ensure!(!name.is_empty() && name.chars().count() <= 80 && !name.chars().any(char::is_control), "Enter a speaker name of 1 to 80 characters.");
    Ok(name)
}

#[tauri::command]
pub(crate) async fn speaker_rename<R: Runtime>(app: AppHandle<R>, state: State<'_, AppState>, meeting_id: String, speaker_id: String, name: String) -> Result<(), String> {
    rename(state.db_manager.pool(), &meeting_id, &speaker_id, &name).await.map_err(public_error)?;
    let _ = app.emit("speaker-labels-changed", &meeting_id);
    Ok(())
}

async fn rename(pool: &SqlitePool, meeting_id: &str, speaker_id: &str, name: &str) -> Result<()> {
    let name = speaker_name(name)?;
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let json: Option<String> = sqlx::query_scalar("SELECT analysis FROM meeting_speaker_analysis WHERE meeting_id = ?")
        .bind(meeting_id).fetch_optional(&mut *tx).await?;
    let mut analysis = read_analysis(json.as_deref()).context("No saved speakers for this meeting.")?;
    ensure!(
        analysis.turns.iter().any(|turn| turn.speaker == speaker_id)
            || assigned_speakers(&analysis).any(|id| id == speaker_id),
        "This speaker is no longer in the current analysis."
    );
    analysis.voice_reviews.remove(speaker_id);
    analysis.voice_consent_revision = Some(uuid::Uuid::new_v4());
    analysis.names.insert(speaker_id.into(), name.into());
    sqlx::query("UPDATE meeting_speaker_analysis SET analysis = ? WHERE meeting_id = ?")
        .bind(serde_json::to_string(&analysis)?).bind(meeting_id).execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(())
}

#[tauri::command]
pub(crate) async fn speaker_assign<R: Runtime>(
    app: AppHandle<R>,
    state: State<'_, AppState>,
    meeting_id: String,
    transcript_id: String,
    speaker_id: Option<String>,
    passage_key: Option<String>,
    name: Option<String>,
) -> Result<Vec<SpeakerText>, String> {
    let groups = assign(state.db_manager.pool(), &meeting_id, &transcript_id, speaker_id, passage_key.as_deref(), name.as_deref())
        .await.map_err(public_error)?;
    if name.is_some() { let _ = app.emit("speaker-labels-changed", &meeting_id); }
    Ok(groups)
}

async fn assign(
    pool: &SqlitePool, meeting_id: &str, transcript_id: &str, speaker_id: Option<String>, passage_key: Option<&str>, name: Option<&str>,
) -> Result<Vec<SpeakerText>> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let (folder, clock, saved) = meeting(&mut *tx, meeting_id).await?;
    let mut analysis = read_analysis(saved.as_deref()).context("Identify speakers for this meeting first.")?;
    let audio = audio_path(folder.as_deref()).and_then(|path| identify_file(&path)).ok();
    ensure!(audio.as_ref() == Some(&analysis.audio), "Saved audio changed. Analyze speakers again.");
    let (text, start, end, word_times): (String, Option<f64>, Option<f64>, Option<String>) = sqlx::query_as(
        "SELECT transcript, audio_start_time, audio_end_time, speaker_word_times FROM transcripts WHERE meeting_id = ? AND id = ?",
    ).bind(meeting_id).bind(transcript_id).fetch_optional(&mut *tx).await?
        .context("This transcript row has changed. Reopen the meeting and try again.")?;
    let names = display_names(&analysis.names);
    let legacy = clock.is_none() && legacy_batch(folder.as_deref());
    let verified = aligned(&analysis, clock.as_deref(), legacy);
    let allow_suggestion = supports_speaker_suggestions(&analysis, clock.as_deref(), legacy);
    let bounds = start.zip(end);
    let times = read_word_times(word_times.as_deref());
    let words = times.as_ref().and_then(|times| times.for_text(&text));
    let timeline = analysis.attachment_timeline(folder.as_deref());
    let automatic = |names: &BTreeMap<String, String>| annotate(&timeline, names, &text, verified.then_some(bounds).flatten(), words);
    let mut groups = automatic(&names);
    label_passages(&mut groups, &text, &names, analysis.passage_assignments.get(transcript_id));

    if let Some(ref id) = speaker_id {
        ensure!(analysis.names.contains_key(id), "Choose a saved speaker for this meeting.");
        if let Some(name) = name {
            ensure!(passage_key.is_none() && !analysis.assignments.contains_key(transcript_id)
                && groups.len() == 1 && groups[0].kind == SpeakerKind::Unknown
                && suggested_speaker(&timeline, bounds, allow_suggestion) == Some(id.as_str()),
                "This suggested speaker changed. Reopen the meeting and try again.");
            analysis.voice_reviews.remove(id);
            analysis.voice_consent_revision = Some(uuid::Uuid::new_v4());
            analysis.names.insert(id.clone(), speaker_name(name)?.into());
            confirm_matching_suggestions(&mut tx, meeting_id, id, &timeline, &mut analysis).await?;
        }
    } else {
        ensure!(name.is_none(), "Choose a speaker to name.");
    }
    if let Some(key) = passage_key {
        ensure!(
            !analysis.assignments.contains_key(transcript_id)
                && groups.iter().any(|group| group.passage_key.as_deref() == Some(key)),
            "This transcript passage has changed. Reopen the meeting and try again."
        );
        if let Some(id) = speaker_id {
            analysis.passage_assignments.entry(transcript_id.into()).or_default().insert(key.into(), id);
        } else if let Some(assignments) = analysis.passage_assignments.get_mut(transcript_id) {
            if assignments.remove(key).is_some() {
                analysis.cleared_assignments.insert(transcript_id.into());
            }
            if assignments.is_empty() { analysis.passage_assignments.remove(transcript_id); }
        }
    } else if let Some(id) = speaker_id {
        ensure!(
            analysis.assignments.contains_key(transcript_id)
                || (groups.len() == 1 && groups[0].kind != SpeakerKind::Speaker),
            "Choose a passage with an unclear speaker."
        );
        analysis.cleared_assignments.remove(transcript_id);
        analysis.assignments.insert(transcript_id.into(), id);
    } else if analysis.assignments.remove(transcript_id).is_some() {
        analysis.cleared_assignments.insert(transcript_id.into());
    }
    sqlx::query("UPDATE meeting_speaker_analysis SET analysis = ? WHERE meeting_id = ?")
        .bind(serde_json::to_string(&analysis)?).bind(meeting_id).execute(&mut *tx).await?;
    tx.commit().await?;

    let names = if name.is_some() { display_names(&analysis.names) } else { names };
    if let Some(group) = manual_group(&analysis.assignments, &names, transcript_id, &text) {
        return Ok(vec![group]);
    }
    let mut groups = automatic(&names);
    label_passages(&mut groups, &text, &names, analysis.passage_assignments.get(transcript_id));
    add_speaker_suggestion(&mut groups, &timeline, bounds, allow_suggestion);
    Ok(groups)
}

fn assigned_speakers(analysis: &Analysis) -> impl Iterator<Item = &String> {
    analysis.assignments.values().chain(analysis.passage_assignments.values().flat_map(BTreeMap::values))
}

fn label_passages(
    groups: &mut Vec<SpeakerText>, text: &str, names: &BTreeMap<String, String>, assignments: Option<&BTreeMap<String, String>>,
) {
    if assignments.is_none() && (groups.len() < 2 || !groups.iter().any(|group| group.kind != SpeakerKind::Speaker)) {
        return;
    }
    // Bind assignments to unchanged text and UTF-8 byte ranges. Reanalysis
    // can change automatic boundaries while the selected words stay the same.
    let hash = URL_SAFE_NO_PAD.encode(ring::digest::digest(&ring::digest::SHA256, text.as_bytes()).as_ref());
    if let Some(assignments) = assignments {
        let mut ranges: Vec<_> = assignments.iter().filter_map(|(key, id)| {
            let (start, end) = key.strip_prefix(&hash)?.strip_prefix(':')?.split_once(':')?;
            let (start, end): (usize, usize) = (start.parse().ok()?, end.parse().ok()?);
            let selected = text.get(start..end)?.to_owned();
            let label = names.get(id)?.clone();
            (start < end).then_some((start, end, SpeakerText {
                kind: SpeakerKind::Speaker,
                speaker_id: Some(id.clone()),
                label,
                text: selected,
                manual: true,
                passage_key: Some(key.clone()),
                suggested_speaker_id: None,
            }))
        }).collect();
        ranges.sort_by_key(|(start, end, _)| (*start, *end));
        let mut previous_end = 0;
        for (start, end, replacement) in ranges {
            if start < previous_end { continue; }
            replace_passage(groups, start, end, replacement);
            previous_end = end;
        }
    }
    if groups.len() < 2 { return; }
    let mut end = 0;
    for group in groups {
        let start = end;
        end += group.text.len();
        if group.kind != SpeakerKind::Speaker {
            group.passage_key = Some(format!("{hash}:{start}:{end}"));
        }
    }
}

fn replace_passage(groups: &mut Vec<SpeakerText>, start: usize, end: usize, replacement: SpeakerText) {
    let mut replacement = Some(replacement);
    let mut group_end = 0;
    for mut group in std::mem::take(groups) {
        let group_start = group_end;
        group_end += group.text.len();
        if group_end <= start || end <= group_start {
            groups.push(group);
            continue;
        }
        if group_start < start {
            let mut prefix = group.clone();
            prefix.text.truncate(start - group_start);
            groups.push(prefix);
        }
        if let Some(part) = replacement.take() { groups.push(part); }
        if end < group_end {
            group.text = group.text[end - group_start..].to_owned();
            groups.push(group);
        }
    }
}

fn manual_group(
    assignments: &BTreeMap<String, String>, names: &BTreeMap<String, String>, transcript_id: &str, text: &str,
) -> Option<SpeakerText> {
    let id = assignments.get(transcript_id)?;
    Some(SpeakerText {
        kind: SpeakerKind::Speaker,
        speaker_id: Some(id.clone()),
        label: names.get(id)?.clone(),
        text: text.into(),
        manual: true,
        passage_key: None,
        suggested_speaker_id: None,
    })
}

fn read_word_times(raw: Option<&str>) -> Option<super::TextBoundWordTimes> {
    raw.and_then(|raw| serde_json::from_str(raw).ok())
}

pub(crate) async fn decorate(pool: &SqlitePool, id: &str, rows: &mut [MeetingTranscript]) -> Result<()> {
    if rows.is_empty() { return Ok(()); }
    let (folder, clock, json) = meeting(pool, id).await?;
    let Some(analysis) = read_analysis(json.as_deref()) else { return Ok(()); };
    if audio_path(folder.as_deref()).and_then(|p| identify_file(&p)).ok().as_ref() != Some(&analysis.audio) { return Ok(()); }
    let legacy = clock.is_none() && legacy_batch(folder.as_deref());
    let aligned = aligned(&analysis, clock.as_deref(), legacy);
    let allow_suggestion = supports_speaker_suggestions(&analysis, clock.as_deref(), legacy);
    let timeline = analysis.attachment_timeline(folder.as_deref());
    let times: BTreeMap<String, String> = if aligned {
        let ids = serde_json::to_string(&rows.iter().map(|row| &row.id).collect::<Vec<_>>())?;
        sqlx::query_as("SELECT id, speaker_word_times FROM transcripts WHERE meeting_id = ? AND speaker_word_times IS NOT NULL AND id IN (SELECT value FROM json_each(?))")
            .bind(id).bind(ids).fetch_all(pool).await?.into_iter().collect()
    } else { BTreeMap::new() };
    let names = display_names(&analysis.names);
    for row in rows {
        let times = read_word_times(times.get(&row.id).map(String::as_str));
        let words = times.as_ref().and_then(|times| times.for_text(&row.text));
        let bounds = row.audio_start_time.zip(row.audio_end_time);
        row.speaker_word_starts = match (bounds, words) {
            (Some((start, end)), Some(words)) if valid_word_starts(&row.text, start, end, words) => {
                Some(display_word_starts(&timeline, &row.text, end, words))
            }
            _ => None,
        };
        if let Some(group) = manual_group(&analysis.assignments, &names, &row.id, &row.text) {
            row.speaker_text = Some(vec![group]);
            continue;
        }
        let mut groups = annotate(&timeline, &names, &row.text, aligned.then_some(bounds).flatten(), words);
        label_passages(&mut groups, &row.text, &names, analysis.passage_assignments.get(&row.id));
        add_speaker_suggestion(&mut groups, &timeline, bounds, allow_suggestion);
        row.speaker_text = Some(groups);
    }
    Ok(())
}

fn supports_speaker_suggestions(analysis: &Analysis, clock: Option<&str>, legacy_batch: bool) -> bool {
    (batch_clock(clock) || legacy_batch)
        && matches!(analysis.stream, Some(SpeechStream::Unverified | SpeechStream::UnverifiedBatchAuto))
}

fn suggested_speaker(timeline: &Timeline, bounds: Option<(f64, f64)>, allowed: bool) -> Option<&str> {
    let (start, end) = bounds.filter(|(start, end)| allowed && start.is_finite() && end.is_finite() && *start >= 0.0 && end > start)?;
    // Require one speaker even when the interval is widened for potential
    // resampling drift. This is a hint for the editor, never a text attribution.
    let padding = 0.15 + end * 0.0002;
    match timeline.attribute((start - padding).max(0.0), end + padding) {
        Attribution::Speaker(id) => Some(id),
        _ => None,
    }
}

async fn confirm_matching_suggestions(
    db: &mut SqliteConnection, meeting_id: &str, speaker_id: &str, timeline: &Timeline, analysis: &mut Analysis,
) -> Result<()> {
    let rows: Vec<(String, f64, f64)> = sqlx::query_as(
        "SELECT id, audio_start_time, audio_end_time FROM transcripts WHERE meeting_id = ? AND audio_start_time IS NOT NULL AND audio_end_time IS NOT NULL",
    ).bind(meeting_id).fetch_all(db).await?;
    for (row_id, start, end) in rows {
        // Preserve earlier manual decisions, including clearing a row to Automatic.
        if analysis.passage_assignments.contains_key(&row_id) || analysis.assignments.contains_key(&row_id)
            || analysis.cleared_assignments.contains(&row_id) { continue; }
        if suggested_speaker(timeline, Some((start, end)), true) == Some(speaker_id) {
            analysis.assignments.insert(row_id, speaker_id.into());
        }
    }
    Ok(())
}

fn add_speaker_suggestion(groups: &mut [SpeakerText], timeline: &Timeline, bounds: Option<(f64, f64)>, allowed: bool) {
    if let [group] = groups {
        if group.kind == SpeakerKind::Unknown {
            group.suggested_speaker_id = suggested_speaker(timeline, bounds, allowed).map(str::to_owned);
        }
    }
}

fn display_names(names: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let mut counts = BTreeMap::new();
    for name in names.values() { *counts.entry(name.trim().to_lowercase()).or_insert(0) += 1; }
    names.iter().map(|(id, name)| {
        let key = name.trim().to_lowercase();
        // Reserve the disambiguation prefix too, so a custom name cannot impersonate it.
        let label = if matches!(key.as_str(), "overlap" | "unknown") || key.starts_with('[') || counts[&key] > 1 {
            format!("[{id}] {name}")
        } else { name.clone() };
        (id.clone(), label)
    }).collect()
}

fn valid_word_starts(text: &str, start: f64, end: f64, words: &[WordTime]) -> bool {
    words.first().is_some_and(|word| word.byte == 0)
        && words.iter().all(|word| {
            word.byte < text.len() && text.is_char_boundary(word.byte)
                && (start..end).contains(&(word.sample as f64 / 16000.0))
        })
        && words.windows(2).all(|pair| pair[0].byte < pair[1].byte && pair[0].sample <= pair[1].sample)
}

fn display_word_starts(
    timeline: &Timeline, text: &str, end: f64, words: &[WordTime],
) -> Vec<super::TranscriptWordStart> {
    let mut byte = 0;
    let mut offset = 0;
    words.iter().enumerate().filter_map(|(index, word)| {
        let end_byte = words.get(index + 1).map_or(text.len(), |next| next.byte);
        let token = &text[word.byte..end_byte];
        let trimmed = token.trim_start();
        if trimmed.is_empty() { return None; }
        let start_byte = end_byte - trimmed.len();
        offset += text[byte..start_byte].encode_utf16().count();
        byte = start_byte;
        let time = word.sample as f64 / 16000.0;
        Some((offset, time, timeline.opening_hint(time, end).map(str::to_owned)))
    }).collect()
}

fn annotate(timeline: &Timeline, names: &BTreeMap<String, String>, text: &str, bounds: Option<(f64, f64)>, words: Option<&[WordTime]>) -> Vec<SpeakerText> {
    let group = |attr: Attribution<'_>, text: &str| {
        let (kind, speaker_id, label) = match attr {
            Attribution::Speaker(id) => (SpeakerKind::Speaker, Some(id.to_owned()), names.get(id).cloned().unwrap_or_else(|| format!("[{id}]"))),
            Attribution::Overlap => (SpeakerKind::Overlap, None, "Overlap".into()),
            Attribution::Unknown => (SpeakerKind::Unknown, None, "Unknown".into()),
        };
        SpeakerText { kind, speaker_id, label, text: text.into(), manual: false, passage_key: None, suggested_speaker_id: None }
    };
    if let (Some((start, end)), Some(words)) = (bounds, words) {
        if valid_word_starts(text, start, end, words) {
            let mut groups: Vec<SpeakerText> = Vec::new();
            let mut previous = None;
            for (i, word) in words.iter().enumerate() {
                let at = word.sample as f64 / 16000.0;
                let word_end = words.get(i + 1).map_or(text.len(), |w| w.byte);
                // Several words can share one rounded model timestamp. Give
                // them the same evidence, bounded by the next later onset.
                let next_start = words.partition_point(|next| next.sample <= word.sample);
                let until = words.get(next_start).map_or(end, |next| next.sample as f64 / 16000.0);
                let attr = timeline.word_from_onset(start, at, until);
                let part = &text[word.byte..word_end];
                if let Some(last) = groups.last_mut().filter(|_| previous == Some(attr)) { last.text.push_str(part); }
                else { groups.push(group(attr, part)); }
                previous = Some(attr);
            }
            return groups;
        }
    }
    vec![group(bounds.map_or(Attribution::Unknown, |(start, end)| timeline.attribute(start, end)), text)]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn equal_word_starts_share_the_same_passage_at_the_row_boundary() {
        let timeline = Timeline::from_turns(vec![super::super::Turn {
            start: 8_000, end: 32_000, speaker: "local".into(),
        }]);
        let words = [
            WordTime { byte: 0, sample: 16_000 },
            WordTime { byte: 3, sample: 16_000 },
        ];
        let result = annotate(&timeline, &BTreeMap::new(), "Go now", Some((1.0, 2.0)), Some(&words));
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].speaker_id.as_deref(), Some("local"));
        assert_eq!(result[0].text, "Go now");
    }

    #[test]
    fn a_short_mono_word_keeps_its_speaker_before_a_long_pause() {
        use crate::audio::diarization::Turn;

        let timeline = Timeline::from_turns(vec![
            Turn {start: 16_000, end: 17_600, speaker: "local".into()},
            Turn {start: 27_200, end: 30_400, speaker: "remote".into()},
        ]);
        let words = [
            WordTime { byte: 0, sample: 16_640 },
            WordTime { byte: 3, sample: 27_200 },
        ];
        let result = annotate(&timeline, &BTreeMap::new(), "Yes okay", Some((1.0, 1.9)), Some(&words));
        assert_eq!(result[0].speaker_id.as_deref(), Some("local"));
    }

    #[test]
    fn display_word_starts_use_client_offsets_and_skip_leading_spaces() {
        let text = "🚪? Nice work.";
        let words = [
            WordTime { byte: 0, sample: 16000 },
            WordTime { byte: text.find(" Nice").unwrap(), sample: 32000 },
            WordTime { byte: text.find(" work").unwrap(), sample: 48000 },
        ];
        assert!(valid_word_starts(text, 0.0, 4.0, &words));
        let timeline = Timeline::from_turns(vec![]);
        assert_eq!(
            display_word_starts(&timeline, text, 4.0, &words),
            vec![(0, 1.0, None), (4, 2.0, None), (9, 3.0, None)]
        );
    }

    #[tokio::test]
    async fn automatic_preference_defaults_on_and_preserves_explicit_choices() {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        assert!(automatic(&pool).await.unwrap());
        sqlx::query("INSERT INTO speaker_preferences (id, analyze_after_save) VALUES (1, 0)")
            .execute(&pool).await.unwrap();
        assert!(!automatic(&pool).await.unwrap());
        sqlx::query("UPDATE speaker_preferences SET analyze_after_save = 1 WHERE id = 1")
            .execute(&pool).await.unwrap();
        assert!(automatic(&pool).await.unwrap());
    }

    #[tokio::test]
    async fn full_queue_persists_a_retry_notice_for_only_the_rejected_transcript() {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("audio.wav"), b"audio fixture").unwrap();
        sqlx::query("INSERT INTO meetings (id, title, created_at, updated_at, folder_path) VALUES ('m', 'Test', 'now', 'now', ?)")
            .bind(temp.path().to_str().unwrap()).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO transcripts (id, meeting_id, transcript, timestamp) VALUES ('row', 'm', 'Test text', 'now')")
            .execute(&pool).await.unwrap();
        let candidate = automatic_candidate(&pool, "m", true).await.unwrap().unwrap();
        let mut queue = AutomaticQueue::default();
        for index in 0..MAX_PENDING {
            assert!(matches!(queue.enqueue(SavedResult { id: index.to_string(), ..candidate.clone() }), Ok(true)));
        }
        let rejected = match queue.enqueue(candidate) {
            Err(rejected) => rejected,
            Ok(_) => panic!("expected a capacity rejection"),
        };
        assert_eq!(queue.pending.len(), MAX_PENDING);
        assert!(!needs_queue_retry(&pool, "m").await.unwrap());
        assert!(record_queue_full(&pool, &rejected).await.unwrap());
        assert!(needs_queue_retry(&pool, "m").await.unwrap());

        sqlx::query("UPDATE transcripts SET id = 'replacement' WHERE id = 'row'")
            .execute(&pool).await.unwrap();
        assert!(!record_queue_full(&pool, &rejected).await.unwrap());
        assert!(!needs_queue_retry(&pool, "m").await.unwrap());
    }

    #[tokio::test]
    async fn replacement_reuses_only_analysis_for_current_audio_and_clock() {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        let temp = tempfile::tempdir().unwrap();
        let audio = temp.path().join("audio.wav");
        std::fs::write(&audio, b"audio identity fixture").unwrap();
        sqlx::query("INSERT INTO speaker_preferences (id, analyze_after_save) VALUES (1, 1)").execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO meetings (id, title, created_at, updated_at, folder_path, speaker_audio_clock) VALUES ('m', 'Test', 'now', 'now', ?, 'batch')")
            .bind(temp.path().to_str().unwrap()).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO transcripts (id, meeting_id, transcript, timestamp) VALUES ('replacement', 'm', 'New text', 'now')")
            .execute(&pool).await.unwrap();
        let turns = [Turn { start: 0, end: 16000, speaker: "first".into() }];
        let mut analysis = stabilize(identify_file(&audio).unwrap(), &turns, None);
        analysis.names.insert("speaker-1".into(), "Alex".into());
        analysis.stream = Some(SpeechStream::First);
        analysis.clock = Some(AudioClock::Mlx);
        sqlx::query("INSERT INTO meeting_speaker_analysis (meeting_id, analysis) VALUES ('m', ?)")
            .bind(serde_json::to_string(&analysis).unwrap()).execute(&pool).await.unwrap();
        assert_eq!(automatic_candidate(&pool, "m", true).await.unwrap().unwrap().row, "replacement");
        analysis.stream = Some(SpeechStream::PcmWave16k);
        analysis.clock = Some(AudioClock::Batch);
        sqlx::query("UPDATE meeting_speaker_analysis SET analysis = ? WHERE meeting_id = 'm'")
            .bind(serde_json::to_string(&analysis).unwrap()).execute(&pool).await.unwrap();
        assert!(automatic_candidate(&pool, "m", true).await.unwrap().is_none());
        assert_eq!(analysis.names["speaker-1"], "Alex");
        std::fs::write(&audio, b"changed audio").unwrap();
        assert!(automatic_candidate(&pool, "m", true).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn committed_stop_saves_wait_for_guard_without_receipt_consumer() {
        use crate::audio::recording_commands::{save_detected_stop_transcript, test_stop_guard};
        use crate::database::{manager::DatabaseManager, repositories::transcript::{FolderTranscriptMode, MlxFinalizedRecording, PENDING_MLX_FINAL}};
        use tauri::Listener;

        let temp = tempfile::tempdir().unwrap();
        let app = tauri::test::mock_app();
        let handle = app.handle();
        handle.manage(AppState { db_manager: DatabaseManager::new(
            temp.path().join("test.sqlite").to_str().unwrap(),
            temp.path().join("unused.sqlite").to_str().unwrap(),
        ).await.unwrap() });
        let state = handle.state::<AppState>();
        let pool = state.db_manager.pool();
        let pack = temp.path().join("pack");
        handle.manage(TestPackPath(pack.clone()));
        let mut wav = b"RIFF\x24\x7d\x00\x00WAVEfmt \x10\x00\x00\x00\x01\x00\x01\x00\x80\x3e\x00\x00\x00\x7d\x00\x00\x02\x00\x10\x00data\x00\x7d\x00\x00".to_vec();
        wav.resize(44 + 32000, 0); // One second of mono 16 kHz PCM silence.
        std::fs::write(temp.path().join("audio.wav"), wav).unwrap();
        let events = std::sync::Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
        let received = events.clone();
        handle.listen("speaker-progress", move |event| received.lock().unwrap().push(serde_json::from_str(event.payload()).unwrap()));
        let seen = |id: &str, stage: &str| events.lock().unwrap().iter()
            .filter(|event| event["meeting_id"] == id && event["stage"] == stage).count();
        async fn wait_for(mut condition: impl FnMut() -> bool) {
            tokio::time::timeout(Duration::from_secs(10), async {
                while !condition() { tokio::time::sleep(Duration::from_millis(10)).await; }
            }).await.unwrap();
        }
        let payload = || vec![serde_json::json!({ "id": "live", "text": "Synthetic transcript", "timestamp": "00:01" })];
        let folder = || Some(temp.path().to_str().unwrap().to_owned());
        let guard = test_stop_guard();
        let missing = save_detected_stop_transcript(handle, None, Some(temp.path()), payload(), None).await.unwrap();
        assert!(automatic(pool).await.unwrap());
        assert!(automatic_candidate(pool, &missing, false).await.unwrap().is_none());
        speaker_set_automatic(handle.clone(), handle.state(), false).await.unwrap();
        let off = save_detected_stop_transcript(handle, None, Some(temp.path()), payload(), None).await.unwrap();
        assert!(automatic_candidate(pool, &off, true).await.unwrap().is_none());
        sqlx::query("DELETE FROM speaker_preferences WHERE id = 1").execute(pool).await.unwrap();
        // This fixture passes staging, not verification.
        assets::write_size_only_fixture(&pack);
        let live = save_detected_stop_transcript(handle, None, Some(temp.path()), payload(), None).await.unwrap();
        after_save(handle.clone(), live.clone());
        let rows = super::super::super::common::create_transcript_segments(&[("Final text".into(), 0.0, 900.0)]);
        let final_recording = MlxFinalizedRecording::persist(pool, temp.path(), rows).await.unwrap().unwrap();
        let receipt = final_recording.handoff().0;
        PENDING_MLX_FINAL.publish(final_recording);
        let final_id = save_detected_stop_transcript(handle, None, Some(temp.path()), Vec::new(), Some(receipt)).await.unwrap();
        assert!(save_detected_stop_transcript(handle, None, Some(temp.path()), Vec::new(), Some(receipt)).await.is_none());
        let no_audio = crate::api::api::api_save_transcript(handle.clone(), handle.state(), "Transcript only".into(), payload(), None,
            None, Some(FolderTranscriptMode::PatchLive), None, None).await.unwrap()["meeting_id"].as_str().unwrap().to_owned();
        let empty = save_detected_stop_transcript(handle, None, Some(temp.path()), vec![], None).await.unwrap();
        sqlx::query("CREATE TRIGGER reject_save BEFORE INSERT ON transcripts BEGIN SELECT RAISE(FAIL, 'test failure'); END")
            .execute(pool).await.unwrap();
        assert!(save_detected_stop_transcript(handle, None, Some(temp.path()), payload(), None).await.is_none());
        sqlx::query("DROP TRIGGER reject_save").execute(pool).await.unwrap();

        wait_for(|| seen(&live, "queued") == 1 && seen(&final_id, "queued") == 1).await;
        assert_eq!(seen(&live, "preparing"), 0);
        assert_eq!(seen(&final_id, "preparing"), 0);
        assert_eq!(automatic_candidate(pool, &live, true).await.unwrap().unwrap().clock, AudioClock::Live);
        assert_eq!(automatic_candidate(pool, &final_id, true).await.unwrap().unwrap().clock, AudioClock::Mlx);
        assert!(automatic_candidate(pool, &empty, true).await.unwrap().is_none());
        assert!(automatic_candidate(pool, &no_audio, true).await.unwrap().is_none());
        drop(guard);
        wait_for(|| seen(&live, "failed") == 1 && seen(&final_id, "failed") == 1).await;
        assert_eq!(seen(&live, "preparing"), 1);
        assert_eq!(seen(&final_id, "preparing"), 1);

        // Manual Stop uses the same API after the guard, with no native receipt.
        let busy = recording_starting();
        let manual_save = || crate::api::api::api_save_transcript(handle.clone(), handle.state(), "Manual stop".into(), payload(), folder(),
            None, Some(FolderTranscriptMode::PatchLive), None, None);
        let cancelled = manual_save().await.unwrap()["meeting_id"].as_str().unwrap().to_owned();
        let opted_out = manual_save().await.unwrap()["meeting_id"].as_str().unwrap().to_owned();
        wait_for(|| seen(&cancelled, "queued") == 1 && seen(&opted_out, "queued") == 1).await;
        speaker_cancel(handle.clone(), cancelled.clone());
        after_save(handle.clone(), cancelled.clone());
        speaker_set_automatic(handle.clone(), handle.state(), false).await.unwrap();
        speaker_set_automatic(handle.clone(), handle.state(), true).await.unwrap();
        drop(busy);
        wait_for(|| !AUTOMATIC_QUEUE.lock().unwrap().draining).await;
        assert_eq!(seen(&cancelled, "preparing"), 0);
        assert_eq!(seen(&opted_out, "preparing"), 0);
        assert_eq!(seen(&cancelled, "cancelled"), 1);
        assert_eq!(seen(&opted_out, "skipped"), 1);
        for id in [&off, &missing, &empty, &no_audio] { assert_eq!(seen(id, "queued"), 0); }

        // A retranscription can commit and enqueue while the older callback
        // still holds its lookup result. Keep both callbacks ahead of the drain.
        let replacement = "replacement-race";
        sqlx::query("INSERT INTO meetings (id, title, created_at, updated_at, folder_path, speaker_audio_clock) VALUES (?, 'Test', 'now', 'now', ?, 'batch')")
            .bind(replacement).bind(folder()).execute(pool).await.unwrap();
        sqlx::query("INSERT INTO transcripts (id, meeting_id, transcript, timestamp) VALUES ('race-a', ?, 'Original', 'now')")
            .bind(replacement).execute(pool).await.unwrap();

        let busy = recording_starting();
        let epoch = AUTOMATIC_QUEUE.lock().unwrap().opt_out_epoch;
        let read = tokio::sync::Notify::new();
        let resume = tokio::sync::Notify::new();
        let first = std::cell::Cell::new(true);
        let stale = admit_automatic(epoch, || async {
            let saved = automatic_candidate(pool, replacement, true).await?;
            if first.replace(false) {
                assert_eq!(saved.as_ref().unwrap().row, "race-a");
                read.notify_one();
                resume.notified().await;
            }
            Ok(saved)
        });
        tokio::pin!(stale);
        tokio::time::timeout(Duration::from_secs(10), async {
            tokio::select! {
                _ = read.notified() => {},
                _ = &mut stale => panic!("older lookup did not pause before admission"),
            }
        }).await.unwrap();

        let mut tx = pool.begin().await.unwrap();
        sqlx::query("DELETE FROM transcripts WHERE meeting_id = ?").bind(replacement).execute(&mut *tx).await.unwrap();
        sqlx::query("INSERT INTO transcripts (id, meeting_id, transcript, timestamp) VALUES ('race-b', ?, 'Replacement', 'now')")
            .bind(replacement).execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        let lookup = || automatic_candidate(pool, replacement, true);
        assert!(matches!(admit_automatic(epoch, lookup).await, Ok(Some(true))));
        resume.notify_one();
        assert!(matches!(stale.await, Ok(None)));
        assert_eq!(AUTOMATIC_QUEUE.lock().unwrap().pending.front().unwrap().row, "race-b");
        assert_eq!(seen(replacement, "preparing"), 0);

        drop(busy);
        tokio::time::timeout(Duration::from_secs(10), drain_automatic(handle, pool)).await.unwrap();
        assert_eq!(seen(replacement, "preparing"), 1);
        assert_eq!(seen(replacement, "failed"), 1); // The fixture pack fails verification.
        assert_eq!(seen(replacement, "skipped"), 0);
        assert!(matches!(admit_automatic(epoch, lookup).await, Ok(None)));
    }

    #[tokio::test]
    async fn manual_speaker_assignment_survives_reload_on_unaligned_audio() {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        let folder = tempfile::tempdir().unwrap();
        let audio = folder.path().join("audio.wav");
        std::fs::write(&audio, b"audio identity fixture").unwrap();
        sqlx::query("INSERT INTO meetings (id, title, created_at, updated_at, folder_path) VALUES ('m', 'Test', 'now', 'now', ?), ('other', 'Other', 'now', 'now', ?)")
            .bind(folder.path().to_str().unwrap()).bind(folder.path().to_str().unwrap())
            .execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO transcripts (id, meeting_id, transcript, timestamp) VALUES ('row', 'm', 'Keep this text', '00:10'), ('next', 'm', 'Next row', '00:20'), ('foreign', 'other', 'Other text', '00:10')")
            .execute(&pool).await.unwrap();
        let turns = [Turn { start: 0, end: 96000, speaker: "helper-1".into() }];
        let identity = identify_file(&audio).unwrap();
        let mut analysis = stabilize(identity.clone(), &turns, None);
        analysis.stream = Some(SpeechStream::First);
        analysis.names.insert("speaker-1".into(), "Alex".into());
        sqlx::query("INSERT INTO meeting_speaker_analysis (meeting_id, analysis) VALUES ('m', ?)")
            .bind(serde_json::to_string(&analysis).unwrap()).execute(&pool).await.unwrap();

        assert!(assign(&pool, "m", "foreign", Some("speaker-1".into()), None, None).await.is_err());
        assert!(assign(&pool, "m", "row", Some("unrecognized".into()), None, None).await.is_err());
        let saved = assign(&pool, "m", "row", Some("speaker-1".into()), None, None).await.unwrap();
        assert!(saved[0].manual);
        assert_eq!(saved[0].label, "Alex");

        let (_, _, previous) = meeting(&pool, "m").await.unwrap();
        let mut next = stabilize(identity, &turns, read_analysis(previous.as_deref()));
        next.names.insert("speaker-1".into(), "Alex Rivera".into());
        sqlx::query("UPDATE meeting_speaker_analysis SET analysis = ? WHERE meeting_id = 'm'")
            .bind(serde_json::to_string(&next).unwrap()).execute(&pool).await.unwrap();
        let mut rows = [("row", "Keep this text"), ("next", "Next row")].map(|(id, text)| MeetingTranscript {
            id: id.into(), text: text.into(), timestamp: "now".into(),
            audio_start_time: None, audio_end_time: None, duration: None, speaker_text: None, speaker_word_starts: None,
        });

        decorate(&pool, "m", &mut rows).await.unwrap();
        let group = &rows[0].speaker_text.as_ref().unwrap()[0];
        assert!(group.manual);
        assert_eq!(group.speaker_id.as_deref(), Some("speaker-1"));
        assert_eq!(group.label, "Alex Rivera");
        assert_eq!(group.text, "Keep this text");
        assert_eq!(rows[1].speaker_text.as_ref().unwrap()[0].kind, SpeakerKind::Unknown);

        let cleared = assign(&pool, "m", "row", None, None, None).await.unwrap();
        assert_eq!(cleared[0].kind, SpeakerKind::Unknown);
        assert!(!cleared[0].manual);
        decorate(&pool, "m", &mut rows).await.unwrap();
        assert_eq!(rows[0].speaker_text.as_ref().unwrap()[0].kind, SpeakerKind::Unknown);
    }

    #[tokio::test]
    async fn naming_a_suggested_speaker_applies_to_matching_sections_only() {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        let folder = tempfile::tempdir().unwrap();
        let audio = folder.path().join("audio.wav");
        std::fs::write(&audio, b"audio identity fixture").unwrap();
        sqlx::query("INSERT INTO meetings (id, title, created_at, updated_at, folder_path, speaker_audio_clock) VALUES ('m', 'Test', 'now', 'now', ?, 'batch')")
            .bind(folder.path().to_str().unwrap()).execute(&pool).await.unwrap();
        let turns = [Turn { start: 0, end: 32000, speaker: "one".into() }, Turn { start: 32000, end: 64000, speaker: "two".into() }];
        let mut analysis = stabilize(identify_file(&audio).unwrap(), &turns, None);
        analysis.stream = Some(SpeechStream::Unverified);
        sqlx::query("INSERT INTO meeting_speaker_analysis (meeting_id, analysis) VALUES ('m', ?)")
            .bind(serde_json::to_string(&analysis).unwrap()).execute(&pool).await.unwrap();
        let mut rows = [
            ("row", 0.5, 1.5), ("next", 0.7, 1.4), ("other-speaker", 2.5, 3.5),
            ("ambiguous", 1.9, 2.1), ("already-assigned", 0.5, 1.5),
        ].map(|(id, start, end)| MeetingTranscript {
            id: id.into(), text: "Test text".into(), timestamp: "now".into(),
            audio_start_time: Some(start), audio_end_time: Some(end), duration: Some(end - start), speaker_text: None, speaker_word_starts: None,
        });
        for row in &rows {
            sqlx::query("INSERT INTO transcripts (id, meeting_id, transcript, timestamp, audio_start_time, audio_end_time) VALUES (?, 'm', ?, 'now', ?, ?)")
                .bind(&row.id).bind(&row.text).bind(row.audio_start_time).bind(row.audio_end_time).execute(&pool).await.unwrap();
        }
        assign(&pool, "m", "already-assigned", Some("speaker-2".into()), None, None).await.unwrap();
        decorate(&pool, "m", &mut rows).await.unwrap();
        let hinted = &rows[0].speaker_text.as_ref().unwrap()[0];
        assert_eq!(hinted.kind, SpeakerKind::Unknown);
        assert!(hinted.speaker_id.is_none());
        assert_eq!(hinted.suggested_speaker_id.as_deref(), Some("speaker-1"));
        let timeline = Timeline::from_turns(turns.to_vec());
        assert_eq!(suggested_speaker(&timeline, Some((1.9, 2.1)), true), None);
        assert_eq!(suggested_speaker(&timeline, Some((0.5, 1.5)), false), None);
        assert!(assign(&pool, "m", "row", Some("speaker-2".into()), None, Some("Wrong")).await.is_err());
        let assigned = assign(&pool, "m", "row", Some("speaker-1".into()), None, Some("  Alice  ")).await.unwrap();
        assert!(assigned[0].manual);
        assert_eq!(assigned[0].label, "Alice");
        decorate(&pool, "m", &mut rows).await.unwrap();
        assert_eq!(rows[0].speaker_text.as_ref().unwrap()[0].label, "Alice");
        let next = &rows[1].speaker_text.as_ref().unwrap()[0];
        assert!(next.manual);
        assert_eq!(next.label, "Alice");
        let other = &rows[2].speaker_text.as_ref().unwrap()[0];
        assert_eq!(other.kind, SpeakerKind::Unknown);
        assert_eq!(other.suggested_speaker_id.as_deref(), Some("speaker-2"));
        let ambiguous = &rows[3].speaker_text.as_ref().unwrap()[0];
        assert_eq!(ambiguous.kind, SpeakerKind::Unknown);
        assert!(ambiguous.suggested_speaker_id.is_none());
        let prior = &rows[4].speaker_text.as_ref().unwrap()[0];
        assert!(prior.manual);
        assert_eq!(prior.label, "Speaker 2");

        let cleared = assign(&pool, "m", "next", None, None, None).await.unwrap();
        assert_eq!(cleared[0].kind, SpeakerKind::Unknown);
        assert_eq!(cleared[0].suggested_speaker_id.as_deref(), Some("speaker-1"));
        let (_, _, previous) = meeting(&pool, "m").await.unwrap();
        let mut reanalyzed = stabilize(identify_file(&audio).unwrap(), &turns, read_analysis(previous.as_deref()));
        reanalyzed.stream = Some(SpeechStream::Unverified);
        sqlx::query("UPDATE meeting_speaker_analysis SET analysis = ? WHERE meeting_id = 'm'")
            .bind(serde_json::to_string(&reanalyzed).unwrap()).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO transcripts (id, meeting_id, transcript, timestamp, audio_start_time, audio_end_time) VALUES ('new-match', 'm', 'Matching text', 'now', 0.5, 1.5)")
            .execute(&pool).await.unwrap();
        rename(&pool, "m", "speaker-1", "Raj").await.unwrap();
        decorate(&pool, "m", &mut rows).await.unwrap();
        assert_eq!(rows[0].speaker_text.as_ref().unwrap()[0].label, "Raj");
        assert_eq!(rows[1].speaker_text.as_ref().unwrap()[0].kind, SpeakerKind::Unknown);
        assert_eq!(rows[4].speaker_text.as_ref().unwrap()[0].label, "Speaker 2");
        let (_, _, saved) = meeting(&pool, "m").await.unwrap();
        let saved = read_analysis(saved.as_deref()).unwrap();
        assert!(saved.cleared_assignments.contains("next"));
        assert!(!saved.assignments.contains_key("new-match"));

        let new_match = assign(&pool, "m", "new-match", Some("speaker-1".into()), None, Some("Raj")).await.unwrap();
        assert_eq!(new_match[0].label, "Raj");
        decorate(&pool, "m", &mut rows).await.unwrap();
        assert_eq!(rows[1].speaker_text.as_ref().unwrap()[0].kind, SpeakerKind::Unknown);
        let confirmed = assign(&pool, "m", "next", Some("speaker-1".into()), None, None).await.unwrap();
        assert_eq!(confirmed[0].label, "Raj");
        let (_, _, saved) = meeting(&pool, "m").await.unwrap();
        assert!(!read_analysis(saved.as_deref()).unwrap().cleared_assignments.contains("next"));
    }

    #[tokio::test]
    async fn manual_passage_assignment_preserves_neighbors_and_rejects_stale_text() {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        let folder = tempfile::tempdir().unwrap();
        let audio = folder.path().join("audio.wav");
        std::fs::write(&audio, b"audio identity fixture").unwrap();
        sqlx::query("INSERT INTO meetings (id, title, created_at, updated_at, folder_path, speaker_audio_clock) VALUES ('m', 'Test', 'now', 'now', ?, 'mlx')")
            .bind(folder.path().to_str().unwrap()).execute(&pool).await.unwrap();
        let turns = [
            Turn { start: 0, end: 24000, speaker: "helper-1".into() },
            Turn { start: 80000, end: 96000, speaker: "helper-2".into() },
        ];
        let identity = identify_file(&audio).unwrap();
        let mut analysis = stabilize(identity, &turns, None);
        analysis.stream = Some(SpeechStream::First);
        sqlx::query("INSERT INTO meeting_speaker_analysis (meeting_id, analysis) VALUES ('m', ?)")
            .bind(serde_json::to_string(&analysis).unwrap()).execute(&pool).await.unwrap();
        let word_times = |text: &str| serde_json::to_string(&super::super::TextBoundWordTimes::new(text, vec![
            WordTime { sample: 8000, byte: 0 }, WordTime { sample: 40000, byte: 6 },
        ])).unwrap();
        let original = "Known mystery";
        sqlx::query("INSERT INTO transcripts (id, meeting_id, transcript, timestamp, audio_start_time, audio_end_time, speaker_word_times) VALUES ('row', 'm', ?, '00:00', 0, 3, ?)")
            .bind(original).bind(word_times(original)).execute(&pool).await.unwrap();
        let mut rows = [MeetingTranscript {
            id: "row".into(), text: original.into(), timestamp: "now".into(),
            audio_start_time: Some(0.0), audio_end_time: Some(3.0), duration: Some(3.0), speaker_text: None, speaker_word_starts: None,
        }];
        decorate(&pool, "m", &mut rows).await.unwrap();
        let groups = rows[0].speaker_text.as_ref().unwrap();
        assert_eq!(groups[0].speaker_id.as_deref(), Some("speaker-1"));
        assert!(groups[0].passage_key.is_none());
        assert_eq!(groups[1].kind, SpeakerKind::Unknown);
        let key = groups[1].passage_key.clone().unwrap();
        assert!(assign(&pool, "m", "row", Some("speaker-2".into()), None, None).await.is_err());
        let saved = assign(&pool, "m", "row", Some("speaker-2".into()), Some(&key), None).await.unwrap();
        assert_eq!(saved[0].speaker_id.as_deref(), Some("speaker-1"));
        assert_eq!(saved[1].speaker_id.as_deref(), Some("speaker-2"));
        assert!(saved[1].manual);
        assert_eq!(saved[0].text, "Known ");
        assert_eq!(saved[1].text, "mystery");
        decorate(&pool, "m", &mut rows).await.unwrap();
        assert!(rows[0].speaker_text.as_ref().unwrap()[1].manual);
        let (_, _, saved) = meeting(&pool, "m").await.unwrap();
        let mut analysis = read_analysis(saved.as_deref()).unwrap();
        let original_turns = analysis.turns.clone();
        analysis.turns[0].end = 48000;
        sqlx::query("UPDATE meeting_speaker_analysis SET analysis = ? WHERE meeting_id = 'm'")
            .bind(serde_json::to_string(&analysis).unwrap()).execute(&pool).await.unwrap();
        decorate(&pool, "m", &mut rows).await.unwrap();
        let reanalyzed = rows[0].speaker_text.as_ref().unwrap();
        assert_eq!(reanalyzed[0].speaker_id.as_deref(), Some("speaker-1"));
        assert_eq!(reanalyzed[1].speaker_id.as_deref(), Some("speaker-2"));
        assert!(reanalyzed[1].manual);
        assert_eq!(reanalyzed[1].text, "mystery");
        let cleared = assign(&pool, "m", "row", None, Some(&key), None).await.unwrap();
        assert_eq!(cleared.len(), 1);
        assert_eq!(cleared[0].speaker_id.as_deref(), Some("speaker-1"));
        assert_eq!(cleared[0].text, original);

        let (_, _, saved) = meeting(&pool, "m").await.unwrap();
        let mut cleared_analysis = read_analysis(saved.as_deref()).unwrap();
        assert!(cleared_analysis.cleared_assignments.contains("row"));
        let merged_timeline = Timeline::from_turns(cleared_analysis.turns.clone());
        assert_eq!(suggested_speaker(&merged_timeline, Some((0.0, 3.0)), true), Some("speaker-1"));
        let mut db = pool.acquire().await.unwrap();
        confirm_matching_suggestions(&mut db, "m", "speaker-1", &merged_timeline, &mut cleared_analysis).await.unwrap();
        assert!(!cleared_analysis.assignments.contains_key("row"));
        drop(db);

        analysis.turns = original_turns;
        sqlx::query("UPDATE meeting_speaker_analysis SET analysis = ? WHERE meeting_id = 'm'")
            .bind(serde_json::to_string(&analysis).unwrap()).execute(&pool).await.unwrap();
        let revised = "Known edited!";
        sqlx::query("UPDATE transcripts SET transcript = ? WHERE id = 'row'")
            .bind(revised).execute(&pool).await.unwrap();
        sqlx::query("UPDATE transcripts SET speaker_word_times = ? WHERE id = 'row'")
            .bind(word_times(revised)).execute(&pool).await.unwrap();
        rows[0].text = revised.into();
        decorate(&pool, "m", &mut rows).await.unwrap();
        let recalc = &rows[0].speaker_text.as_ref().unwrap()[1];
        assert_eq!(recalc.kind, SpeakerKind::Unknown);
        assert_ne!(recalc.passage_key.as_deref(), Some(key.as_str()));
        assert!(assign(&pool, "m", "row", Some("speaker-2".into()), Some(&key), None).await.is_err());

        // A disputed passage is also editable when the model reports overlap.
        analysis.turns[0].end = 48_000;
        analysis.turns[1].start = 32_000;
        sqlx::query("UPDATE meeting_speaker_analysis SET analysis = ? WHERE meeting_id = 'm'")
            .bind(serde_json::to_string(&analysis).unwrap()).execute(&pool).await.unwrap();
        decorate(&pool, "m", &mut rows).await.unwrap();
        let overlap = &rows[0].speaker_text.as_ref().unwrap()[1];
        assert_eq!(overlap.kind, SpeakerKind::Overlap);
        let key = overlap.passage_key.as_deref().unwrap();
        let corrected = assign(&pool, "m", "row", Some("speaker-2".into()), Some(key), None).await.unwrap();
        assert_eq!(corrected[0].speaker_id.as_deref(), Some("speaker-1"));
        assert_eq!(corrected[1].speaker_id.as_deref(), Some("speaker-2"));
        assert!(corrected[1].manual);
        let cleared = assign(&pool, "m", "row", None, Some(key), None).await.unwrap();
        assert_eq!(cleared[1].kind, SpeakerKind::Overlap);
    }

    #[tokio::test]
    async fn long_resampled_batch_audio_keeps_timeline_but_not_text_attribution() {
        let folder = tempfile::tempdir().unwrap();
        let ffmpeg = super::super::super::ffmpeg::find_local_ffmpeg_path().unwrap();
        let cancel = CancellationToken::new();
        for (extension, unverified, legacy) in [
            ("wav", SpeechStream::Unverified, SpeechStream::PcmWave),
            ("mkv", SpeechStream::UnverifiedBatchAuto, SpeechStream::BatchAuto),
        ] {
            let audio = folder.path().join(format!("audio.{extension}"));
            assert!(std::process::Command::new(&ffmpeg)
                .args(["-nostdin", "-v", "error", "-f", "lavfi", "-i", "anullsrc=r=48000:cl=mono", "-t", "301", "-c:a", "pcm_s16le"])
                .arg(&audio).status().unwrap().success());
            assert_eq!(stream_for(&audio, Some("batch"), false, &cancel).await, unverified);
            let turns = [Turn { start: 0, end: 960000, speaker: "helper-0".into() }];
            let mut analysis = stabilize(identify_file(&audio).unwrap(), &turns, None);
            analysis.names.insert("speaker-1".into(), "Saved name".into());
            for stream in [unverified, legacy] {
                analysis.stream = Some(stream);
                let persisted = serde_json::to_string(&analysis).unwrap();
                let result = read_analysis(Some(&persisted)).unwrap();
                assert!(!aligned(&result, Some("batch"), false));
                assert_eq!(result.names["speaker-1"], "Saved name");
                assert_eq!(result.turns[0].end, 960000);
            }
        }
        let wav = folder.path().join("long-16k.wav");
        assert!(std::process::Command::new(&ffmpeg)
            .args(["-nostdin", "-v", "error", "-f", "lavfi", "-i", "anullsrc=r=16000:cl=mono", "-t", "901", "-c:a", "pcm_s16le"])
            .arg(&wav).status().unwrap().success());
        assert_eq!(stream_for(&wav, Some("batch"), false, &cancel).await, SpeechStream::PcmWave16k);
    }

    #[tokio::test]
    async fn single_track_aac_edit_list_does_not_label_unaligned_text() {
        let folder = tempfile::tempdir().unwrap();
        let audio = folder.path().join("audio.m4a");
        let ffmpeg = super::super::super::ffmpeg::find_local_ffmpeg_path().unwrap();
        assert!(std::process::Command::new(ffmpeg)
            .args(["-nostdin", "-v", "error", "-f", "lavfi", "-i",
                "aevalsrc=if(lt(t\\,3)\\,0\\,0.25*sin(2*PI*440*t)):s=48000:d=8",
                "-c:a", "aac", "-use_editlist", "1"])
            .arg(&audio).status().unwrap().success());
        let mut bytes = std::fs::read(&audio).unwrap();
        let entries: Vec<_> = bytes.windows(8).enumerate()
            .filter_map(|(i, entry)| (entry == b"\0\0\0\x1celst").then_some(i + 8)).collect();
        assert_eq!(entries.len(), 1);
        let start = entries[0];
        assert_eq!(&bytes[start..start + 8], &[0, 0, 0, 0, 0, 0, 0, 1]);
        assert_eq!(&bytes[start + 8..start + 20], &[0, 0, 31, 64, 0, 0, 4, 0, 0, 1, 0, 0]);
        bytes[start + 8..start + 12].copy_from_slice(&5000u32.to_be_bytes());
        bytes[start + 12..start + 16].copy_from_slice(&145024u32.to_be_bytes());
        std::fs::write(&audio, bytes).unwrap();

        use crate::audio::decoder::decode_audio_file;
        let asr = decode_audio_file(&audio).unwrap();
        assert_eq!((asr.channels, asr.sample_rate, asr.samples.len()), (1, 48000, 385024));
        let peak = |samples: &[f32]| samples.iter().map(|x| x.abs()).fold(0.0f32, f32::max);
        assert_eq!(peak(&asr.samples[..24000]), 0.0);
        let stream = stream_for(&audio, Some("batch"), false, &CancellationToken::new()).await;
        assert_eq!(stream, SpeechStream::Unverified);
        let wav = folder.path().join("comparison.wav");
        decode(&audio, &wav, stream, &CancellationToken::new(), |_| {}).await.unwrap();
        let diarization = decode_audio_file(&wav).unwrap();
        assert_eq!((diarization.channels, diarization.sample_rate, diarization.samples.len()), (1, 16000, 80000));
        let first_peak = peak(&diarization.samples[..8000]);
        assert!(first_peak > 0.2);
        println!("Edited M4A: batch ASR {:.6} s, opening peak 0; speaker PCM {:.6} s, opening peak {first_peak:.6}",
            asr.samples.len() as f64 / 48000.0, diarization.samples.len() as f64 / 16000.0);
        std::fs::remove_file(wav).unwrap();

        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        sqlx::query("INSERT INTO meetings (id, title, created_at, updated_at, folder_path, speaker_audio_clock) VALUES ('m', 'Test', 'now', 'now', ?, 'batch')")
            .bind(folder.path().to_str().unwrap()).execute(&pool).await.unwrap();
        let turn = Turn { start: 0, end: 80000, speaker: "helper-0".into() };
        let mut analysis = stabilize(identify_file(&audio).unwrap(), &[turn], None);
        analysis.names.insert("speaker-1".into(), "Keep my name".into());
        for provenance in [SpeechStream::NativeSingle, stream] {
            analysis.stream = Some(provenance);
            let saved = serde_json::to_string(&analysis).unwrap();
            sqlx::query("INSERT OR REPLACE INTO meeting_speaker_analysis (meeting_id, analysis) VALUES ('m', ?)")
                .bind(&saved).execute(&pool).await.unwrap();
            let mut row = [MeetingTranscript { id: "t".into(), text: "Keep this transcript".into(), timestamp: "now".into(),
                audio_start_time: Some(3.0), audio_end_time: Some(4.0), duration: Some(1.0), speaker_text: None, speaker_word_starts: None }];
            decorate(&pool, "m", &mut row).await.unwrap();
            let group = &row[0].speaker_text.as_ref().unwrap()[0];
            assert_eq!(group.kind, SpeakerKind::Unknown);
            assert_eq!(group.text, "Keep this transcript");
            let retained: String = sqlx::query_scalar("SELECT analysis FROM meeting_speaker_analysis WHERE meeting_id = 'm'")
                .fetch_one(&pool).await.unwrap();
            assert_eq!(retained, saved);
        }
    }

    #[test]
    fn legacy_reserved_and_duplicate_names_keep_distinct_identity_groups() {
        let timeline = Timeline::from_rttm(concat!(
            "SPEAKER meeting 1 0 3 <NA> <NA> speaker-1 <NA> <NA>\n",
            "SPEAKER meeting 1 2 3 <NA> <NA> speaker-2 <NA> <NA>\n",
        ), "meeting").unwrap();
        let words = [WordTime { byte: 0, sample: 16000 }, WordTime { byte: 3, sample: 40000 },
            WordTime { byte: 8, sample: 56000 }, WordTime { byte: 12, sample: 88000 }];
        let text = "One both two gap";
        for (a, b) in [("Overlap", "Unknown"), ("Alex", "alex")] {
            let names = display_names(&BTreeMap::from([("speaker-1".into(), a.into()), ("speaker-2".into(), b.into())]));
            let groups = annotate(&timeline, &names, text, Some((1.0, 6.0)), Some(&words));
            assert_eq!(groups.iter().map(|p| (&p.kind, p.speaker_id.as_deref(), p.label.as_str())).collect::<Vec<_>>(), [
                (&SpeakerKind::Speaker, Some("speaker-1"), format!("[speaker-1] {a}").as_str()),
                (&SpeakerKind::Overlap, None, "Overlap"),
                (&SpeakerKind::Speaker, Some("speaker-2"), format!("[speaker-2] {b}").as_str()),
                (&SpeakerKind::Unknown, None, "Unknown"),
            ]);
            assert_eq!(groups.iter().map(|p| p.text.as_str()).collect::<String>(), text);
            let identical = BTreeMap::from([("speaker-1".into(), "Alex".into()), ("speaker-2".into(), "Alex".into())]);
            let adjacent = [WordTime { byte: 0, sample: 16000 }, WordTime { byte: 3, sample: 56000 }];
            assert_eq!(annotate(&timeline, &identical, "One two", Some((1.0, 4.0)), Some(&adjacent)).len(), 2);
        }
    }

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
        assert_eq!(clock, "mlx");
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
        let mut analysis = stabilize(identify_file(&audio).unwrap(), timeline.turns(), None);
        analysis.stream = Some(SpeechStream::First);
        sqlx::query("INSERT INTO meeting_speaker_analysis (meeting_id, analysis) VALUES (?, ?)")
            .bind(&id).bind(serde_json::to_string(&analysis).unwrap()).execute(&pool).await.unwrap();
        let mut rows: Vec<_> = stored.iter().map(|r| MeetingTranscript {
            id: r.0.clone(), text: r.1.clone(), timestamp: r.2.clone(),
            audio_start_time: Some(r.3), audio_end_time: Some(r.4), duration: Some(r.5), speaker_text: None, speaker_word_starts: None,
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
    fn a_twenty_millisecond_opening_blip_does_not_split_a_sentence() {
        let timeline = Timeline::from_rttm(concat!(
            "SPEAKER meeting 1 31.98 0.020 <NA> <NA> speaker-3 <NA> <NA>\n",
            "SPEAKER meeting 1 32.00 0.800 <NA> <NA> speaker-4 <NA> <NA>\n",
        ), "meeting").unwrap();
        let text = "A small example.";
        let words = [WordTime { byte: 0, sample: 511_680 }, WordTime { byte: 1, sample: 514_400 },
            WordTime { byte: 7, sample: 518_400 }];
        let names = BTreeMap::from([("speaker-4".into(), "Named speaker".into())]);
        let groups = annotate(&timeline, &names, text, Some((31.9, 32.75)), Some(&words));
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].speaker_id.as_deref(), Some("speaker-4"));
        assert_eq!(groups[0].label, "Named speaker");
        assert_eq!(groups[0].text, text);
    }

    #[test]
    fn legacy_mac_source_file_cannot_hide_an_identified_speaker() {
        let folder = tempfile::tempdir().unwrap();
        let audio = folder.path().join("audio.mp4");
        let legacy = source_tracks::capture_clock_path(&audio);
        std::fs::write(&audio, b"saved recording").unwrap();
        std::fs::write(&legacy, b"legacy mixer clock tracks").unwrap();
        let timeline = Timeline::from_turns(vec![
            Turn { start: 0, end: 16_000, speaker: "voice".into() },
        ]);
        let mut analysis = stabilize(identify_file(&audio).unwrap(), timeline.turns(), None);
        let spans = timeline.source_spans(&[source_tracks::Activity::Both; 50]);
        assert!(!spans.is_empty());
        analysis.source = Some((identify_file(&legacy).unwrap(), spans));
        let timeline = analysis.attachment_timeline(folder.path().to_str());
        assert_eq!(timeline.word(0.2, 0.4), Attribution::Speaker("speaker-1"));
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
    #[ignore = "requires the synthetic two-speaker fixture and an isolated copy of the pinned speaker pack"]
    async fn final_mlx_save_analyzes_speakers_by_default_and_labels_the_transcript() {
        use crate::api::api::{api_get_meeting_transcripts, api_save_transcript};
        use crate::database::{
            manager::DatabaseManager,
            repositories::transcript::{MlxFinalizedRecording, PENDING_MLX_FINAL},
        };

        let fixture = PathBuf::from(std::env::var_os("MEETILY_SPEAKER_FIXTURES").expect("set MEETILY_SPEAKER_FIXTURES"));
        let pack = PathBuf::from(std::env::var_os("MEETILY_SPEAKER_TEST_PACK").expect("set MEETILY_SPEAKER_TEST_PACK"));
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().join("synthetic-meeting");
        std::fs::create_dir(&folder).unwrap();
        assert!(std::process::Command::new(super::super::super::ffmpeg::find_local_ffmpeg_path().unwrap())
            .args(["-nostdin", "-v", "error", "-i"]).arg(fixture.join("two.wav"))
            .args(["-c:a", "aac"]).arg(folder.join("audio.mp4")).status().unwrap().success());

        let app = tauri::test::mock_app();
        let handle = app.handle();
        handle.manage(AppState { db_manager: DatabaseManager::new(
            temp.path().join("test.sqlite").to_str().unwrap(),
            temp.path().join("unused.sqlite").to_str().unwrap(),
        ).await.unwrap() });
        handle.manage(TestPackPath(pack));
        let state = handle.state::<AppState>();
        assert!(automatic(state.db_manager.pool()).await.unwrap());

        // Two intervals wholly inside different voices in the synthetic fixture.
        let rows = super::super::super::common::create_transcript_segments(&[
            ("First synthetic voice.".into(), 1500.0, 3500.0),
            ("Second synthetic voice.".into(), 6500.0, 8500.0),
        ]);
        let final_recording = MlxFinalizedRecording::persist(state.db_manager.pool(), &folder, rows)
            .await.unwrap().unwrap();
        let receipt = final_recording.handoff().0;
        PENDING_MLX_FINAL.publish(final_recording);
        let saved = api_save_transcript(handle.clone(), handle.state(), "Synthetic speaker test".into(), vec![],
            Some(folder.to_str().unwrap().to_owned()), None, None, Some(receipt), None).await.unwrap();
        let id = saved["meeting_id"].as_str().unwrap();
        let state = tokio::time::timeout(Duration::from_secs(120), async {
            loop {
                let state = speaker_state(handle.clone(), handle.state(), id.into()).await.unwrap();
                if let Some(job) = state.job.as_ref() {
                    assert!(job.stage != "failed", "{:?}", job.error);
                    if job.stage == "complete" { break state; }
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }).await.expect("automatic speaker analysis did not finish");
        assert_eq!(state.speakers.len(), 2);
        let transcript = api_get_meeting_transcripts(handle.clone(), id.into(), 20, 0, handle.state()).await.unwrap();
        let speaker_ids = transcript.transcripts.iter().flat_map(|row| row.speaker_text.iter().flatten())
            .filter_map(|passage| passage.speaker_id.as_deref()).collect::<BTreeSet<_>>();
        assert_eq!(speaker_ids.len(), 2);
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
            let clock = if name == "two" { "mlx" } else { "batch" };
            let stream = stream_for(&source, Some(clock), false, &cancel).await;
            assert_eq!(stream, if name == "two" { SpeechStream::First } else { SpeechStream::PcmWave16k });
            let duration = decode(&source, &wav, stream, &cancel, |_| {}).await.unwrap();
            if stream == SpeechStream::PcmWave16k {
                let asr = crate::audio::decoder::decode_audio_file(&source).unwrap();
                let speaker_pcm = crate::audio::decoder::decode_audio_file(&wav).unwrap();
                assert_eq!((asr.sample_rate, asr.channels), (16000, 1));
                assert_eq!(asr.samples, speaker_pcm.samples, "PCM clocks differ for {name}");
            }
            let timeline = worker::analyze(&pack.join("speakrs"), &pack, &wav, duration, &cancel, |_| {}).await.unwrap();
            assert_eq!(timeline.turns().iter().map(|t| &t.speaker).collect::<BTreeSet<_>>().len(), count);
            assert!(timeline.turns().windows(2).all(|w| w[0].start <= w[1].start));
            if name == "overlap" { assert_eq!(timeline.attribute(10.0, 10.2), Attribution::Overlap); }
        }
        let mux = |path: &Path| {
            std::process::Command::new(super::super::super::ffmpeg::find_local_ffmpeg_path().unwrap())
                .args(["-nostdin", "-v", "error", "-i"]).arg(fixtures.join("two.wav"))
                .arg("-i").arg(fixtures.join("three.wav"))
                .args(["-map", "0:a:0", "-map", "1:a:0", "-disposition:a:0", "0", "-disposition:a:1", "default", "-ac:a:1", "2", "-c:a", "pcm_s16le"])
                .arg(path).status().unwrap().success()
        };
        let multitrack = sandbox.path().join("multitrack.mkv");
        assert!(mux(&multitrack));
        let asr = crate::audio::decoder::decode_audio_file(&multitrack).unwrap();
        let reference = crate::audio::decoder::decode_audio_file(&fixtures.join("three.wav")).unwrap();
        assert_eq!(asr.channels, 2);
        assert_eq!(asr.samples.len() / 2, reference.samples.len());
        let batch = stream_for(&multitrack, Some("batch"), false, &cancel).await;
        assert_eq!(batch, SpeechStream::BatchAuto16k);
        assert_eq!(stream_for(&multitrack, Some("saved"), false, &cancel).await, batch);
        assert_eq!(stream_for(&multitrack, None, true, &cancel).await, batch);
        for (mode, count) in [(SpeechStream::First, 2), (batch, 3)] {
            let wav = sandbox.path().join(format!("multitrack-{count}.wav"));
            let duration = decode(&multitrack, &wav, mode, &cancel, |_| {}).await.unwrap();
            let timeline = worker::analyze(&pack.join("speakrs"), &pack, &wav, duration, &cancel, |_| {}).await.unwrap();
            assert_eq!(timeline.turns().iter().map(|turn| &turn.speaker).collect::<BTreeSet<_>>().len(), count);
            println!("Multitrack MKV {mode:?}: {count} speakers (ASR selects the stereo default track)");
        }
        let multitrack_native = sandbox.path().join("multitrack.mov");
        assert!(mux(&multitrack_native));
        assert_eq!(stream_for(&multitrack_native, Some("batch"), false, &cancel).await, SpeechStream::Unverified);
        let mut result = stabilize(identify_file(&multitrack_native).unwrap(), &[], None);
        assert!(!aligned(&result, Some("saved"), false)); // No stream evidence in legacy analysis.
        result.stream = Some(SpeechStream::Unverified);
        assert!(!aligned(&result, Some("batch"), false));
        let long = fixtures.join("long.wav");
        let result = worker::analyze(&pack.join("speakrs"), &pack, &long, 569.0, &cancel, |elapsed| {
            if elapsed.as_secs() >= 2 { cancel.cancel(); }
        }).await;
        assert_eq!(result.unwrap_err(), worker::AnalysisError::Cancelled);
    }
}
