// audio/transcription/worker.rs
//
// Parallel transcription worker pool and chunk processing logic.

use super::engine::TranscriptionEngine;
use super::provider::TranscriptionError;
use crate::audio::{recording_state::RecordingState, AudioChunk};
use super::live_caption::{self, Draft, Mailbox, Tail, Word, RATE};
use log::{debug, error, info, warn};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Runtime};

// Sequence counter for transcript updates
static SEQUENCE_COUNTER: AtomicU64 = AtomicU64::new(0);

// Speech detection flag - reset per recording session
static SPEECH_DETECTED_EMITTED: AtomicBool = AtomicBool::new(false);

/// Reset the speech detected flag for a new recording session
pub fn reset_speech_detected_flag() {
    SPEECH_DETECTED_EMITTED.store(false, Ordering::SeqCst);
}

/// Returns true if the transcript text is non-trivial and should be emitted.
/// Filters empty/whitespace-only text; no confidence gating is applied.
fn should_emit_transcript(text: &str) -> bool {
    !text.trim().is_empty()
}

fn take_mlx_caption_failure_notice(uses_mlx: bool, reported: &mut bool, refines: bool) -> Option<serde_json::Value> {
    if !uses_mlx || std::mem::replace(reported, true) {
        return None;
    }
    Some(serde_json::json!({
        "error": "Lightning (MLX) decoder stopped",
        "userMessage": if refines {
            "Live captions stopped. Meetily will try again from saved audio when you stop recording."
        } else {
            "Live captions stopped. Recording continues."
        },
        "actionable": false,
        "phase": "recoverable"
    }))
}

fn should_log_transcript_snippet(accepted_count: u64) -> bool {
    accepted_count <= 5 || accepted_count % 25 == 0
}

#[derive(Default)]
struct WorkerLogStats {
    queued: u64,
    completed: u64,
    emitted: u64,
    empty: u64,
    too_short: u64,
    failed: u64,
    model_not_loaded_failures: u64,
    engine_failures: u64,
    unsupported_language_failures: u64,
    speech_detected_emit_failures: u64,
    transcript_update_emit_failures: u64,
    max_queue_depth: u64,
    total_processing_duration: Duration,
    confidence_total: f64,
    confidence_count: u64,
}

enum WorkerFailureCategory {
    ModelNotLoaded,
    EngineFailed,
    UnsupportedLanguage,
    SpeechDetectedEmit,
    TranscriptUpdateEmit,
}

impl WorkerLogStats {
    fn record_failure(&mut self, category: WorkerFailureCategory) {
        self.failed += 1;
        match category {
            WorkerFailureCategory::ModelNotLoaded => self.model_not_loaded_failures += 1,
            WorkerFailureCategory::EngineFailed => self.engine_failures += 1,
            WorkerFailureCategory::UnsupportedLanguage => self.unsupported_language_failures += 1,
            WorkerFailureCategory::SpeechDetectedEmit => self.speech_detected_emit_failures += 1,
            WorkerFailureCategory::TranscriptUpdateEmit => {
                self.transcript_update_emit_failures += 1
            }
        }
    }

    fn snapshot_and_reset(&mut self) -> Self {
        std::mem::take(self)
    }
}

