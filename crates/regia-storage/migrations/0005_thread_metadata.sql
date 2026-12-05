ALTER TABLE threads ADD COLUMN archived INTEGER NOT NULL DEFAULT 0;
ALTER TABLE threads ADD COLUMN title_source TEXT NOT NULL DEFAULT 'auto';
ALTER TABLE threads ADD COLUMN auto_title_attempted INTEGER NOT NULL DEFAULT 0;
UPDATE threads SET title_source = 'user' WHERE title IS NOT NULL AND trim(title) <> '';
