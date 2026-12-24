ALTER TABLE tasks ADD COLUMN expected_prs INTEGER CHECK (expected_prs > 0);
