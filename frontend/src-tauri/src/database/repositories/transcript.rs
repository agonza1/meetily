use crate::api::{TranscriptSearchResult, TranscriptSegment};
use chrono::Utc;
use sqlx::{Connection, Error as SqlxError, SqlitePool};
use log::{error, info};
use std::{path::Path, sync::Mutex};
use uuid::Uuid;

pub struct TranscriptsRepository;

#[derive(serde::Deserialize)]
pub(crate) struct RecordingSaveSegment {
    #[serde(flatten)]
    pub segment: TranscriptSegment,
    pub sequence_id: Option<u64>,
}

#[derive(Clone, Copy, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum FolderTranscriptMode {
    #[default]
    Preserve,
    PatchLive,
}

// One native Stop handoff, bounded even if the WebView never receives the event.
pub(crate) static PENDING_MLX_FINAL: PendingMlxFinal = PendingMlxFinal(Mutex::new(None));

#[derive(Default)]
pub(crate) struct PendingMlxFinal(Mutex<Option<MlxFinalizedRecording>>);

pub(crate) struct MlxFinalizedRecording {
    receipt: Uuid,
    folder: String,
    segments: Vec<TranscriptSegment>,
}

impl PendingMlxFinal {
    pub(crate) fn publish(&self, final_recording: MlxFinalizedRecording) {
        *self.0.lock().unwrap() = Some(final_recording);
    }

    pub(crate) fn take(&self, receipt: Uuid, folder: Option<&str>) -> Option<MlxFinalizedRecording> {
        let mut pending = self.0.lock().unwrap();
        if pending.as_ref().is_some_and(|recording| {
            recording.receipt == receipt && Some(recording.folder.as_str()) == folder
        }) {
            pending.take()
        } else {
            None
        }
    }
}

impl MlxFinalizedRecording {
    pub(crate) async fn persist(
        pool: &SqlitePool,
        folder: &Path,
        mut segments: Vec<TranscriptSegment>,
    ) -> anyhow::Result<Option<Self>> {
        if segments.is_empty() {
            return Ok(None);
        }
        for index in crate::glossary::apply(pool, &mut segments).await {
            segments[index].speaker_word_times = None;
        }
        let folder_path = folder.to_owned();
        let segments = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
            crate::audio::common::write_mlx_final_transcripts_json(&folder_path, &segments)?;
            Ok(segments)
        }).await??;
        Ok(Some(Self { receipt: Uuid::new_v4(), folder: folder.to_string_lossy().into_owned(), segments }))
    }

    pub(crate) fn handoff(&self) -> (Uuid, &[TranscriptSegment]) {
        (self.receipt, &self.segments)
    }

    #[cfg(test)]
    pub(crate) async fn save(self, pool: &SqlitePool, title: &str) -> Result<String, SqlxError> {
        self.save_with_source(pool, title, false).await
    }

    pub(crate) async fn save_with_source(self, pool: &SqlitePool, title: &str, from_google: bool) -> Result<String, SqlxError> {
        TranscriptsRepository::save_with_source(pool, title, &self.segments, Some(self.folder), Some("mlx"), from_google).await
    }
}

impl TranscriptsRepository {
    pub(crate) async fn save_finalized_recording(
        pool: &SqlitePool,
        title: &str,
        input: Vec<RecordingSaveSegment>,
        folder: Option<String>,
        folder_mode: FolderTranscriptMode,
    ) -> Result<String, SqlxError> {
        Self::save_finalized_with_source(pool, title, input, folder, folder_mode, false).await
    }

    pub(crate) async fn save_finalized_with_source(
        pool: &SqlitePool, title: &str, input: Vec<RecordingSaveSegment>, folder: Option<String>,
        folder_mode: FolderTranscriptMode, from_google: bool,
    ) -> Result<String, SqlxError> {
        let (mut segments, sequence_ids): (Vec<_>, Vec<_>) = input.into_iter()
            .map(|entry| (entry.segment, entry.sequence_id)).unzip();
        let changed = crate::glossary::apply(pool, &mut segments).await;
        let meeting_id = Self::save_with_source(pool, title, &segments, folder.clone(), None, from_google).await?;
        if let Some(folder) = folder {
            let write = tokio::task::spawn_blocking(move || {
                let folder = std::path::Path::new(&folder);
                match folder_mode {
                    FolderTranscriptMode::Preserve => Ok(()),
                    FolderTranscriptMode::PatchLive => {
                        let corrections = changed.into_iter()
                            .map(|i| sequence_ids[i].map(|id| (id, segments[i].text.as_str()))
                                .ok_or_else(|| anyhow::anyhow!("Corrected live segment has no sequence ID")))
                            .collect::<anyhow::Result<_>>()?;
                        crate::audio::common::update_recording_transcript_text(folder, corrections)
                    }
                }
            })
            .await;
            if !matches!(write, Ok(Ok(()))) {
                log::warn!("Could not update the recording folder transcript; SQLite save succeeded");
            }
        }
        Ok(meeting_id)
    }

