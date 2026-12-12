use std::path::PathBuf;
use std::io::{BufWriter, Write};
use anyhow::{Result, anyhow};
use log::{info, warn, error};
use super::encode::encode_single_audio;
use super::recording_state::AudioChunk;
use super::pipeline::RecordingWindow;
use super::source_tracks::{SourceTracks, FILE_NAME};
use serde::{Serialize, Deserialize};

use super::ffmpeg::find_ffmpeg_path;

/// Audio data without device type (we only store mixed audio)
#[derive(Clone)]
struct AudioData {
    data: Vec<f32>,
    // sample_rate: u32,
}

/// Incremental audio saver that writes checkpoints every 30 seconds
/// to minimize memory usage and enable crash recovery
pub struct IncrementalAudioSaver {
    checkpoint_buffer: Vec<AudioData>,
    checkpoint_interval_samples: usize,  // 30s at 48kHz = 1,440,000 samples
    checkpoint_count: u32,
    checkpoints_dir: PathBuf,
    meeting_folder: PathBuf,
    sample_rate: u32,
    sources: Option<SourceTracks>,
    continuous_mix: Option<BufWriter<std::fs::File>>,
    sources_failed: bool,
}

impl IncrementalAudioSaver {
    /// Create a new incremental saver
    ///
    /// # Arguments
    /// * `meeting_folder` - Path to the meeting folder (contains .checkpoints/)
    /// * `sample_rate` - Sample rate of audio (typically 48000)
    pub fn new(meeting_folder: PathBuf, sample_rate: u32) -> Result<Self> {
        let checkpoints_dir = meeting_folder.join(".checkpoints");

        // Verify checkpoints directory exists
        if !checkpoints_dir.exists() {
            return Err(anyhow!("Checkpoints directory does not exist: {}", checkpoints_dir.display()));
        }

        Ok(Self {
            checkpoint_buffer: Vec::new(),
            checkpoint_interval_samples: sample_rate as usize * 30, // 30 seconds
            checkpoint_count: 0,
            checkpoints_dir,
            meeting_folder,
            sample_rate,
            sources: None,
            continuous_mix: None,
            sources_failed: false,
        })
    }

    /// Add an audio chunk to the buffer
    /// Automatically saves a checkpoint when buffer reaches 30 seconds
    pub fn add_chunk(&mut self, chunk: AudioChunk) -> Result<()> {
        self.add_mixed(chunk.data)
    }

    pub(super) fn add_window(&mut self, window: RecordingWindow) -> Result<()> {
        if !self.sources_failed {
            let stage = self.checkpoints_dir.join(FILE_NAME);
            let saved = if let Some((mic, system)) = window.sources.filter(|(mic, system)| {
                mic.len() == window.mixed.len() && system.len() == window.mixed.len()
                    && self.sample_rate == super::source_tracks::RATE
            }) {
                (|| -> std::io::Result<()> {
                    if self.sources.is_none() { self.sources = Some(SourceTracks::new(&stage)?); }
                    if self.continuous_mix.is_none() {
                        self.continuous_mix = Some(BufWriter::new(std::fs::File::create(self.checkpoints_dir.join("mixed.f32le"))?));
                    }
                    self.continuous_mix.as_mut().unwrap().write_all(bytemuck::cast_slice(&window.mixed))?;
                    self.sources.as_mut().unwrap().append(&mic, &system)
                })().is_ok()
            } else { false };
            if !saved {
                self.sources_failed = true;
                self.sources = None;
                self.continuous_mix = None;
                let _ = std::fs::remove_file(stage);
                let _ = std::fs::remove_file(self.checkpoints_dir.join("mixed.f32le"));
                if cfg!(any(target_os = "macos", target_os = "linux")) {
                    warn!("Optional source audio was disabled; continuing to save mixed audio");
                }
            }
        }
        self.add_mixed(window.mixed)
    }

    fn add_mixed(&mut self, data: Vec<f32>) -> Result<()> {
        let audio_data = AudioData {
            data,
        };

        self.checkpoint_buffer.push(audio_data);

        // Calculate total samples in buffer
        let total_samples: usize = self.checkpoint_buffer
            .iter()
            .map(|c| c.data.len())
            .sum();

        // Save checkpoint when buffer reaches threshold (30 seconds)
        if total_samples >= self.checkpoint_interval_samples {
            self.save_checkpoint()?;
            self.checkpoint_buffer.clear();
        }

        Ok(())
    }

