use crate::{api::TranscriptSegment, state::AppState};
use regex::Regex;
use serde::{Deserialize, Serialize};
use sqlx::{Sqlite, SqliteConnection, SqlitePool, Transaction};
use std::{collections::BTreeMap, sync::LazyLock};

const LIMIT: usize = 250;
const STALE: &str = "This rule changed. Reload the glossary before editing it.";
const LOAD_ERROR: &str = "Could not load the transcript glossary.";
const SAVE_ERROR: &str = "Could not save the transcript glossary. Try again.";
static WORD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\w").unwrap());

#[derive(Debug, Deserialize, Serialize, sqlx::FromRow)]
#[serde(rename_all = "camelCase")]
pub struct Rule {
    id: String,
    heard_as: String,
    corrected: String,
    enabled: bool,
    revision: i64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Remember {
    heard_as: String,
    corrected: String,
    start_byte: usize,
}

impl Remember {
    pub fn validate_edit(&self, original: &str, edited: &str) -> Result<(), String> {
        validate(&self.heard_as, &self.corrected)?;
        let prefix = original.get(..self.start_byte);
        if let Some((prefix, suffix)) = prefix.zip(
            original
                .get(self.start_byte..)
                .and_then(|tail| tail.strip_prefix(&self.heard_as)),
        ) {
            if edited == format!("{prefix}{}{suffix}", self.corrected) {
                let end = self.start_byte + self.heard_as.len();
                if term_pattern(&self.heard_as).is_ok_and(|pattern| {
                    pattern.find_at(original, self.start_byte)
                        .is_some_and(|m| m.start() == self.start_byte && m.end() == end)
                }) {
                    return Ok(());
                }
                return Err("Select a whole term to remember it, or save it as an ordinary edit.".into());
            }
        }
        Err("Select and replace exactly one term to remember it.".into())
    }