    /// Saves a new meeting and its associated transcript segments.
    /// This function uses a transaction to ensure that either both the meeting
    /// and all its transcripts are saved, or none of them are.
    pub async fn save_transcript(
        pool: &SqlitePool,
        meeting_title: &str,
        transcripts: &[TranscriptSegment],
        folder_path: Option<String>,
    ) -> Result<String, SqlxError> {
        Self::save_with_clock(pool, meeting_title, transcripts, folder_path, None).await
    }

    async fn save_with_clock(
        pool: &SqlitePool,
        meeting_title: &str,
        transcripts: &[TranscriptSegment],
        folder_path: Option<String>,
        audio_clock: Option<&str>,
    ) -> Result<String, SqlxError> {
        Self::save_with_source(pool, meeting_title, transcripts, folder_path, audio_clock, false).await
    }

    async fn save_with_source(
        pool: &SqlitePool, meeting_title: &str, transcripts: &[TranscriptSegment],
        folder_path: Option<String>, audio_clock: Option<&str>, from_google: bool,
    ) -> Result<String, SqlxError> {
        let meeting_id = format!("meeting-{}", Uuid::new_v4());

        let mut conn = pool.acquire().await?;
        let mut transaction = conn.begin().await?;

        let now = Utc::now();

        // 1. Create the new meeting
        let result = sqlx::query(
            "INSERT INTO meetings (id, title, created_at, updated_at, folder_path, speaker_audio_clock, title_source, title_is_protected) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&meeting_id)
        .bind(meeting_title)
        .bind(now)
        .bind(now)
        .bind(&folder_path)
        .bind(audio_clock)
        .bind(from_google.then_some("google_calendar"))
        .bind(from_google)
        .execute(&mut *transaction)
        .await;

        if let Err(e) = result {
            error!("Failed to create meeting with id: {}", meeting_id);
            transaction.rollback().await?;
            return Err(e);
        }

        info!("Successfully created meeting with id: {}", meeting_id);

        // 2. Save each transcript segment with audio timing fields
        for segment in transcripts {
            let transcript_id = format!("transcript-{}", Uuid::new_v4());
            let result = sqlx::query(
                "INSERT INTO transcripts (id, meeting_id, transcript, timestamp, audio_start_time, audio_end_time, duration, speaker_word_times)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?)"
            )
            .bind(&transcript_id)
            .bind(&meeting_id)
            .bind(&segment.text)
            .bind(&segment.timestamp)
            .bind(segment.audio_start_time)
            .bind(segment.audio_end_time)
            .bind(segment.duration)
            // A text transform before INSERT cannot be caught by the edit trigger.
            .bind(audio_clock.and(segment.speaker_word_times.as_ref())
                .filter(|times| times.for_text(&segment.text).is_some())
                .and_then(|times| serde_json::to_string(times).ok()))
            .execute(&mut *transaction)
            .await;

            if let Err(e) = result {
                error!("Failed to save transcript segment for meeting {}", meeting_id);
                transaction.rollback().await?;
                return Err(e);
            }
        }

        info!(
            "Successfully saved {} transcript segments for meeting {}",
            transcripts.len(),
            meeting_id
        );

        // Commit the transaction
        transaction.commit().await?;

        Ok(meeting_id)
    }

    /// Change one passage without altering its timing. Compare the original text to avoid lost edits.
    pub async fn update_text_in_transaction(
        conn: &mut sqlx::SqliteConnection,
        meeting_id: &str,
        transcript_id: &str,
        original: &str,
        text: &str,
    ) -> Result<bool, SqlxError> {
        let changed = sqlx::query(
            "UPDATE transcripts SET transcript = ? WHERE id = ? AND meeting_id = ? AND transcript = ?",
        )
        .bind(text)
        .bind(transcript_id)
        .bind(meeting_id)
        .bind(original)
        .execute(&mut *conn)
        .await?
        .rows_affected()
            == 1;
        if changed {
            sqlx::query("UPDATE meetings SET updated_at = ? WHERE id = ?")
                .bind(Utc::now())
                .bind(meeting_id)
                .execute(&mut *conn)
                .await?;
        }
        Ok(changed)
    }
    #[cfg(test)]
    async fn update_text(
        pool: &SqlitePool,
        meeting_id: &str,
        transcript_id: &str,
        original: &str,
        text: &str,
    ) -> Result<bool, SqlxError> {
        let mut tx = pool.begin().await?;
        let changed = Self::update_text_in_transaction(&mut tx, meeting_id, transcript_id, original, text).await?;
        tx.commit().await?;
        Ok(changed)
    }

    /// Searches for a query string within the transcripts.
    /// It returns a list of matching transcripts with context.
    pub async fn search_transcripts(
        pool: &SqlitePool,
        query: &str,
    ) -> Result<Vec<TranscriptSearchResult>, SqlxError> {
        if query.trim().is_empty() {
            return Ok(Vec::new());
        }

        let search_query = format!("%{}%", query.to_lowercase());

        let rows = sqlx::query_as::<_, (String, String, String, String)>(
            "SELECT m.id, m.title, t.transcript, t.timestamp
             FROM meetings m
             JOIN transcripts t ON m.id = t.meeting_id
             WHERE LOWER(t.transcript) LIKE ?",
        )
        .bind(&search_query)
        .fetch_all(pool)
        .await?;

        let results = rows
            .into_iter()
            .map(|(id, title, transcript, timestamp)| {
                let match_context = Self::get_match_context(&transcript, query);
                TranscriptSearchResult {
                    id,
                    title,
                    match_context,
                    timestamp,
                }
            })
            .collect();

        Ok(results)
    }

    /// Helper function to extract a snippet of text around the first match of a query.
    fn get_match_context(transcript: &str, query: &str) -> String {
        let transcript_lower = transcript.to_lowercase();
        let query_lower = query.to_lowercase();

        match transcript_lower.find(&query_lower) {
            Some(match_index) => {
                let start_index = match_index.saturating_sub(100);
                let end_index = (match_index + query.len() + 100).min(transcript.len());

                let mut context = String::new();
                if start_index > 0 {
                    context.push_str("...");
                }
                context.push_str(&transcript[start_index..end_index]);
                if end_index < transcript.len() {
                    context.push_str("...");
                }
                context
            }
            None => transcript.chars().take(200).collect(), // Fallback to the start of the transcript
        }
    }
}

#[cfg(test)]
mod edit_tests {
    use super::*;
    use crate::database::repositories::meeting_chat;
    use tokio_util::sync::CancellationToken;

