ALTER TABLE tasks ADD COLUMN expected_prs BIGINT CHECK (expected_prs > 0);