    /// Save current buffer as a checkpoint file
    fn save_checkpoint(&mut self) -> Result<()> {
        // Concatenate all chunks in buffer
        let audio_data: Vec<f32> = self.checkpoint_buffer
            .iter()
            .flat_map(|c| &c.data)
            .cloned()
            .collect();

        if audio_data.is_empty() {
            warn!("Attempted to save empty checkpoint, skipping");
            return Ok(());
        }

        // Generate checkpoint filename
        let checkpoint_path = self.checkpoints_dir
            .join(format!("audio_chunk_{:03}.mp4", self.checkpoint_count));

        // Encode to a new file so a retry never gets an FFmpeg overwrite prompt
        // or exposes an incomplete checkpoint to recovery.
        let stage = tempfile::tempdir_in(&self.checkpoints_dir)?;
        let staged_checkpoint = stage.path().join("audio.mp4");
        encode_single_audio(
            bytemuck::cast_slice(&audio_data),
            self.sample_rate,
            1,  // mono
            &staged_checkpoint,
        )?;
        std::fs::rename(staged_checkpoint, checkpoint_path)?;

        let duration_seconds = audio_data.len() as f32 / self.sample_rate as f32;
        self.checkpoint_count += 1;

        info!("Saved checkpoint {}: {:.2}s of audio ({} samples)",
              self.checkpoint_count,
              duration_seconds,
              audio_data.len());

        Ok(())
    }

    /// Finalize the recording: save final checkpoint, merge all checkpoints, cleanup
    ///
    /// Returns the path to the final merged audio.mp4 file
    pub async fn finalize(&mut self) -> Result<PathBuf> {
        info!("Finalizing incremental recording...");

        // Save final buffer if not empty
        if !self.checkpoint_buffer.is_empty() {
            info!("Saving final checkpoint with remaining {} chunks", self.checkpoint_buffer.len());
            self.save_checkpoint()?;
            self.checkpoint_buffer.clear();
        }

        if self.checkpoint_count == 0 {
            return Err(anyhow!("No audio checkpoints to merge - recording may have failed"));
        }

        // Merge all checkpoints using FFmpeg concat
        let final_audio_path = self.meeting_folder.join("audio.mp4");
        // Independently encoded AAC checkpoints have encoder priming and padding at
        // each seam. Keep them for recovery, but encode the uninterrupted mix when
        // saving aligned tracks so the shared clock has only one codec boundary.
        let aligned = self.finalize_continuous_mix(&final_audio_path).await;
        if !aligned {
            self.merge_checkpoints(&final_audio_path).await?;
        }

        if let Some(sources) = self.sources.take().filter(|_| aligned) {
            if sources.finish().and_then(|_| std::fs::rename(
                self.checkpoints_dir.join(FILE_NAME), self.meeting_folder.join(FILE_NAME),
            )).is_err() {
                warn!("Could not finalize optional source audio; mixed recording was saved");
            }
        }

        // Clean up checkpoints directory
        info!("Cleaning up {} checkpoint files", self.checkpoint_count);
        if let Err(_) = std::fs::remove_dir_all(&self.checkpoints_dir) {
            warn!("Failed to clean up checkpoints");
            // Non-fatal - user can manually delete
        }

        info!("Finalized recording");

        Ok(final_audio_path)
    }

    async fn finalize_continuous_mix(&mut self, output: &std::path::Path) -> bool {
        let Some(mut mix) = self.continuous_mix.take() else { return false; };
        if mix.flush().is_err() { return false; }
        drop(mix);
        let Some(ffmpeg) = find_ffmpeg_path() else { return false; };
        let temporary = self.checkpoints_dir.join("mixed-final.partial");
        let mut command = tokio::process::Command::new(ffmpeg);
        command.kill_on_drop(true)
            .args(["-nostdin", "-v", "error", "-y", "-f", "f32le", "-ar", "48000", "-ac", "1", "-i"])
            .arg(self.checkpoints_dir.join("mixed.f32le"))
            .args(["-c:a", "aac", "-b:a", "192k", "-profile:a", "aac_low", "-movflags", "+faststart", "-f", "mp4"])
            .arg(&temporary);
        let status = tokio::time::timeout(std::time::Duration::from_secs(180), command.output()).await;
        matches!(status, Ok(Ok(result)) if result.status.success()) && std::fs::rename(temporary, output).is_ok()
    }

