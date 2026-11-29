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
                return Ok(());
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

impl Matcher {
    fn new(mut rules: Vec<Rule>) -> Self {
        rules.retain(|rule| rule.enabled && validate(&rule.heard_as, &rule.corrected).is_ok());
        Self(rules.into_iter().filter_map(|rule| {
            let word = |ch: char| WORD.is_match(ch.encode_utf8(&mut [0; 4]));
            let start = if rule.heard_as.starts_with(word) { r"\b" } else { "" };
            let end = if rule.heard_as.ends_with(word) { r"\b" } else { "" };
            let regex = Regex::new(&format!("(?i){start}{}{end}", regex::escape(&rule.heard_as))).ok()?;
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
pub async fn apply(pool: &SqlitePool, segments: &mut [TranscriptSegment]) {
    if segments.is_empty() {
        return;
    }
    let rules = match sqlx::query_as(SELECT).fetch_all(pool).await {
        Ok(rules) => rules,
        Err(_) => {
            log::warn!("Transcript glossary unavailable; saving original transcript");
            return;
        }
    };
    if rules.is_empty() { return; }
    let texts: Vec<_> = segments.iter().map(|segment| segment.text.clone()).collect();
    let updated = tokio::task::spawn_blocking(move || {
        let matcher = Matcher::new(rules);
        texts.iter().map(|text| matcher.replace(text)).collect::<Vec<_>>()
    }).await;
    let Ok(updated) = updated else {
        log::warn!("Transcript glossary processing failed; saving original transcript");
        return;
    };
    for (segment, text) in segments.iter_mut().zip(updated) {
        if let Some(text) = text {
            segment.text = text;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::repositories::transcript::TranscriptsRepository;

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
        let make_segments = || vec![TranscriptSegment {
            id: "synthetic-passage".into(), text: "post gres and postgres; POST GRES! $5".into(),
            timestamp: "2026-11-29T00:00:00Z".into(), audio_start_time: Some(1.25), audio_end_time: Some(4.5), duration: Some(3.25),
        }];
        let earlier = TranscriptsRepository::save_finalized_recording(&pool, "Earlier", make_segments(), None).await.unwrap();
        write(&pool, "post gres", "Postgres").await.unwrap();
        write(&pool, "postgres", "PostgreSQL").await.unwrap();
        write(&pool, "$5", "$10").await.unwrap();
        let later = TranscriptsRepository::save_finalized_recording(&pool, "Later", make_segments(), Some(folder.path().to_string_lossy().into())).await.unwrap();
        let actual: (String, String, f64, f64, f64) = sqlx::query_as("SELECT transcript,timestamp,audio_start_time,audio_end_time,duration FROM transcripts WHERE meeting_id=?").bind(later).fetch_one(&pool).await.unwrap();
        let expected = "Postgres and PostgreSQL; Postgres! $10";
        assert_eq!(actual, (expected.into(), "2026-11-29T00:00:00Z".into(), 1.25, 4.5, 3.25));
        let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(folder.path().join("transcripts.json")).unwrap()).unwrap();
        assert_eq!(saved["segments"][0]["text"], expected);
        assert_eq!(saved["segments"][0]["id"], "synthetic-passage");
        let original: String = sqlx::query_scalar("SELECT transcript FROM transcripts WHERE meeting_id=?").bind(earlier).fetch_one(&pool).await.unwrap();
        assert_eq!(original, make_segments()[0].text);
    }

    #[tokio::test]
    async fn missing_glossary_does_not_block_or_change_the_transcript() {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        let mut segments = crate::audio::common::create_transcript_segments(&[("Raw $5".into(), 0., 1000.)]);
        apply(&pool, &mut segments).await;
        assert_eq!(segments[0].text, "Raw $5");
    }
}