    async fn database() -> SqlitePool {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        for id in ["A", "B"] {
            sqlx::query(
                "INSERT INTO meetings(id,title,created_at,updated_at) VALUES(?,?,'2026','2026')",
            )
            .bind(id)
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query("INSERT INTO transcripts(id,meeting_id,transcript,timestamp,audio_start_time,audio_end_time,duration,speaker) VALUES(?,?,'Monday','01:10',70,75,5,'Maya')").bind(id).bind(id).execute(&pool).await.unwrap();
        }
        pool
    }

    #[tokio::test]
    async fn finalized_text_replacement_drops_only_obsolete_word_offsets() {
        use crate::audio::diarization::{TextBoundWordTimes, WordTime};

        let pool = database().await;
        let row = |text: &str, start: f64| TranscriptSegment {
            id: format!("row-{start}"),
            text: text.into(),
            timestamp: "01:10".into(),
            audio_start_time: Some(start),
            audio_end_time: Some(start + 5.0),
            duration: Some(5.0),
            speaker_word_times: Some(TextBoundWordTimes::new(text, vec![
                WordTime { byte: 0, sample: start as usize * 16000 },
                WordTime { byte: 4, sample: (start as usize + 2) * 16000 },
            ])),
        };
        let mut changed = row("Acme ships", 70.0);
        // Mirror a glossary rewrite before INSERT, before the second speaker's word.
        changed.text = changed.text.replace("Acme", "Acme Corporation");
        assert!(changed.text.is_char_boundary(4));
        let neighbor = row("Next item", 75.0);
        let saved = TranscriptsRepository::save_with_clock(&pool, "Meeting", &[changed, neighbor], None, Some("saved"))
            .await.unwrap();
        let clock: String = sqlx::query_scalar("SELECT speaker_audio_clock FROM meetings WHERE id = ?")
            .bind(&saved).fetch_one(&pool).await.unwrap();
        assert_eq!(clock, "saved");

        type Row = (String, String, String, f64, f64, f64, Option<String>);
        let rows: Vec<Row> = sqlx::query_as("SELECT id, transcript, timestamp, audio_start_time, audio_end_time, duration, speaker_word_times FROM transcripts WHERE meeting_id = ? ORDER BY audio_start_time")
            .bind(&saved).fetch_all(&pool).await.unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!((&*rows[0].1, &*rows[0].2, rows[0].3, rows[0].4, rows[0].5), ("Acme Corporation ships", "01:10", 70.0, 75.0, 5.0));
        assert!(rows[0].6.is_none());
        assert_eq!((&*rows[1].1, &*rows[1].2, rows[1].3, rows[1].4, rows[1].5), ("Next item", "01:10", 75.0, 80.0, 5.0));
        let kept: TextBoundWordTimes = serde_json::from_str(rows[1].6.as_deref().unwrap()).unwrap();
        assert_eq!(kept.for_text("Next item").unwrap()[1], WordTime { byte: 4, sample: 77 * 16000 });

        assert!(TranscriptsRepository::update_text(&pool, &saved, &rows[1].0, "Next item", "Next agenda item").await.unwrap());
        let edited: Row = sqlx::query_as("SELECT id, transcript, timestamp, audio_start_time, audio_end_time, duration, speaker_word_times FROM transcripts WHERE id = ?")
            .bind(&rows[1].0).fetch_one(&pool).await.unwrap();
        assert_eq!((&*edited.1, &*edited.2, edited.3, edited.4, edited.5), ("Next agenda item", "01:10", 75.0, 80.0, 5.0));
        assert!(edited.6.is_none());
    }