fn emit_worker_log_snapshot(stats: WorkerLogStats, final_summary: bool) {
    let confidence_average = if stats.confidence_count == 0 {
        0.0
    } else {
        stats.confidence_total / stats.confidence_count as f64
    };

    if final_summary {
        info!(
            "transcription worker final summary queued={} completed={} emitted={} empty={} too_short={} failed={} model_not_loaded_failures={} engine_failures={} unsupported_language_failures={} speech_detected_emit_failures={} transcript_update_emit_failures={} max_queue_depth={} processing_ms={} confidence_average={:.2} confidence_count={}",
            stats.queued,
            stats.completed,
            stats.emitted,
            stats.empty,
            stats.too_short,
            stats.failed,
            stats.model_not_loaded_failures,
            stats.engine_failures,
            stats.unsupported_language_failures,
            stats.speech_detected_emit_failures,
            stats.transcript_update_emit_failures,
            stats.max_queue_depth,
            stats.total_processing_duration.as_millis(),
            confidence_average,
            stats.confidence_count
        );
        if stats.failed > 0 {
            warn!(
                "transcription worker final failures={} model_not_loaded_failures={} engine_failures={} unsupported_language_failures={} speech_detected_emit_failures={} transcript_update_emit_failures={} queued={} completed={}",
                stats.failed,
                stats.model_not_loaded_failures,
                stats.engine_failures,
                stats.unsupported_language_failures,
                stats.speech_detected_emit_failures,
                stats.transcript_update_emit_failures,
                stats.queued,
                stats.completed
            );
        }
    } else if stats.failed > 0 {
        warn!(
            "transcription worker summary queued={} completed={} emitted={} empty={} too_short={} failed={} model_not_loaded_failures={} engine_failures={} unsupported_language_failures={} speech_detected_emit_failures={} transcript_update_emit_failures={} max_queue_depth={} processing_ms={} confidence_average={:.2} confidence_count={}",
            stats.queued,
            stats.completed,
            stats.emitted,
            stats.empty,
            stats.too_short,
            stats.failed,
            stats.model_not_loaded_failures,
            stats.engine_failures,
            stats.unsupported_language_failures,
            stats.speech_detected_emit_failures,
            stats.transcript_update_emit_failures,
            stats.max_queue_depth,
            stats.total_processing_duration.as_millis(),
            confidence_average,
            stats.confidence_count
        );
    } else {
        debug!(
            "transcription worker summary queued={} completed={} emitted={} empty={} too_short={} failed={} model_not_loaded_failures={} engine_failures={} unsupported_language_failures={} speech_detected_emit_failures={} transcript_update_emit_failures={} max_queue_depth={} processing_ms={} confidence_average={:.2} confidence_count={}",
            stats.queued,
            stats.completed,
            stats.emitted,
            stats.empty,
            stats.too_short,
            stats.failed,
            stats.model_not_loaded_failures,
            stats.engine_failures,
            stats.unsupported_language_failures,
            stats.speech_detected_emit_failures,
            stats.transcript_update_emit_failures,
            stats.max_queue_depth,
            stats.total_processing_duration.as_millis(),
            confidence_average,
            stats.confidence_count
        );
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct TranscriptUpdate {
    pub text: String,
    pub timestamp: String, // Wall-clock time for reference (e.g., "14:30:05")
    pub source: String,
    pub sequence_id: u64,
    pub chunk_start_time: f64, // Legacy field, kept for compatibility
    pub is_partial: bool,
    pub confidence: f32,
    // NEW: Recording-relative timestamps for playback sync
    pub audio_start_time: f64, // Seconds from recording start (e.g., 125.3)
    pub audio_end_time: f64,   // Seconds from recording start (e.g., 128.6)
    pub duration: f64,          // Segment duration in seconds (e.g., 3.3)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caption_continues: Option<bool>,
}

// NOTE: get_transcript_history and get_recording_meeting_name functions
// have been moved to recording_commands.rs where they have access to RECORDING_MANAGER

pub(crate) enum TranscriptionChunk {
    Legacy(AudioChunk),
    Live(live_caption::Consumer),
}

fn caption_text(words: &[Word]) -> String {
    let mut text = String::new();
    for word in words {
        if !text.is_empty() { text.push(if word.together { ' ' } else { '\n' }); }
        text.push_str(&word.text);
    }
    text
}

fn emit_caption<R: Runtime>(app: &AppHandle<R>, words: &[Word], end: usize) {
    let mut remaining = words;
    while let Some(first) = remaining.first() {
        let len = 1 + remaining[1..].iter().take_while(|word| word.together).count();
        let start = first.at as f64 / RATE as f64;
        let end = remaining.get(len).map_or(end, |word| word.at).max(first.at) as f64 / RATE as f64;
        if !SPEECH_DETECTED_EMITTED.swap(true, Ordering::SeqCst) {
            let _ = app.emit("speech-detected", serde_json::json!({ "message": "Speech activity detected" }));
        }
        let _ = app.emit("transcript-update", TranscriptUpdate {
            text: caption_text(&remaining[..len]),
            timestamp: format_current_timestamp(),
            source: "Audio".into(),
            sequence_id: SEQUENCE_COUNTER.fetch_add(1, Ordering::SeqCst),
            chunk_start_time: start,
            is_partial: false,
            confidence: 0.85,
            audio_start_time: start,
            audio_end_time: end,
            duration: end - start,
            caption_continues: Some(first.together),
        });
        remaining = &remaining[len..];
    }
}

async fn live_captions<R: Runtime>(app: &AppHandle<R>, engine: TranscriptionEngine, mailbox: Arc<Mailbox>, state: &RecordingState) {
    let TranscriptionEngine::Parakeet(engine) = engine else { return; };
    let mut tail = Tail::default();
    let mut epoch = 0;
    let mut last_end = 0;
    let mut preview = Draft::default();
    let mut reported = false;
    let mut rejected = 0;
    let mut stats = WorkerLogStats::default();
    let mut summary = Instant::now();
    let mut resources = sysinfo::System::new();
    let (mut shifted_attempts, mut shifted_extensions, mut shifted_elapsed) = (0, 0, Duration::ZERO);
    while let Some((mut window, generation)) = mailbox.next().await {
        if mailbox.rejected() > 0 && rejected == 0 {
            rejected = mailbox.rejected();
            let _ = app.emit("transcription-error", serde_json::json!({
                "error": "Live caption queue full",
                "userMessage": "Some live captions were skipped. Recording continues.",
                "phase": "recoverable", "actionable": false
            }));
        }
        let window_epoch = window.epoch;
        let same_epoch = || state.caption_epoch.load(Ordering::Relaxed) == window_epoch;
        let draft_is_current = || state.is_active() && same_epoch() && mailbox.draft_is_current(generation);
        if window.draft && !draft_is_current() {
            continue;
        }
        if window.epoch != epoch {
            emit_caption(app, &tail.words, last_end);
            tail = Tail::default();
            preview = Draft::default();
            epoch = window.epoch;
        }
        let original_origin = window.origin;
        let trimmed = window.trim_draft();
        let started = Instant::now();
        let end = window.origin + window.samples.len();
        let shifted = if trimmed && preview.can_retry_shifted(window.core, end) {
            window.shifted_draft_pcm()
        } else {
            None
        };
        let commit_recovery = preview.commit_recovery_len(&window).map(|len| window.samples[..len].to_vec());
        let fallback = if !trimmed && window.core > window.origin {
            Some(window.samples[window.core - window.origin..].to_vec())
        } else {
            None
        };
        stats.queued += 1;
        let decoded = engine.transcribe_live_window(window.samples).await;
        let decode_succeeded = decoded.is_ok();
        let mut timed = false;
        let words = match decoded {
            Ok(result) if !window.draft || (same_epoch() && (!trimmed || draft_is_current())) => {
                state.caption_decoded.fetch_max(end, Ordering::Relaxed);
                match live_caption::timed_words(&result, window.origin, end - window.origin) {
                    Some(words) => {
                        timed = true;
                        Some(if trimmed { words } else { tail.revised(words, window.core, window.origin) })
                    }
                    None if trimmed => None,
                    None => {
                        // Without times, decode only new audio; text matching can erase repetitions.
                        let text = match fallback {
                            Some(core) => engine.transcribe_live_window(core).await.ok().map(|r| r.text),
                            None => Some(result.text),
                        };
                        text.map(|text| {
                            let mut words = tail.words.clone();
                            if !text.trim().is_empty() {
                                words.push(Word { text, at: window.core, together: false });
                            }
                            words
                        })
                    }
                }
            }
            Err(_) if !window.draft || draft_is_current() => {
                stats.record_failure(WorkerFailureCategory::EngineFailed);
                if let Some(notice) = take_mlx_caption_failure_notice(true, &mut reported, state.refines_captions.load(Ordering::Relaxed)) {
                    let _ = app.emit("transcription-error", notice);
                }
                None
            }
            _ => None,
        };
        stats.completed += 1;
        stats.total_processing_duration += started.elapsed();
        if window.draft {
            if trimmed {
                if decode_succeeded && same_epoch() {
                    preview.note_crop(window.core, original_origin, end);
                }
                if !draft_is_current() { continue; }
                if let Some((origin, pcm)) = shifted.filter(|_| {
                    words.as_ref().is_some_and(|words| preview.needs_shifted_retry(words, end))
                }) {
                    if !draft_is_current() { continue; }
                    shifted_attempts += 1;
                    let retry_started = Instant::now();
                    let reply = engine.transcribe_shifted_live_window(pcm).await;
                    let elapsed = retry_started.elapsed();
                    shifted_elapsed += elapsed;
                    stats.total_processing_duration += elapsed;
                    if !draft_is_current() { continue; }
                    if let Ok(result) = reply {
                        if let Some(words) = live_caption::timed_words(&result, origin, end - origin) {
                            shifted_extensions += u64::from(preview.extend_from_shifted(words, origin, end));
                        }
                    }
                } else {
                    preview.update_rolling(&tail, words, window.core, window.origin, end);
                }
            } else {
                if !same_epoch() { continue; }
                // A racing commit may still use its complete draft on failure.
                // The generation/active checks below keep it off the screen.
                preview.update_complete(words, window.core, end, timed);
            }
        } else {
            // Main can fall back to the last growing draft when this full decode
            // yields no new speech. Recreate that prefix only at commit time, from
            // the full commit PCM, rather than persisting any rolling text.
            let mut words = words;
            if words.as_ref().is_some_and(|words| words.len() <= tail.words.len()) {
                if let Some(pcm) = commit_recovery {
                    let len = pcm.len();
                    let recovery_started = Instant::now();
                    let result = engine.transcribe_live_window(pcm).await;
                    stats.total_processing_duration += recovery_started.elapsed();
                    if let Ok(result) = result {
                        if let Some(recovered) = live_caption::timed_words(&result, window.origin, len) {
                            words = Some(tail.revised(recovered, window.core, window.origin));
                        }
                    }
                }
            }
            if let Some(words) = preview.commit_revision(words, window.core, &tail) {
                let stable = tail.commit(words, end);
                emit_caption(app, &stable, stable.last().map_or(end, |word| word.at + RATE / 4)
                    .min(tail.words.first().map_or(end, |word| word.at)));
                stats.emitted += u64::from(!stable.is_empty());
            }
            last_end = end;
        }
        let draft_words = preview.displayed(&tail);
        if state.is_active() && state.caption_epoch.load(Ordering::Relaxed) == epoch
            && (!window.draft || mailbox.draft_is_current(generation)) {
            let text = caption_text(draft_words);
            let _ = app.emit("transcript-draft", &text);
            let _ = app.emit("live-caption-tail", serde_json::json!({
                "text": text,
                "continues": draft_words.first().is_some_and(|word| word.together),
                "start": draft_words.first().map_or(0.0, |word| word.at as f64 / RATE as f64),
                "nextSequence": SEQUENCE_COUNTER.load(Ordering::Relaxed),
                "epoch": epoch
            }));
        }
        if summary.elapsed() >= Duration::from_secs(60) {
            resources.refresh_cpu_usage();
            resources.refresh_memory();
            info!("Live caption resource snapshot cpu_percent={:.1} available_memory_mib={} total_memory_mib={}",
                resources.global_cpu_usage(), resources.available_memory() / 1_048_576,
                resources.total_memory() / 1_048_576);
            emit_worker_log_snapshot(stats.snapshot_and_reset(), false);
            summary = Instant::now();
        }
    }
    emit_caption(app, &tail.words, last_end);
    let _ = app.emit("transcript-draft", "");
    let _ = app.emit("live-caption-tail", serde_json::json!({"text": "", "continues": false, "epoch": epoch, "start": 0,
        "nextSequence": SEQUENCE_COUNTER.load(Ordering::Relaxed)}));
    info!("Live captions drained; committed_windows_rejected={}", mailbox.rejected());
    info!("Live caption shifted recovery attempts={} extensions={} decoder_ms={}",
        shifted_attempts, shifted_extensions, shifted_elapsed.as_millis());
    emit_worker_log_snapshot(stats, true);
}

/// Optimized parallel transcription task ensuring ZERO chunk loss
pub(crate) fn start_transcription_task<R: Runtime>(
    app: AppHandle<R>,
    mut transcription_receiver: tokio::sync::mpsc::UnboundedReceiver<TranscriptionChunk>,
    state: Arc<RecordingState>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        info!("Starting transcription worker task");

        let transcription_engine = match super::engine::get_or_init_transcription_engine(&app).await {
            Ok(engine) => engine,
            Err(e) => {
                error!("Failed to initialize transcription engine");
                let _ = app.emit("transcription-error", serde_json::json!({
                    "error": e,
                    "userMessage": "Recording failed: Unable to initialize speech recognition. Please check your model settings.",
                    "actionable": true,
                    "phase": "active"
                }));
                return;
            }
        };

        let first = match transcription_receiver.recv().await {
            Some(TranscriptionChunk::Live(consumer)) => {
                live_captions(&app, transcription_engine, consumer.0.clone(), &state).await;
                return;
            }
            Some(TranscriptionChunk::Legacy(audio)) => audio,
            None => return,
        };

        const NUM_WORKERS: usize = 1;
        let (work_sender, work_receiver) = tokio::sync::mpsc::unbounded_channel::<AudioChunk>();
        let work_receiver = Arc::new(tokio::sync::Mutex::new(work_receiver));
        let chunks_queued = Arc::new(AtomicU64::new(0));
        let chunks_completed = Arc::new(AtomicU64::new(0));
        let mut worker_handles = Vec::new();

        for worker_id in 0..NUM_WORKERS {
            let engine_clone = match &transcription_engine {
                TranscriptionEngine::Whisper(e) => TranscriptionEngine::Whisper(e.clone()),
                TranscriptionEngine::Parakeet(e) => TranscriptionEngine::Parakeet(e.clone()),
                TranscriptionEngine::Provider(p) => TranscriptionEngine::Provider(p.clone()),
            };
            let app_clone = app.clone();
            let work_receiver_clone = work_receiver.clone();
            let chunks_completed_clone = chunks_completed.clone();
            let chunks_queued_clone = chunks_queued.clone();

            worker_handles.push(tokio::spawn(async move {
                let mut stats = WorkerLogStats::default();
                let mut last_summary = Instant::now();

                while let Some(chunk) = {
                    let mut receiver = work_receiver_clone.lock().await;
                    receiver.recv().await
                } {
                    stats.queued += 1;
                    let queued = chunks_queued_clone.load(Ordering::SeqCst);
                    let completed_before = chunks_completed_clone.load(Ordering::SeqCst);
                    stats.max_queue_depth = stats
                        .max_queue_depth
                        .max(queued.saturating_sub(completed_before));

                    let chunk_timestamp = chunk.timestamp;
                    let chunk_duration = chunk.data.len() as f64 / chunk.sample_rate as f64;
                    let processing_started = Instant::now();

                    if !engine_clone.is_model_loaded().await {
                        stats.record_failure(WorkerFailureCategory::ModelNotLoaded);
                    } else {
                        match transcribe_chunk_with_provider(&engine_clone, chunk, &app_clone, false).await {
                            Ok((transcript, confidence_opt, is_partial)) => {
                                if let Some(confidence) = confidence_opt {
                                    stats.confidence_total += confidence as f64;
                                    stats.confidence_count += 1;
                                }

                                if should_emit_transcript(&transcript) {
                                    if SPEECH_DETECTED_EMITTED
                                        .compare_exchange(
                                            false,
                                            true,
                                            Ordering::SeqCst,
                                            Ordering::SeqCst,
                                        )
                                        .is_ok()
                                        && app_clone
                                            .emit(
                                                "speech-detected",
                                                serde_json::json!({
                                                    "message": "Speech activity detected"
                                                }),
                                            )
                                            .is_err()
                                    {
                                        stats.record_failure(WorkerFailureCategory::SpeechDetectedEmit);
                                    }

                                    let sequence_id =
                                        SEQUENCE_COUNTER.fetch_add(1, Ordering::SeqCst);
                                    let update = TranscriptUpdate {
                                        text: transcript,
                                        timestamp: format_current_timestamp(),
                                        source: "Audio".to_string(),
                                        sequence_id,
                                        chunk_start_time: chunk_timestamp,
                                        is_partial,
                                        confidence: confidence_opt.unwrap_or(0.85),
                                        audio_start_time: chunk_timestamp,
                                        audio_end_time: chunk_timestamp + chunk_duration,
                                        duration: chunk_duration,
                                        caption_continues: None,
                                    };

                                    if app_clone.emit("transcript-update", &update).is_ok() {
                                        stats.emitted += 1;
                                        #[cfg(debug_assertions)]
                                        if should_log_transcript_snippet(stats.emitted) {
                                            debug!(
                                                "accepted transcript result #{}: {}",
                                                stats.emitted,
                                                crate::utils::log_snippet(&update.text, 200)
                                            );
                                        }
                                    } else {
                                        stats.record_failure(WorkerFailureCategory::TranscriptUpdateEmit);
                                    }
                                } else {
                                    stats.empty += 1;
                                }
                            }
                            Err(TranscriptionError::AudioTooShort { .. }) => {
                                stats.too_short += 1;
                            }
                            Err(TranscriptionError::ModelNotLoaded) => {
                                stats.record_failure(WorkerFailureCategory::ModelNotLoaded);
                            }
                            Err(error @ TranscriptionError::EngineFailed(_)) => {
                                stats.record_failure(WorkerFailureCategory::EngineFailed);
                                warn!("Transcription engine failed: {}", error);
                                let _ = app_clone.emit("transcription-warning", error.to_string());
                            }
                            Err(error @ TranscriptionError::UnsupportedLanguage(_)) => {
                                stats.record_failure(WorkerFailureCategory::UnsupportedLanguage);
                                let _ =
                                    app_clone.emit("transcription-warning", error.to_string());
                            }
                        }
                    }

                    stats.total_processing_duration += processing_started.elapsed();
                    stats.completed += 1;
                    let completed = chunks_completed_clone.fetch_add(1, Ordering::SeqCst) + 1;
                    let progress_percentage = if queued > 0 {
                        (completed as f64 / queued as f64 * 100.0) as u32
                    } else {
                        100
                    };
                    let _ = app_clone.emit("transcription-progress", serde_json::json!({
                        "worker_id": worker_id,
                        "chunks_completed": completed,
                        "chunks_queued": queued,
                        "progress_percentage": progress_percentage,
                        "message": format!("Worker {} processing... ({}/{})", worker_id, completed, queued)
                    }));

                    if last_summary.elapsed() >= Duration::from_secs(60) {
                        emit_worker_log_snapshot(stats.snapshot_and_reset(), false);
                        last_summary = Instant::now();
                    }
                }

                emit_worker_log_snapshot(stats.snapshot_and_reset(), true);
            }));
        }

        let mut receiver = transcription_receiver;
        chunks_queued.fetch_add(1, Ordering::SeqCst);
        let _ = work_sender.send(first);
        while let Some(TranscriptionChunk::Legacy(chunk)) = receiver.recv().await {
            chunks_queued.fetch_add(1, Ordering::SeqCst);
            if work_sender.send(chunk).is_err() {
                error!("Failed to send transcription chunk to worker");
                break;
            }
        }
        drop(work_sender);

        let total_chunks_queued = chunks_queued.load(Ordering::SeqCst);
        let _ = app.emit("transcription-queue-complete", serde_json::json!({
            "total_chunks": total_chunks_queued,
            "message": format!("{} chunks queued for processing - waiting for completion", total_chunks_queued)
        }));

        for handle in worker_handles {
            if handle.await.is_err() {
                error!("Transcription worker panicked");
            }
        }

        const MAX_VERIFICATION_ATTEMPTS: u32 = 10;
        for _ in 0..MAX_VERIFICATION_ATTEMPTS {
            if chunks_queued.load(Ordering::SeqCst) == chunks_completed.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        let final_queued = chunks_queued.load(Ordering::SeqCst);
        let final_completed = chunks_completed.load(Ordering::SeqCst);
        if final_queued != final_completed {
            error!(
                "Transcription chunk loss detected queued={} completed={}",
                final_queued, final_completed
            );
            let _ = app.emit(
                "transcript-chunk-loss-detected",
                serde_json::json!({
                    "chunks_queued": final_queued,
                    "chunks_completed": final_completed,
                    "chunks_lost": final_queued - final_completed,
                    "message": "Some transcript chunks may have been lost during shutdown"
                }),
            );
        }

        info!(
            "Transcription worker task completed queued={} completed={}",
            final_queued, final_completed
        );
    })
}

/// Transcribe audio chunk using the appropriate provider (Whisper, Parakeet, or trait-based)
/// Returns: (text, confidence Option, is_partial)
async fn transcribe_chunk_with_provider<R: Runtime>(
    engine: &TranscriptionEngine,
    chunk: AudioChunk,
    app: &AppHandle<R>,
    uses_mlx: bool,
) -> std::result::Result<(String, Option<f32>, bool), TranscriptionError> {
    let speech_samples = if chunk.sample_rate != 16000 {
        crate::audio::audio_processing::resample_audio(&chunk.data, chunk.sample_rate, 16000)
    } else {
        chunk.data
    };

    if speech_samples.is_empty() {
        return Err(TranscriptionError::AudioTooShort {
            samples: 0,
            minimum: 1600,
        });
    }

    match engine {
        TranscriptionEngine::Whisper(whisper_engine) => {
            let language = crate::get_language_preference_internal();
            match whisper_engine
                .transcribe_audio_with_confidence(speech_samples, language)
                .await
            {
                Ok((text, confidence, is_partial)) => {
                    Ok((text.trim().to_string(), Some(confidence), is_partial))
                }
                Err(error) => {
                    let transcription_error = TranscriptionError::EngineFailed(error.to_string());
                    let _ = app.emit(
                        "transcription-error",
                        &serde_json::json!({
                            "error": transcription_error.to_string(),
                            "userMessage": format!("Transcription failed: {}", transcription_error),
                            "actionable": false,
                            "phase": "active"
                        }),
                    );
                    Err(transcription_error)
                }
            }
        }
        TranscriptionEngine::Parakeet(parakeet_engine) => {
            match parakeet_engine.transcribe_audio(speech_samples).await {
                Ok(text) => Ok((text.trim().to_string(), None, false)),
                Err(error) => {
                    let transcription_error = TranscriptionError::EngineFailed(error.to_string());
                    if !uses_mlx {
                        let _ = app.emit(
                            "transcription-error",
                            &serde_json::json!({
                                "error": transcription_error.to_string(),
                                "userMessage": format!("Transcription failed: {}", transcription_error),
                                "actionable": false,
                                "phase": "active"
                            }),
                        );
                    }
                    Err(transcription_error)
                }
            }
        }
        TranscriptionEngine::Provider(provider) => {
            let language = crate::get_language_preference_internal();
            match provider.transcribe(speech_samples, language).await {
                Ok(result) => Ok((
                    result.text.trim().to_string(),
                    result.confidence,
                    result.is_partial,
                )),
                Err(error) => {
                    let _ = app.emit(
                        "transcription-error",
                        &serde_json::json!({
                            "error": error.to_string(),
                            "userMessage": format!("Transcription failed: {}", error),
                            "actionable": false,
                            "phase": "active"
                        }),
                    );
                    Err(error)
                }
            }
        }
    }
}

/// Format current timestamp (wall-clock time)
fn format_current_timestamp() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();

    let hours = (now.as_secs() / 3600) % 24;
    let minutes = (now.as_secs() / 60) % 60;
    let seconds = now.as_secs() % 60;

    format!("{:02}:{:02}:{:02}", hours, minutes, seconds)
}