    /// Merge all checkpoint files into final audio.mp4 using FFmpeg concat
    /// Uses concat demuxer for fast merging without re-encoding
    async fn merge_checkpoints(&self, output: &PathBuf) -> Result<()> {
        info!("Merging {} checkpoints into final audio file...", self.checkpoint_count);

        // Create concat list file for FFmpeg
        let list_file = self.checkpoints_dir.join("concat_list.txt");
        let mut list_content = String::new();

        for i in 0..self.checkpoint_count {
            let checkpoint_path = self.checkpoints_dir
                .join(format!("audio_chunk_{:03}.mp4", i));

            // Verify checkpoint exists
            if !checkpoint_path.exists() {
                return Err(anyhow!("Checkpoint file missing: {}", checkpoint_path.display()));
            }

            // Use absolute path for FFmpeg (required for safe mode)
            let abs_path = checkpoint_path.canonicalize()?;
            list_content.push_str(&format!("file '{}'\n", abs_path.display()));
        }

        std::fs::write(&list_file, list_content)?;

        let ffmpeg_path = find_ffmpeg_path()
            .ok_or_else(|| anyhow!("FFmpeg not found. Please install FFmpeg to finalize recordings."))?;
        info!("FFmpeg selected");

        // Run FFmpeg concat command
        // Using concat demuxer with copy codec for fast merging (no re-encoding)
        
        let mut command = std::process::Command::new(ffmpeg_path);
        
        command.args(&[
            "-f", "concat",          // Use concat demuxer
            "-safe", "0",            // Allow absolute paths
            "-i", list_file.to_str().unwrap(),
            "-c", "copy",            // Copy codec - no re-encoding!
            "-y",                    // Overwrite output file
            output.to_str().unwrap()
        ]);

        // Hide console window on Windows to prevent CMD popup during finalization
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x08000000;
            command.creation_flags(CREATE_NO_WINDOW);
        }

        let ffmpeg_output = command.output()?;

        if !ffmpeg_output.status.success() {
            let stderr = String::from_utf8_lossy(&ffmpeg_output.stderr);
            error!("FFmpeg merge failed");
            return Err(anyhow!("FFmpeg concat failed: {}", stderr));
        }

        // Verify output file was created
        if !output.exists() {
            return Err(anyhow!("Merged audio file was not created: {}", output.display()));
        }

        info!("Successfully merged {} checkpoints", self.checkpoint_count);

        Ok(())
    }

    /// Get the meeting folder path
    pub fn get_meeting_folder(&self) -> &PathBuf {
        &self.meeting_folder
    }

    /// Get current checkpoint count
    pub fn get_checkpoint_count(&self) -> u32 {
        self.checkpoint_count
    }
}

/// Audio recovery status for transcript recovery feature
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioRecoveryStatus {
    pub status: String, // "success" | "partial" | "failed" | "none"
    pub chunk_count: u32,
    pub estimated_duration_seconds: f64,
    pub audio_file_path: Option<String>,
    pub message: String,
}

