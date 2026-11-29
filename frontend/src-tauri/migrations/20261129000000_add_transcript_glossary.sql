CREATE TABLE transcript_glossary (
    id TEXT PRIMARY KEY NOT NULL,
    heard_as TEXT NOT NULL,
    corrected TEXT NOT NULL,
    enabled INTEGER NOT NULL CHECK (enabled IN (0, 1)),
    revision INTEGER NOT NULL DEFAULT 0
);