/// Format recording-relative time as [MM:SS]
#[allow(dead_code)]
fn format_recording_time(seconds: f64) -> String {
    let total_seconds = seconds.floor() as u64;
    let minutes = total_seconds / 60;
    let secs = total_seconds % 60;

    format!("[{:02}:{:02}]", minutes, secs)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn mlx_failure_notifies_once_without_stopping_the_recording() {
            let mut reported = false;
            assert!(take_mlx_caption_failure_notice(false, &mut reported, true).is_none());
            let notice = take_mlx_caption_failure_notice(true, &mut reported, true).unwrap();
            assert_eq!(notice["phase"], "recoverable");
            assert_eq!(notice["actionable"], false);
            assert!(take_mlx_caption_failure_notice(true, &mut reported, true).is_none());
        }

        #[test]
        fn keeps_short_acknowledgements() {
            assert!(should_emit_transcript("Yes"));
            assert!(should_emit_transcript("ok"));
        }

        #[test]
        fn drops_empty_and_whitespace_only() {
            assert!(!should_emit_transcript(""));
            assert!(!should_emit_transcript("   "));
        }

        #[test]
        fn logging_worker_sampling_and_diagnostics_are_bounded() {
            for accepted_count in [1, 2, 3, 4, 5, 25, 50] {
                assert!(should_log_transcript_snippet(accepted_count));
            }
            for accepted_count in [6, 24, 26, 49] {
                assert!(!should_log_transcript_snippet(accepted_count));
            }

            let mut stats = WorkerLogStats::default();
            for category in [
                WorkerFailureCategory::ModelNotLoaded,
                WorkerFailureCategory::EngineFailed,
                WorkerFailureCategory::UnsupportedLanguage,
                WorkerFailureCategory::SpeechDetectedEmit,
                WorkerFailureCategory::TranscriptUpdateEmit,
            ] {
                stats.record_failure(category);
            }
            let snapshot = stats.snapshot_and_reset();
            assert_eq!(snapshot.failed, 5);
            assert_eq!(snapshot.model_not_loaded_failures, 1);
            assert_eq!(snapshot.engine_failures, 1);
            assert_eq!(snapshot.unsupported_language_failures, 1);
            assert_eq!(snapshot.speech_detected_emit_failures, 1);
            assert_eq!(snapshot.transcript_update_emit_failures, 1);
            assert_eq!(stats.failed, 0);
            assert_eq!(stats.model_not_loaded_failures, 0);
            assert_eq!(stats.engine_failures, 0);
            assert_eq!(stats.unsupported_language_failures, 0);
            assert_eq!(stats.speech_detected_emit_failures, 0);
            assert_eq!(stats.transcript_update_emit_failures, 0);
        }
    }