/// Recover audio from checkpoint files
/// This is called by the transcript recovery system to merge audio chunks after a crash
#[tauri::command]
pub async fn recover_audio_from_checkpoints(
    meeting_folder: String,
    _sample_rate: u32
) -> Result<AudioRecoveryStatus, String> {
    info!("Starting audio recovery");

    let folder_path = PathBuf::from(&meeting_folder);
    let checkpoints_dir = folder_path.join(".checkpoints");

    // Check if checkpoints directory exists
    if !checkpoints_dir.exists() {
        info!("No checkpoints directory found");
        return Ok(AudioRecoveryStatus {
            status: "none".to_string(),
            chunk_count: 0,
            estimated_duration_seconds: 0.0,
            audio_file_path: None,
            message: "No audio checkpoints found".to_string(),
        });
    }

    // Scan for checkpoint files
    let mut checkpoint_files: Vec<_> = std::fs::read_dir(&checkpoints_dir)
        .map_err(|e| format!("Failed to read checkpoints directory: {}", e))?
        .filter_map(|entry| entry.ok())
        .filter(|entry| {
            entry.path().extension().and_then(|s| s.to_str()) == Some("mp4")
        })
        .collect();

    if checkpoint_files.is_empty() {
        info!("No checkpoint files found");
        return Ok(AudioRecoveryStatus {
            status: "none".to_string(),
            chunk_count: 0,
            estimated_duration_seconds: 0.0,
            audio_file_path: None,
            message: "No audio checkpoint files found".to_string(),
        });
    }

    // Sort by filename (audio_chunk_000.mp4, audio_chunk_001.mp4, etc.)
    checkpoint_files.sort_by_key(|entry| entry.path());

    let chunk_count = checkpoint_files.len() as u32;
    let estimated_duration = (chunk_count as f64) * 30.0; // 30 seconds per chunk

    info!("Found {} checkpoint files, estimated duration: {:.2}s", chunk_count, estimated_duration);

    let output_path = folder_path.join("audio.mp4");
    let output_path_str = output_path.to_str().ok_or("Invalid output path")?.to_string();
    let ffmpeg_path = find_ffmpeg_path()
        .ok_or_else(|| "FFmpeg not found. Please install FFmpeg to recover audio.".to_string())?;

    // The concat list lives alongside the chunks. Relative names keep the
    // meeting folder's path out of FFmpeg's concat syntax.
    let recovery_id = uuid::Uuid::new_v4();
    let concat_file_path = checkpoints_dir.join(format!("recover-{recovery_id}.txt"));
    let mut concat_content = String::new();
    for entry in &checkpoint_files {
        let name = entry.file_name().into_string().map_err(|_| "Invalid checkpoint name")?;
        if name.contains(['\n', '\r']) {
            return Err("Invalid checkpoint name".to_string());
        }
        concat_content.push_str(&format!("file '{}'\n", name.replace('\'', "'\\''")));
    }
    std::fs::write(&concat_file_path, concat_content)
        .map_err(|e| format!("Failed to write concat file: {}", e))?;

    let temporary_audio = folder_path.join(format!(".recover-{recovery_id}.mp4"));
    let mut command = tokio::process::Command::new(ffmpeg_path);
    command.kill_on_drop(true)
        .args(["-v", "error", "-nostdin", "-f", "concat", "-safe", "0", "-i"])
        .arg(&concat_file_path)
        .args(["-c", "copy"])
        .arg(&temporary_audio);
    // Hide console window on Windows
    #[cfg(target_os = "windows")]
    {
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        command.creation_flags(CREATE_NO_WINDOW);
    }

    let ffmpeg_result = command.output().await
        .map_err(|error| format!("Failed to run FFmpeg: {error}"))
        .and_then(|output| {
            // A damaged later chunk can silently truncate a concat operation
            // with exit code zero. At error verbosity, warnings are suppressed.
            if output.status.success() && output.stderr.is_empty() {
                Ok(())
            } else {
                Err(format!("FFmpeg failed: {}", String::from_utf8_lossy(&output.stderr)))
            }
        });
    let _ = std::fs::remove_file(concat_file_path);

    match ffmpeg_result {
        Ok(()) => {
            if let Err(error) = std::fs::rename(&temporary_audio, &output_path) {
                let _ = std::fs::remove_file(temporary_audio);
                return Err(format!("Failed to place recovered audio: {error}"));
            }

            info!("Successfully recovered audio from {} checkpoints", chunk_count);

            Ok(AudioRecoveryStatus {
                status: "success".to_string(),
                chunk_count,
                estimated_duration_seconds: estimated_duration,
                audio_file_path: Some(output_path_str),
                message: format!("Successfully recovered {} audio chunks", chunk_count),
            })
        }
        Err(message) => {
            let _ = std::fs::remove_file(temporary_audio);
            error!("FFmpeg recovery failed");
            Ok(AudioRecoveryStatus {
                status: "failed".to_string(),
                chunk_count,
                estimated_duration_seconds: estimated_duration,
                audio_file_path: None,
                message,
            })
        }
    }
}

