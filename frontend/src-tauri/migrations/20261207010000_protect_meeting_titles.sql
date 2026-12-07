ALTER TABLE meetings ADD COLUMN title_is_protected INTEGER NOT NULL DEFAULT 0;

-- Older rows do not distinguish user edits from generated titles.
UPDATE meetings SET title_is_protected = 1;
