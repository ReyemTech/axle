ALTER TABLE tasks ADD COLUMN block_ask TEXT;
ALTER TABLE tasks ADD COLUMN block_options TEXT NOT NULL DEFAULT '[]';
ALTER TABLE tasks ADD COLUMN block_question_revision INTEGER NOT NULL DEFAULT 0;
ALTER TABLE tasks ADD COLUMN block_question_at TEXT;