/// Clean up checkpoint files after successful recording or recovery
/// This command is called by the frontend after successful save to clean up checkpoint files
#[tauri::command]
pub async fn cleanup_checkpoints(meeting_folder: String) -> Result<(), String> {
    info!("Cleaning up checkpoints");

    let folder_path = PathBuf::from(&meeting_folder);
    let checkpoints_dir = folder_path.join(".checkpoints");

    if checkpoints_dir.exists() {
        std::fs::remove_dir_all(&checkpoints_dir)
            .map_err(|e| format!("Failed to remove checkpoints directory: {}", e))?;
        info!("Successfully cleaned up checkpoints directory");
    } else {
        info!("No checkpoints directory to clean up");
    }

    Ok(())
}

/// Check if a meeting folder has audio checkpoint files
/// Returns true if .checkpoints/ directory exists and contains .mp4 files
#[tauri::command]
pub async fn has_audio_checkpoints(meeting_folder: String) -> Result<bool, String> {
    let folder_path = PathBuf::from(&meeting_folder);
    let checkpoints_dir = folder_path.join(".checkpoints");

    // Check if checkpoints directory exists
    if !checkpoints_dir.exists() {
        return Ok(false);
    }

    // Scan for .mp4 checkpoint files
    let has_mp4_files = std::fs::read_dir(&checkpoints_dir)
        .map_err(|e| format!("Failed to read checkpoints directory: {}", e))?
        .filter_map(|entry| entry.ok())
        .any(|entry| {
            entry.path().extension().and_then(|s| s.to_str()) == Some("mp4")
        });

    Ok(has_mp4_files)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;
    use super::super::recording_state::DeviceType;

    #[tokio::test]
    async fn test_checkpoint_creation() {
        // Create temp meeting folder
        let temp_dir = tempdir().unwrap();
        let meeting_folder = temp_dir.path().join("Test_Meeting");
        std::fs::create_dir_all(&meeting_folder).unwrap();
        std::fs::create_dir_all(meeting_folder.join(".checkpoints")).unwrap();

        let mut saver = IncrementalAudioSaver::new(
            meeting_folder.clone(),
            48000
        ).unwrap();

        // Add 60 seconds worth of audio (should create 2 checkpoints)
        for i in 0..120 {  // 120 chunks of 0.5s each
            let chunk = AudioChunk {
                data: vec![0.5f32; 24000],  // 0.5s at 48kHz
                sample_rate: 48000,
                timestamp: i as f64 * 0.5,  // timestamp in seconds
                chunk_id: i as u64,
                device_type: DeviceType::Microphone,
            };
            saver.add_chunk(chunk).unwrap();
        }

        // Verify 2 checkpoints created
        assert_eq!(saver.checkpoint_count, 2);

        // Finalize and verify merge
        let final_path = saver.finalize().await.unwrap();
        assert!(final_path.exists());

        // Verify checkpoints directory deleted
        assert!(!meeting_folder.join(".checkpoints").exists());
    }

    #[tokio::test]
    async fn failed_checkpoint_can_retry_with_the_following_audio_intact() {
        let dir = tempdir().unwrap();
        let checkpoints = dir.path().join(".checkpoints");
        std::fs::create_dir(&checkpoints).unwrap();
        let obstruction = checkpoints.join("audio_chunk_000.mp4");
        std::fs::create_dir(&obstruction).unwrap();
        let mut saver = IncrementalAudioSaver::new(dir.path().to_owned(), 48_000).unwrap();
        saver.checkpoint_interval_samples = 24_000;
        let window = |value| RecordingWindow {
            mixed: vec![value; 24_000],
            sources: None,
        };
        assert!(saver.add_window(window(0.25)).is_err());
        assert_eq!(saver.checkpoint_buffer[0].data.len(), 24_000);
        assert_eq!(saver.get_checkpoint_count(), 0);

        std::fs::remove_dir(obstruction).unwrap();
        saver.add_window(window(0.50)).unwrap();
        assert_eq!(saver.get_checkpoint_count(), 1);
        let output = saver.finalize().await.unwrap();
        let decoded = tokio::process::Command::new(find_ffmpeg_path().unwrap())
            .args(["-v", "error", "-i"]).arg(output)
            .args(["-ac", "1", "-ar", "48000", "-f", "f32le", "-"]).output().await.unwrap();
        assert!(decoded.status.success());
        assert!((decoded.stdout.len() / 4).abs_diff(48_000) <= 1_200);
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[tokio::test]
    async fn saves_aligned_source_audio_across_a_checkpoint_seam() {
        let dir = tempdir().unwrap();
        let checkpoints = dir.path().join(".checkpoints");
        std::fs::create_dir(&checkpoints).unwrap();
        let mut saver = IncrementalAudioSaver::new(dir.path().to_owned(), 48_000).unwrap();
        let boundary = 30 * 48_000;
        let frames = boundary + 9_600;
        for start in (0..frames).step_by(28_800) {
            let end = (start + 28_800).min(frames);
            let mic: Vec<f32> = (start..end).map(|i| if i < boundary { 0.25 } else { 0.0 }).collect();
            let system: Vec<f32> = (start..end).map(|i| if i >= boundary - 240 { 0.5 } else { 0.0 }).collect();
            let mixed = mic.iter().zip(&system).map(|(m, s)| (m + s) * 0.5).collect();
            saver.add_window(RecordingWindow { mixed, sources: Some((mic, system)) }).unwrap();
        }
        let output = saver.finalize().await.unwrap();
        assert_eq!(output, dir.path().join("audio.mp4"));
        assert!(!checkpoints.exists());
        let tracks = std::fs::read(dir.path().join(FILE_NAME)).unwrap();
        assert_eq!(tracks.len(), 44 + frames * 8);
        let sample = |i: usize, channel: usize| {
            let offset = 44 + i * 8 + channel * 4;
            f32::from_le_bytes(tracks[offset..offset + 4].try_into().unwrap())
        };
        assert_eq!(sample(boundary - 241, 1), 0.0);
        assert_eq!(sample(boundary - 240, 1), 0.5);
        assert_eq!(sample(boundary - 1, 0), 0.25);
        assert_eq!(sample(boundary, 0), 0.0);
        let decoded = tokio::process::Command::new(find_ffmpeg_path().unwrap())
            .args(["-v", "error", "-i"]).arg(output)
            .args(["-ac", "1", "-ar", "48000", "-f", "f32le", "-"]).output().await.unwrap();
        assert!(decoded.status.success());
        assert!((decoded.stdout.len() / 4).abs_diff(frames) <= 1_200);
    }

    #[tokio::test]
    async fn interrupted_audio_recovery_merges_checkpoints_and_preserves_audio_on_failure() {
        let temp_dir = tempdir().unwrap();
        let folder = temp_dir.path().join("Interrupted meeting's audio");
        let checkpoints = folder.join(".checkpoints");
        std::fs::create_dir_all(&checkpoints).unwrap();
        let first = checkpoints.join("audio_chunk_000.mp4");
        let second = checkpoints.join("audio_chunk_001's.mp4");
        let samples = vec![0.2f32; 24_000];
        for chunk in [&first, &second] {
            encode_single_audio(bytemuck::cast_slice(&samples), 48_000, 1, chunk).unwrap();
        }
        let recover = || recover_audio_from_checkpoints(folder.to_str().unwrap().to_string(), 48_000);
        let recovered = recover().await.unwrap();
        assert_eq!(recovered.status, "success", "{}", recovered.message);
        assert_eq!(recovered.chunk_count, 2);
        let audio_path = folder.join("audio.mp4");
        let audio = std::fs::read(&audio_path).unwrap();
        let decoded = tokio::process::Command::new(find_ffmpeg_path().unwrap())
            .args(["-v", "error", "-i"]).arg(&audio_path)
            .args(["-f", "f32le", "-"]).output().await.unwrap();
        assert!(decoded.status.success());
        assert!(decoded.stdout.len() >= 48_000 * std::mem::size_of::<f32>());

        std::fs::write(&second, b"damaged test checkpoint").unwrap();
        assert_eq!(recover().await.unwrap().status, "failed");
        assert_eq!(std::fs::read(&audio_path).unwrap(), audio);
        assert_eq!(std::fs::read_dir(&checkpoints).unwrap().count(), 2);
        assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 2);
    }

    #[tokio::test]
    async fn test_empty_recording() {
        let temp_dir = tempdir().unwrap();
        let meeting_folder = temp_dir.path().join("Empty_Test");
        std::fs::create_dir_all(&meeting_folder).unwrap();
        std::fs::create_dir_all(meeting_folder.join(".checkpoints")).unwrap();

        let mut saver = IncrementalAudioSaver::new(
            meeting_folder.clone(),
            48000
        ).unwrap();

        // Try to finalize without adding any chunks
        let result = saver.finalize().await;
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("No audio checkpoints"));
    }
}