    pub async fn insert(&self, tx: &mut Transaction<'_, Sqlite>) -> Result<(), String> {
        save(tx, None, &self.heard_as, &self.corrected, true).await
    }
}

fn validate(heard_as: &str, corrected: &str) -> Result<(), String> {
    if [heard_as, corrected].iter().any(|term| {
        term.is_empty() || term.len() > 512 || *term != term.trim() || term.chars().any(char::is_control)
    }) {
        return Err("Enter two terms (up to 512 UTF-8 bytes each) without surrounding whitespace or line breaks.".into());
    }
    if heard_as == corrected {
        return Err("The two terms must differ. Changes in capitalization are allowed.".into());
    }
    Ok(())
}

const SELECT: &str = "SELECT id, heard_as, corrected, enabled, revision FROM transcript_glossary ORDER BY id";

async fn save(
    conn: &mut SqliteConnection,
    previous: Option<(&str, i64)>,
    heard_as: &str,
    corrected: &str,
    enabled: bool,
) -> Result<(), String> {
    validate(heard_as, corrected)?;
    let rows: Vec<Rule> = sqlx::query_as(SELECT).fetch_all(&mut *conn).await.map_err(|_| LOAD_ERROR)?;
    let same_source = Regex::new(&format!(r"(?i)\A{}\z", regex::escape(heard_as)))
        .map_err(|_| SAVE_ERROR)?;
    if rows.iter().any(|row| {
        previous.is_none_or(|(id, _)| id != row.id) && same_source.is_match(&row.heard_as)
    }) {
        return Err("A rule already uses that heard-as term. Manage it in Settings > Glossary.".into());
    }

    if let Some((id, revision)) = previous {
        let result = sqlx::query("UPDATE transcript_glossary SET heard_as = ?, corrected = ?, enabled = ?, revision = revision + 1 WHERE id = ? AND revision = ?")
            .bind(heard_as).bind(corrected).bind(enabled).bind(id).bind(revision)
            .execute(&mut *conn).await.map_err(|_| SAVE_ERROR)?;
        if result.rows_affected() != 1 {
            return Err(STALE.into());
        }
    } else {
        if rows.len() >= LIMIT {
            return Err(format!("The glossary is full ({LIMIT} rules). Remove a rule first."));
        }
        sqlx::query("INSERT INTO transcript_glossary (id, heard_as, corrected, enabled) VALUES (?, ?, ?, ?)")
            .bind(uuid::Uuid::new_v4().to_string()).bind(heard_as).bind(corrected).bind(enabled)
            .execute(&mut *conn).await.map_err(|_| SAVE_ERROR)?;
    }
    Ok(())
}

#[tauri::command]
pub async fn glossary_list(state: tauri::State<'_, AppState>) -> Result<Vec<Rule>, String> {
    sqlx::query_as(SELECT)
        .fetch_all(state.db_manager.pool())
        .await
        .map_err(|_| LOAD_ERROR.into())
}

#[tauri::command]
pub async fn glossary_save(state: tauri::State<'_, AppState>, rule: Rule) -> Result<(), String> {
    let mut tx = state.db_manager.pool().begin_with("BEGIN IMMEDIATE").await.map_err(|_| SAVE_ERROR)?;
    let previous = (!rule.id.is_empty()).then_some((rule.id.as_str(), rule.revision));
    save(&mut tx, previous, &rule.heard_as, &rule.corrected, rule.enabled).await?;
    tx.commit().await.map_err(|_| SAVE_ERROR.into())
}

#[tauri::command]
pub async fn glossary_remove(state: tauri::State<'_, AppState>, id: String, revision: i64) -> Result<(), String> {
    let result = sqlx::query("DELETE FROM transcript_glossary WHERE id = ? AND revision = ?")
        .bind(id).bind(revision).execute(state.db_manager.pool()).await.map_err(|_| SAVE_ERROR)?;
    if result.rows_affected() != 1 {
        return Err(STALE.into());
    }
    Ok(())
}

struct Matcher(Vec<(Regex, String)>);

fn term_pattern(heard_as: &str) -> Result<Regex, regex::Error> {
    let word = |ch: char| WORD.is_match(ch.encode_utf8(&mut [0; 4]));
    let start = if heard_as.starts_with(word) { r"\b" } else { "" };
    let end = if heard_as.ends_with(word) { r"\b" } else { "" };
    Regex::new(&format!("(?i){start}{}{end}", regex::escape(heard_as)))
}

impl Matcher {
    fn new(mut rules: Vec<Rule>) -> Self {
        rules.retain(|rule| rule.enabled && validate(&rule.heard_as, &rule.corrected).is_ok());
        Self(rules.into_iter().filter_map(|rule| {
            let regex = term_pattern(&rule.heard_as).ok()?;
            Some((regex, rule.corrected))
        }).collect())
    }

