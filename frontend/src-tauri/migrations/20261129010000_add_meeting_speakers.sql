ALTER TABLE transcripts ADD COLUMN speaker_word_times TEXT;
ALTER TABLE meetings ADD COLUMN speaker_audio_clock TEXT;

CREATE TRIGGER invalidate_speaker_word_times AFTER UPDATE OF transcript ON transcripts
WHEN OLD.transcript <> NEW.transcript AND OLD.speaker_word_times IS NOT NULL
BEGIN
    UPDATE transcripts SET speaker_word_times = NULL WHERE id = NEW.id;
END;

CREATE TABLE meeting_speaker_analysis (
    meeting_id TEXT PRIMARY KEY NOT NULL REFERENCES meetings(id) ON DELETE CASCADE,
    analysis TEXT NOT NULL
);

CREATE TABLE speaker_preferences (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    analyze_after_save INTEGER NOT NULL DEFAULT 0
);