    #[tokio::test]
    async fn correction_preserves_timing_and_invalidates_only_its_own_chat() {
        let pool = database().await;
        let token = CancellationToken::new();
        for id in ["A", "B"] {
            meeting_chat::load(&pool, id).await.unwrap();
            meeting_chat::append(
                &pool,
                id,
                0,
                meeting_chat::NewExchange {
                    request_id: id,
                    question: "When?",
                    answer: "Monday",
                    provider: "builtin-ai",
                    model: "synthetic",
                    sources_json: "[]",
                    context_truncated: false,
                },
                &token,
            )
            .await
            .unwrap();
        }
        assert!(
            TranscriptsRepository::update_text(&pool, "A", "A", "Monday", "Friday")
                .await
                .unwrap()
        );
        let passage: (String,String,f64,f64,f64,String) = sqlx::query_as("SELECT transcript,timestamp,audio_start_time,audio_end_time,duration,speaker FROM transcripts WHERE id='A'").fetch_one(&pool).await.unwrap();
        assert_eq!(
            passage,
            (
                "Friday".into(),
                "01:10".into(),
                70.0,
                75.0,
                5.0,
                "Maya".into()
            )
        );
        let a = meeting_chat::load(&pool, "A").await.unwrap();
        assert_eq!(a.revision, 2);
        assert!(a.exchanges.is_empty());
        assert_eq!(
            meeting_chat::load(&pool, "B")
                .await
                .unwrap()
                .exchanges
                .len(),
            1
        );
        assert!(
            !TranscriptsRepository::update_text(&pool, "A", "A", "Monday", "Stale overwrite")
                .await
                .unwrap()
        );
        assert!(
            !TranscriptsRepository::update_text(&pool, "B", "A", "Friday", "Wrong meeting")
                .await
                .unwrap()
        );
        assert_eq!(meeting_chat::load(&pool, "A").await.unwrap().revision, 2);
    }

    #[tokio::test]
    async fn concurrent_edits_do_not_overwrite_a_newer_correction() {
        let pool = database().await;
        let (first, second) = tokio::join!(
            TranscriptsRepository::update_text(&pool, "A", "A", "Monday", "Friday"),
            TranscriptsRepository::update_text(&pool, "A", "A", "Monday", "Tuesday")
        );
        assert_ne!(first.unwrap(), second.unwrap());
        let unchanged: String =
            sqlx::query_scalar("SELECT transcript FROM transcripts WHERE id='B'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(unchanged, "Monday");
    }
}