    fn replace(&self, text: &str) -> Option<String> {
        let mut matches = Vec::new();
        for (priority, (regex, replacement)) in self.0.iter().enumerate() {
            let mut offset = 0;
            while let Some(m) = regex.find_at(text, offset) {
                // Enumerate overlapping candidates too (e.g. "a a" in "a a a").
                matches.push((m.start(), m.end(), priority, replacement));
                offset = m.start() + text[m.start()..].chars().next().unwrap().len_utf8();
            }
        }
        matches.sort_unstable_by_key(|&(start, end, priority, _)| {
            // Same-tier ties are resolved by source position, not rule insertion order.
            // Use the matched scalar length: case folding can change UTF-8 byte length.
            (std::cmp::Reverse(text[start..end].chars().count()), start, priority)
        });
        let mut selected = BTreeMap::new();
        for (start, end, _, replacement) in matches {
            if selected.range(..end).next_back().is_some_and(|(_, &(previous_end, _))| previous_end > start) {
                continue;
            }
            selected.insert(start, (end, replacement));
        }
        if selected.is_empty() {
            return None;
        }
        let mut out = String::with_capacity(text.len());
        let mut offset = 0;
        for (start, (end, replacement)) in selected {
            out.push_str(&text[offset..start]);
            out.push_str(replacement);
            offset = end;
        }
        out.push_str(&text[offset..]);
        Some(out)
    }
}

/// Take one profile snapshot per final transcript. Never run against live captions or saved edits.
pub async fn apply(pool: &SqlitePool, segments: &mut [TranscriptSegment]) -> Vec<usize> {
    if segments.is_empty() {
        return Vec::new();
    }
    let rules = match sqlx::query_as(SELECT).fetch_all(pool).await {
        Ok(rules) => rules,
        Err(_) => {
            log::warn!("Transcript glossary unavailable; saving original transcript");
            return Vec::new();
        }
    };
    if rules.is_empty() { return Vec::new(); }
    let texts: Vec<_> = segments.iter().map(|segment| segment.text.clone()).collect();
    let updated = tokio::task::spawn_blocking(move || {
        let matcher = Matcher::new(rules);
        texts.iter().map(|text| matcher.replace(text)).collect::<Vec<_>>()
    }).await;
    let Ok(updated) = updated else {
        log::warn!("Transcript glossary processing failed; saving original transcript");
        return Vec::new();
    };
    let mut changed = Vec::new();
    for (index, (segment, text)) in segments.iter_mut().zip(updated).enumerate() {
        if let Some(text) = text.filter(|text| *text != segment.text) {
            segment.text = text;
            changed.push(index);
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::repositories::transcript::{FolderTranscriptMode, MlxFinalizedRecording, PendingMlxFinal, TranscriptsRepository};

    fn rule(heard_as: &str, corrected: &str, enabled: bool) -> Rule {
        Rule { id: String::new(), heard_as: heard_as.into(), corrected: corrected.into(), enabled, revision: 0 }
    }

    #[test]
    fn literal_unicode_word_edges_and_case_only_replacements() {
        let matcher = Matcher::new(vec![
            rule("c++", "C++", true), rule("ÉLAN", "Élan", true),
            rule("$5", "$10", true), rule("東京", "Tokyo", true),
            rule("unused", "changed", false), rule("", "invalid", true),
        ]);
        assert_eq!(matcher.replace("c++, ac++, élan! mélan e\u{301}lan; $5; 東京、東京都; unused").unwrap(),
            "C++, ac++, Élan! mélan e\u{301}lan; $10; Tokyo、東京都; unused");
        assert_eq!(matcher.replace("unrelated"), None);
    }

    #[test]
    fn longest_overlaps_win_even_when_they_start_later_and_output_never_cascades() {
        let matcher = Matcher::new(vec![
            rule("a b", "wrong", true), rule("b c d", "NEW", true),
            rule("new", "not cascaded", true), rule("a a", "X", true),
            rule("zero a", "Z", true), rule("c d e", "later", true),
        ]);
        assert_eq!(matcher.replace("a b c d e; new; zero a a a").unwrap(),
            "a NEW e; not cascaded; Z X");
    }

    #[test]
    fn validates_a_single_exact_selection_at_a_unicode_byte_offset() {
        let pair = Remember { heard_as: "maya".into(), corrected: "Maya".into(), start_byte: "🎤 ".len() };
        assert!(pair.validate_edit("🎤 maya and maya", "🎤 Maya and maya").is_ok());
        assert!(pair.validate_edit("🎤 maya and maya", "🎤 Maya and Maya").is_err());
        assert!(Remember { start_byte: 1, ..pair }.validate_edit("🎤 maya", "🎤 Maya").is_err());
    }

    #[test]
    fn remembered_selection_must_match_at_its_original_span() {
        let partial = Remember { heard_as: "s".into(), corrected: "q".into(), start_byte: 8 };
        assert!(partial.validate_edit("postgress shipped; s", "postgresq shipped; s").is_err());
        let partial = Remember { heard_as: "e".into(), corrected: "E".into(), start_byte: 0 };
        assert!(partial.validate_edit("e\u{301}lan", "E\u{301}lan").is_err());
        let punctuated = Remember { heard_as: "c++".into(), corrected: "C++".into(), start_byte: 0 };
        assert!(punctuated.validate_edit("c++17", "C++17").is_ok());
    }

    async fn write(pool: &SqlitePool, heard_as: &str, corrected: &str) -> Result<(), String> {
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
        save(&mut tx, None, heard_as, corrected, true).await?;
        tx.commit().await.unwrap();
        Ok(())
    }

    #[tokio::test]
    async fn concurrent_conflicts_and_stale_rule_changes_are_rejected() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("profile.sqlite");
        let pool = SqlitePool::connect_with(sqlx::sqlite::SqliteConnectOptions::new()
            .filename(path).create_if_missing(true)).await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        let (a, b) = tokio::join!(write(&pool, "Élan", "Alpha"), write(&pool, "éLAN", "Beta"));
        assert_ne!(a.is_ok(), b.is_ok());
        let row: Rule = sqlx::query_as(SELECT).fetch_one(&pool).await.unwrap();
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
        save(&mut tx, Some((&row.id, row.revision)), &row.heard_as, "New value", false).await.unwrap();
        assert_eq!(save(&mut tx, Some((&row.id, row.revision)), &row.heard_as, "Stale", true).await.unwrap_err(), STALE);
        tx.commit().await.unwrap();
    }

    #[tokio::test]
    async fn synthetic_recording_saves_exact_text_in_sqlite_and_folder_without_rewriting_earlier_meetings() {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("transcripts.json");
        std::fs::write(&path, br#"{"segments":[{"id":"seg_7","text":"Live caption"}]}"#).unwrap();
        let make_segments = || vec![TranscriptSegment {
            id: "synthetic-passage".into(), text: "post gres and postgres; POST GRES! $5".into(),
            timestamp: "2026-11-29T00:00:00Z".into(), audio_start_time: Some(1.25), audio_end_time: Some(4.5), duration: Some(3.25),
            speaker_word_times: None,
        }];
        let earlier = TranscriptsRepository::save_transcript(&pool, "Earlier", &make_segments(), None).await.unwrap();
        write(&pool, "post gres", "Postgres").await.unwrap();
        write(&pool, "postgres", "PostgreSQL").await.unwrap();
        write(&pool, "$5", "$10").await.unwrap();
        let finalized = MlxFinalizedRecording::persist(&pool, folder.path(), make_segments()).await.unwrap().unwrap();
        let (receipt, payload) = finalized.handoff();
        assert_eq!(payload[0].text, "Postgres and PostgreSQL; Postgres! $10");
        let before_sqlite = std::fs::read(&path).unwrap();
        let pending = PendingMlxFinal::default();
        pending.publish(finalized);
        let folder_path = folder.path().to_str();
        assert!(pending.take(uuid::Uuid::new_v4(), folder_path).is_none());
        assert!(pending.take(receipt, Some("not-the-recording-folder")).is_none());
        let later = pending.take(receipt, folder_path).unwrap().save(&pool, "Later").await.unwrap();
        assert!(pending.take(receipt, folder_path).is_none());
        assert_eq!(std::fs::read(&path).unwrap(), before_sqlite);
        let actual: (String, String, f64, f64, f64) = sqlx::query_as("SELECT transcript,timestamp,audio_start_time,audio_end_time,duration FROM transcripts WHERE meeting_id=?").bind(later).fetch_one(&pool).await.unwrap();
        let expected = "Postgres and PostgreSQL; Postgres! $10";
        assert_eq!(actual, (expected.into(), "2026-11-29T00:00:00Z".into(), 1.25, 4.5, 3.25));
        let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(saved["segments"][0]["text"], expected);
        assert_eq!(saved["segments"][0]["id"], "synthetic-passage");
        let original: String = sqlx::query_scalar("SELECT transcript FROM transcripts WHERE meeting_id=?").bind(earlier).fetch_one(&pool).await.unwrap();
        assert_eq!(original, make_segments()[0].text);
    }

    #[tokio::test]
    async fn mlx_final_survives_lost_handoff_and_sqlite_failure() {
        for with_rules in [false, true] {
            let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
            sqlx::migrate!("./migrations").run(&pool).await.unwrap();
            if with_rules {
                write(&pool, "post gres", "Postgres").await.unwrap();
                write(&pool, "postgres", "PostgreSQL").await.unwrap();
            }
            for fail_sqlite in [false, true] {
                let folder = tempfile::tempdir().unwrap();
                let path = folder.path().join("transcripts.json");
                std::fs::write(&path, br#"{"segments":[{"id":"seg_0","sequence_id":0,"text":"live post gres"}]}"#).unwrap();
                let segments = crate::audio::common::create_transcript_segments(&[("final post gres".into(), 1250., 4500.)]);
                let id = segments[0].id.clone();
                let timestamp = segments[0].timestamp.clone();
                let finalized = MlxFinalizedRecording::persist(&pool, folder.path(), segments).await.unwrap().unwrap();
                let (receipt, _) = finalized.handoff();
                let pending = PendingMlxFinal::default();
                pending.publish(finalized);
                let folder_path = folder.path().to_str().unwrap();
                let bytes = std::fs::read(&path).unwrap();
                let saved: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(saved["segments"], serde_json::json!([{
                    "id": id, "timestamp": timestamp, "sequence_id": 0,
                    "text": if with_rules { "final Postgres" } else { "final post gres" },
                    "audio_start_time": 1.25, "audio_end_time": 4.5, "duration": 3.25,
                }]));

                if fail_sqlite {
                    sqlx::query("CREATE TRIGGER fail_insert BEFORE INSERT ON meetings BEGIN SELECT RAISE(ABORT, 'injected meeting insert failure'); END")
                        .execute(&pool).await.unwrap();
                    let error = pending.take(receipt, Some(folder_path)).unwrap().save(&pool, "Save fails").await.unwrap_err();
                    assert!(error.to_string().contains("injected meeting insert failure"));
                    sqlx::query("DROP TRIGGER fail_insert").execute(&pool).await.unwrap();
                }
                // In the lost-handoff case SQLite was never called; discard all native memory.
                drop(pending);
                let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM meetings WHERE folder_path = ?")
                    .bind(folder_path).fetch_one(&pool).await.unwrap();
                assert_eq!(count, 0);
                assert_eq!(std::fs::read(&path).unwrap(), bytes);

                for mode in [FolderTranscriptMode::Preserve, FolderTranscriptMode::PatchLive] {
                    let live = serde_json::from_value(serde_json::json!([{
                        "id": "0", "sequence_id": 0, "text": "live post gres", "timestamp": timestamp,
                    }])).unwrap();
                    let meeting = TranscriptsRepository::save_finalized_recording(
                        &pool, "Live recovery", live, Some(folder_path.into()), mode,
                    ).await.unwrap();
                    let live_text: String = sqlx::query_scalar("SELECT transcript FROM transcripts WHERE meeting_id = ?")
                        .bind(meeting).fetch_one(&pool).await.unwrap();
                    assert_eq!(live_text, if with_rules { "live Postgres" } else { "live post gres" });
                    assert_eq!(std::fs::read(&path).unwrap(), bytes);
                }
            }
        }
    }

    #[tokio::test]
    async fn empty_mlx_result_and_failed_atomic_write_do_not_publish_a_final() {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("transcripts.json");
        let original = br#"{"segments":[{"id":"seg_7","text":"only live"}]}"#;
        std::fs::write(&path, original).unwrap();
        assert!(MlxFinalizedRecording::persist(&pool, folder.path(), vec![]).await.unwrap().is_none());
        assert_eq!(std::fs::read(&path).unwrap(), original);

        // Force the atomic rename to fail portably, without leaking the temporary file.
        let blocked = tempfile::tempdir().unwrap();
        let blocked_path = blocked.path().join("transcripts.json");
        std::fs::create_dir(&blocked_path).unwrap();
        std::fs::write(blocked_path.join("live-snapshot"), original).unwrap();
        let segments = crate::audio::common::create_transcript_segments(&[("final text".into(), 0., 1000.)]);
        assert!(MlxFinalizedRecording::persist(&pool, blocked.path(), segments).await.is_err());
        assert_eq!(std::fs::read(blocked_path.join("live-snapshot")).unwrap(), original);
        assert_eq!(std::fs::read_dir(blocked.path()).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn ordinary_stop_preserves_native_folder_metadata_and_corrects_only_text() {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("transcripts.json");
        let native = serde_json::json!({
            "version": "1.0", "last_updated": "2026-11-29T00:00:00Z", "total_segments": 1,
            "segments": [{
                "id": "seg_7", "sequence_id": 7, "text": "post gres shipped", "display_time": "[00:01]",
                "confidence": 0.875, "audio_start_time": 1.25, "audio_end_time": 4.5, "duration": 3.25,
            }],
        });
        let snapshot = serde_json::to_vec_pretty(&native).unwrap();
        std::fs::write(&path, &snapshot).unwrap();
        // The ordinary Stop IPC payload carries a frontend ID, not the native folder ID.
        let stop_input = || serde_json::from_value(serde_json::json!([{
            "id": "7", "sequence_id": 7, "text": "post gres shipped", "timestamp": "2026-11-29T00:00:00Z",
            "confidence": 0.875, "audio_start_time": 1.25, "audio_end_time": 4.5, "duration": 3.25,
        }])).unwrap();
        let folder_path = || Some(folder.path().to_string_lossy().into_owned());

        TranscriptsRepository::save_finalized_recording(&pool, "No rules", stop_input(), folder_path(), FolderTranscriptMode::PatchLive).await.unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), snapshot);

        write(&pool, "post gres", "Postgres").await.unwrap();
        let meeting = TranscriptsRepository::save_finalized_recording(&pool, "Corrected", stop_input(), folder_path(), FolderTranscriptMode::PatchLive).await.unwrap();
        let text: String = sqlx::query_scalar("SELECT transcript FROM transcripts WHERE meeting_id=?").bind(meeting).fetch_one(&pool).await.unwrap();
        assert_eq!(text, "Postgres shipped");
        let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let mut expected = native;
        expected["segments"][0]["text"] = text.into();
        expected["last_updated"] = saved["last_updated"].clone();
        assert_eq!(saved, expected);
    }

    #[tokio::test]
    async fn recovery_saves_to_sqlite_without_changing_the_native_snapshot() {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        let folder = tempfile::tempdir().unwrap();
        let folder_path = folder.path().to_string_lossy().into_owned();
        let path = folder.path().join("transcripts.json");
        let snapshot = br#"{
            "version": "1.0", "total_segments": 2,
            "segments": [
                {"id":"seg_7","sequence_id":7,"text":"post gres shipped","confidence":0.875,"display_time":"[00:01]"},
                {"id":"seg_8","sequence_id":8,"text":"Only present in the native snapshot"}
            ]
        }"#;
        std::fs::write(&path, snapshot).unwrap();

        for with_rule in [false, true] {
            let (mode, expected) = if with_rule {
                write(&pool, "post gres", "Postgres").await.unwrap();
                (serde_json::from_str(r#""preserve""#).unwrap(), "Postgres shipped")
            } else {
                (FolderTranscriptMode::default(), "post gres shipped")
            };
            let recovery_input = serde_json::from_value(serde_json::json!([{
                "id": "42", "sequence_id": 7, "text": "post gres shipped", "timestamp": "2026-11-29T00:00:00Z",
            }])).unwrap();
            let meeting = TranscriptsRepository::save_finalized_recording(
                &pool, "Recovered", recovery_input, Some(folder_path.clone()), mode,
            ).await.unwrap();
            let saved: (String, String) = sqlx::query_as(
                "SELECT transcript, folder_path FROM transcripts JOIN meetings ON meetings.id = meeting_id WHERE meeting_id = ?",
            ).bind(meeting).fetch_one(&pool).await.unwrap();
            assert_eq!(saved, (expected.into(), folder_path.clone()));
            assert_eq!(std::fs::read(&path).unwrap(), snapshot);
        }
    }

    #[tokio::test]
    async fn missing_glossary_does_not_block_or_change_the_transcript() {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        let mut segments = crate::audio::common::create_transcript_segments(&[("Raw $5".into(), 0., 1000.)]);
        apply(&pool, &mut segments).await;
        assert_eq!(segments[0].text, "Raw $5");
    }
}
