use std::sync::{Arc, Mutex};
use tokio::sync::Mutex as AsyncMutex;
use anyhow::Result;
use log::{info, warn, error};
use tauri::{AppHandle, Runtime, Emitter};
use tokio::sync::mpsc;
use serde::{Serialize, Deserialize};
use std::path::PathBuf;

use super::pipeline::RecordingWindow;
use super::audio_processing::create_meeting_folder;
use super::incremental_saver::IncrementalAudioSaver;

/// Structured transcript segment for JSON export
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TranscriptSegment {
    pub id: String,
    pub text: String,
    pub audio_start_time: f64, // Seconds from recording start
    pub audio_end_time: f64,   // Seconds from recording start
    pub duration: f64,          // Segment duration in seconds
    pub display_time: String,   // Formatted time for display like "[02:15]"
    pub confidence: f32,
    pub sequence_id: u64,
}

pub(super) fn upsert_transcript_segment(buffer: &Mutex<Vec<TranscriptSegment>>, segment: TranscriptSegment) {
    let mut segments = buffer.lock().unwrap();
    if let Some(existing) = segments.iter_mut().find(|row| row.sequence_id == segment.sequence_id) {
        *existing = segment;
    } else {
        segments.push(segment);
    }
}

pub(super) fn live_save_payload(mut segments: Vec<TranscriptSegment>) -> Vec<serde_json::Value> {
    segments.sort_unstable_by_key(|row| row.sequence_id);
    segments.into_iter().map(|row| serde_json::json!({
        "id": row.id, "text": row.text, "timestamp": row.display_time,
        "audio_start_time": row.audio_start_time, "audio_end_time": row.audio_end_time,
        "duration": row.duration, "sequence_id": row.sequence_id,
    })).collect()
}

