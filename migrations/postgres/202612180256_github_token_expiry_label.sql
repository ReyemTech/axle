-- `github_health.token_expires_label`: which read credential `token_expires_at` belongs to
-- (the one that expires soonest, when a project's repositories use several).
ALTER TABLE github_health ADD COLUMN token_expires_label TEXT;
