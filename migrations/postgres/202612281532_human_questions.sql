ALTER TABLE tasks ADD COLUMN block_ask text;
ALTER TABLE tasks ADD COLUMN block_options text NOT NULL DEFAULT '[]';
ALTER TABLE tasks ADD COLUMN block_question_revision bigint NOT NULL DEFAULT 0;
ALTER TABLE tasks ADD COLUMN block_question_at timestamptz;