/// Meeting metadata structure
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MeetingMetadata {
    pub version: String,
    pub meeting_id: Option<String>,
    pub meeting_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title_source: Option<String>,
    pub created_at: String,
    pub completed_at: Option<String>,
    pub duration_seconds: Option<f64>,
    pub devices: DeviceInfo,
    pub audio_file: String,
    pub transcript_file: String,
    pub sample_rate: u32,
    pub status: String,  // "recording", "completed", "error"
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceInfo {
    pub microphone: Option<String>,
    pub system_audio: Option<String>,
}

/// New recording saver using incremental saving strategy
pub struct RecordingSaver {
    incremental_saver: Option<Arc<AsyncMutex<IncrementalAudioSaver>>>,
    meeting_folder: Option<PathBuf>,
    meeting_name: Option<String>,
    pub(super) title_from_google: bool,
    metadata: Option<MeetingMetadata>,
    transcript_segments: Arc<Mutex<Vec<TranscriptSegment>>>,
    accumulation: Option<tokio::task::JoinHandle<()>>,
}

impl RecordingSaver {
    pub fn new() -> Self {
        Self {
            incremental_saver: None,
            meeting_folder: None,
            meeting_name: None,
            title_from_google: false,
            metadata: None,
            transcript_segments: Arc::new(Mutex::new(Vec::new())),
            accumulation: None,
        }
    }

    /// Set the meeting name for this recording session
    pub(super) fn set_meeting_title(&mut self, name: String, from_google: bool) {
        self.meeting_name = Some(name);
        self.title_from_google = from_google;
        // A late Calendar match updates recovery metadata without moving the recording folder.
        if let (Some(folder), Some(metadata)) = (&self.meeting_folder, &mut self.metadata) {
            metadata.meeting_name.clone_from(&self.meeting_name);
            metadata.title_source = from_google.then(|| "google_calendar".into());
            let metadata = metadata.clone();
            if self.write_metadata(folder, &metadata).is_err() {
                warn!("Failed to update recording title in recovery metadata");
            }
        }
    }

    /// Set device information in metadata
    pub fn set_device_info(&mut self, mic_name: Option<String>, sys_name: Option<String>) {
        if let Some(ref mut metadata) = self.metadata {
            metadata.devices.microphone = mic_name;
            metadata.devices.system_audio = sys_name;

            // Write updated metadata to disk if folder exists
            if let Some(folder) = &self.meeting_folder {
                let metadata_clone = metadata.clone();
                if let Err(_) = self.write_metadata(folder, &metadata_clone) {
                    warn!("Failed to update metadata with device info");
                }
            }
        }
    }

    /// Add or update a structured transcript segment (upserts based on sequence_id)
    /// Also saves incrementally to disk
    pub fn add_transcript_segment(&self, segment: TranscriptSegment) {
        upsert_transcript_segment(&self.transcript_segments, segment);

        // NEW: Save incrementally to disk
        if let Some(folder) = &self.meeting_folder {
            if let Err(_) = self.write_transcripts_json(folder) {
                warn!("Failed to write incremental transcript update");
            }
        }
    }

    pub(super) fn transcript_buffer(&self) -> Arc<Mutex<Vec<TranscriptSegment>>> {
        self.transcript_segments.clone()
    }

    /// Legacy method for backward compatibility - converts text to basic segment
    pub fn add_transcript_chunk(&self, text: String) {
        let segment = TranscriptSegment {
            id: format!("seg_{}", chrono::Utc::now().timestamp_millis()),
            text,
            audio_start_time: 0.0,
            audio_end_time: 0.0,
            duration: 0.0,
            display_time: "[00:00]".to_string(),
            confidence: 1.0,
            sequence_id: 0,
        };
        self.add_transcript_segment(segment);
    }

    /// Start accumulation with optional incremental saving
    ///
    /// # Arguments
    /// * `auto_save` - If true, creates checkpoints and enables saving. If false, audio chunks are discarded.
    pub(super) fn start_accumulation(
        &mut self,
        auto_save: bool,
        mut receiver: mpsc::UnboundedReceiver<RecordingWindow>,
    ) {
        if auto_save {
            info!("Initializing incremental audio saver for recording (auto-save ENABLED)");
        } else {
            info!("Starting recording without audio saving (auto-save DISABLED - transcripts only)");
        }

        // Initialize meeting folder and incremental saver ONLY if auto_save is enabled
        if auto_save {
            if let Some(name) = self.meeting_name.clone() {
                match self.initialize_meeting_folder(&name, true) {
                    Ok(()) => info!("Successfully initialized meeting folder with checkpoints"),
                    Err(_) => {
                        error!("Failed to initialize recording storage");
                        // Continue anyway - will use fallback flat structure
                    }
                }
            }
        } else {
            // When auto_save is false, still create meeting folder for transcripts/metadata
            // but skip .checkpoints directory
            if let Some(name) = self.meeting_name.clone() {
                match self.initialize_meeting_folder(&name, false) {
                    Ok(()) => info!("Successfully initialized meeting folder (transcripts only)"),
                    Err(_) => {
                        error!("Failed to initialize recording storage");
                    }
                }
            }
        }

        self.accumulation = self.incremental_saver.clone().map(|saver| tokio::task::spawn_blocking(move || {
            while let Some(window) = receiver.blocking_recv() {
                if saver.blocking_lock().add_window(window).is_err() {
                    // The saver retains the failed window and can retry it with
                    // later audio. A transient checkpoint error must not end capture.
                    error!("Failed to save recording checkpoint; continuing to collect audio");
                }
            }
        }));
    }

    /// Initialize meeting folder structure and metadata
    ///
    /// # Arguments
    /// * `meeting_name` - Name of the meeting
    /// * `create_checkpoints` - Whether to create .checkpoints/ directory and IncrementalAudioSaver
    fn initialize_meeting_folder(&mut self, meeting_name: &str, create_checkpoints: bool) -> Result<()> {
        // Load preferences to get base recordings folder
        let base_folder = super::recording_preferences::get_default_recordings_folder();

        // Create meeting folder structure (with or without .checkpoints/ subdirectory)
        let meeting_folder = create_meeting_folder(&base_folder, meeting_name, create_checkpoints)?;

        // Only initialize incremental saver if checkpoints are needed (auto_save is true)
        if create_checkpoints {
            let incremental_saver = IncrementalAudioSaver::new(meeting_folder.clone(), 48000)?;
            self.incremental_saver = Some(Arc::new(AsyncMutex::new(incremental_saver)));
            info!("Incremental audio saver initialized");
        } else {
            info!("⚠️  Skipped incremental audio saver (auto-save disabled)");
        }

        // Create initial metadata
        let metadata = MeetingMetadata {
            version: "1.0".to_string(),
            meeting_id: None,  // Will be set by backend
            meeting_name: Some(meeting_name.to_string()),
            title_source: self.title_from_google.then(|| "google_calendar".into()),
            created_at: chrono::Utc::now().to_rfc3339(),
            completed_at: None,
            duration_seconds: None,
            devices: DeviceInfo {
                microphone: None,  // Could be enhanced to store actual device names
                system_audio: None,
            },
            audio_file: if create_checkpoints { "audio.mp4".to_string() } else { "".to_string() },
            transcript_file: "transcripts.json".to_string(),
            sample_rate: 48000,
            status: "recording".to_string(),
        };

        // Write initial metadata.json
        self.write_metadata(&meeting_folder, &metadata)?;

        self.meeting_folder = Some(meeting_folder);
        self.metadata = Some(metadata);

        Ok(())
    }

    /// Write metadata.json to disk (atomic write with temp file)
    fn write_metadata(&self, folder: &PathBuf, metadata: &MeetingMetadata) -> Result<()> {
        let metadata_path = folder.join("metadata.json");
        let temp_path = folder.join(".metadata.json.tmp");

        let json_string = serde_json::to_string_pretty(metadata)?;
        std::fs::write(&temp_path, json_string)?;
        std::fs::rename(&temp_path, &metadata_path)?;  // Atomic

        Ok(())
    }

    /// Write transcripts.json to disk (atomic write with temp file and validation)
    fn write_transcripts_json(&self, folder: &PathBuf) -> Result<()> {
        // Clone segments to avoid holding lock during I/O
        let segments_clone = if let Ok(segments) = self.transcript_segments.lock() {
            segments.clone()
        } else {
            error!("Failed to lock transcript segments for writing");
            return Err(anyhow::anyhow!("Failed to lock transcript segments"));
        };

        info!("Writing {} transcript segments to JSON", segments_clone.len());

        let transcript_path = folder.join("transcripts.json");
        let temp_path = folder.join(".transcripts.json.tmp");

        // Create JSON structure
        let json = serde_json::json!({
            "version": "1.0",
            "segments": segments_clone,
            "last_updated": chrono::Utc::now().to_rfc3339(),
            "total_segments": segments_clone.len()
        });

        // Serialize to pretty JSON string
        let json_string = serde_json::to_string_pretty(&json)
            .map_err(|e| {
                error!("Failed to serialize transcripts to JSON: {}", e);
                anyhow::anyhow!("JSON serialization failed: {}", e)
            })?;

        // Write to temp file with error handling
        std::fs::write(&temp_path, &json_string)
            .map_err(|e| {
                error!("Failed to write transcript temp file");
                anyhow::anyhow!("Failed to write temp file: {}", e)
            })?;

        // Verify temp file was written correctly
        if !temp_path.exists() {
            error!("Temp transcript file does not exist after write");
            return Err(anyhow::anyhow!("Temp file verification failed"));
        }

        // Atomic rename
        std::fs::rename(&temp_path, &transcript_path)
            .map_err(|e| {
                error!("Failed to replace transcript file");
                anyhow::anyhow!("Failed to rename transcript file: {}", e)
            })?;

        info!("✅ Successfully wrote transcripts.json with {} segments", segments_clone.len());
        Ok(())
    }

    // in frontend/src-tauri/src/audio/recording_saver.rs
    pub fn get_stats(&self) -> (usize, u32) {
        if let Some(ref saver) = self.incremental_saver {
            if let Ok(guard) = saver.try_lock() {
                (guard.get_checkpoint_count() as usize, 48000)
            } else {
                (0, 48000)
            }
        } else {
            (0, 48000)
        }
    }

    fn flush_transcript_only(&self) -> Result<()> {
        if let Some(folder) = &self.meeting_folder {
            // The stop drain can append rows directly to the shared buffer.
            self.write_transcripts_json(folder)?;
        }
        Ok(())
    }

    /// Stop and save using incremental saving approach
    ///
    /// # Arguments
    /// * `app` - Tauri app handle for emitting events
    /// * `recording_duration` - Actual recording duration in seconds (from RecordingState)
    pub async fn stop_and_save<R: Runtime>(
        &mut self,
        app: &AppHandle<R>,
        recording_duration: Option<f64>
    ) -> Result<Option<String>, String> {
        info!("Stopping recording saver");

        // The pipeline has shut down, so drain every emitted frame before finalizing.
        if let Some(task) = self.accumulation.take() {
            task.await.map_err(|_| "Recording accumulation failed".to_string())?;
        }

        // Check if incremental saver exists (indicates auto_save was enabled)
        let should_save_audio = self.incremental_saver.is_some();

        if !should_save_audio {
            info!("⚠️  No audio saver initialized (auto-save was disabled) - skipping audio finalization");
            self.flush_transcript_only().map_err(|e| format!("Failed to save transcripts: {e}"))?;
            return Ok(None);
        }

        // Finalize incremental saver (merge checkpoints into final audio.mp4)
        let final_audio_path = if let Some(saver_arc) = &self.incremental_saver {
            let mut saver = saver_arc.lock().await;
            match saver.finalize().await {
                Ok(path) => {
                    info!("Successfully finalized audio");
                    path
                }
                Err(e) => {
                    error!("Failed to finalize incremental saver");
                    return Err(format!("Failed to finalize audio: {}", e));
                }
            }
        } else {
            error!("No incremental saver initialized - cannot save recording");
            return Err("No incremental saver initialized".to_string());
        };

        // Keep a live recovery snapshot until the save command persists the selected transcript.
        if let Some(folder) = &self.meeting_folder {
            if let Err(e) = self.write_transcripts_json(folder) {
                error!("Failed to write final transcripts");
                return Err(format!("Failed to save transcripts: {}", e));
            }

            // Verify transcripts were written correctly
            let transcript_path = folder.join("transcripts.json");
            if !transcript_path.exists() {
                error!("Transcript file was not created");
                return Err("Transcript file verification failed".to_string());
            }
            info!("Transcripts saved and verified");
        }

        // Update metadata to completed status with actual recording duration
        if let (Some(folder), Some(mut metadata)) = (&self.meeting_folder, self.metadata.clone()) {
            metadata.status = "completed".to_string();
            metadata.completed_at = Some(chrono::Utc::now().to_rfc3339());

            // Use actual recording duration from RecordingState (more accurate than transcript segments)
            // Falls back to last transcript segment if duration not provided
            metadata.duration_seconds = recording_duration.or_else(|| {
                if let Ok(segments) = self.transcript_segments.lock() {
                    segments.last().map(|seg| seg.audio_end_time)
                } else {
                    None
                }
            });

            if let Err(e) = self.write_metadata(folder, &metadata) {
                error!("Failed to update metadata to completed");
                return Err(format!("Failed to update metadata: {}", e));
            }

            info!("✅ Metadata updated with duration: {:?}s", metadata.duration_seconds);
        }

        // Emit save event with audio and transcript paths
        let save_event = serde_json::json!({
            "audio_file": final_audio_path.to_string_lossy(),
            "transcript_file": self.meeting_folder.as_ref()
                .map(|f| f.join("transcripts.json").to_string_lossy().to_string()),
            "meeting_name": self.meeting_name,
            "meeting_folder": self.meeting_folder.as_ref()
                .map(|f| f.to_string_lossy().to_string())
        });

        if let Err(e) = app.emit("recording-saved", &save_event) {
            warn!("Failed to emit recording-saved event: {}", e);
        }

        // Clean up transcript segments
        if let Ok(mut segments) = self.transcript_segments.lock() {
            segments.clear();
        }

        Ok(Some(final_audio_path.to_string_lossy().to_string()))
    }

    /// Get the meeting folder path (for passing to backend)
    pub fn get_meeting_folder(&self) -> Option<&PathBuf> {
        self.meeting_folder.as_ref()
    }

    /// Get accumulated transcript segments (for reload sync)
    pub fn get_transcript_segments(&self) -> Vec<TranscriptSegment> {
        if let Ok(segments) = self.transcript_segments.lock() {
            segments.clone()
        } else {
            Vec::new()
        }
    }

    /// Get meeting name (for reload sync)
    pub fn get_meeting_name(&self) -> Option<String> {
        self.meeting_name.clone()
    }
}

impl Default for RecordingSaver {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::repositories::transcript::{FolderTranscriptMode, TranscriptsRepository};

    #[tokio::test]
    async fn late_calendar_title_keeps_the_original_folder_and_is_protected_on_save() {
        let folder = tempfile::tempdir().unwrap();
        let mut saver = RecordingSaver {
            meeting_folder: Some(folder.path().to_owned()),
            metadata: Some(MeetingMetadata {
                version: "1.0".into(),
                meeting_id: None,
                meeting_name: Some("Meeting fallback".into()),
                title_source: None,
                created_at: chrono::Utc::now().to_rfc3339(),
                completed_at: None,
                duration_seconds: None,
                devices: DeviceInfo { microphone: None, system_audio: None },
                audio_file: String::new(),
                transcript_file: "transcripts.json".into(),
                sample_rate: 48000,
                status: "recording".into(),
            }),
            ..RecordingSaver::new()
        };
        saver.set_meeting_title("Synthetic Calendar title".into(), true);
        let metadata: MeetingMetadata = serde_json::from_slice(
            &std::fs::read(folder.path().join("metadata.json")).unwrap(),
        ).unwrap();
        assert_eq!(metadata.meeting_name.as_deref(), Some("Synthetic Calendar title"));
        assert_eq!(metadata.title_source.as_deref(), Some("google_calendar"));

        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        let id = TranscriptsRepository::save_finalized_with_source(
            &pool,
            &saver.get_meeting_name().unwrap(),
            vec![],
            Some(folder.path().to_string_lossy().into_owned()),
            FolderTranscriptMode::Preserve,
            saver.title_from_google,
        ).await.unwrap();
        let saved: (String, String, bool, String) = sqlx::query_as(
            "SELECT title, title_source, title_is_protected, folder_path FROM meetings WHERE id = ?",
        ).bind(id).fetch_one(&pool).await.unwrap();
        assert_eq!(saved, (
            "Synthetic Calendar title".into(),
            "google_calendar".into(),
            true,
            folder.path().to_string_lossy().into_owned(),
        ));
    }

    #[tokio::test]
    async fn call_end_transcript_only_preserves_drained_tail_in_folder_and_sqlite() {
        let folder = tempfile::tempdir().unwrap();
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        let saver = RecordingSaver { meeting_folder: Some(folder.path().to_owned()), ..RecordingSaver::new() };
        let segment = |sequence_id, text: &str| TranscriptSegment {
            id: format!("seg_{sequence_id}"), text: text.into(), audio_start_time: 0.0,
            audio_end_time: 1.0, duration: 1.0, display_time: "00:00".into(),
            confidence: 1.0, sequence_id,
        };
        saver.add_transcript_segment(segment(1, "synthetic start"));
        let path = folder.path().join("transcripts.json");
        let before_drain = std::fs::read_to_string(&path).unwrap();
        upsert_transcript_segment(&saver.transcript_buffer(), segment(2, "synthetic tail"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before_drain);

        let input = live_save_payload(saver.get_transcript_segments()).into_iter()
            .map(|row| serde_json::from_value(row).unwrap()).collect();
        saver.flush_transcript_only().unwrap();
        let id = TranscriptsRepository::save_finalized_recording(
            &pool, "Synthetic call", input, Some(folder.path().to_str().unwrap().into()), FolderTranscriptMode::PatchLive,
        ).await.unwrap();
        let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved["total_segments"], 2);
        assert_eq!(saved["segments"][1]["text"], "synthetic tail");
        let rows: Vec<String> = sqlx::query_scalar("SELECT transcript FROM transcripts WHERE meeting_id=? ORDER BY rowid")
            .bind(id).fetch_all(&pool).await.unwrap();
        assert_eq!(rows, ["synthetic start", "synthetic tail"]);
        assert_eq!(std::fs::read_dir(folder.path()).unwrap().count(), 1);
    }
}
