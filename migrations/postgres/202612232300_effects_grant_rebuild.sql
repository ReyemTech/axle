-- `axl effects retry` uses the same short-lived owner grant as other admin actions.
-- axl:rebuild The paired SQLite migration rebuilds the table; this applies its matching purpose constraint.
ALTER TABLE admin_grants DROP CONSTRAINT admin_grants_purpose_check;
ALTER TABLE admin_grants
    ADD CONSTRAINT admin_grants_purpose_check
    CHECK (purpose IN ('move', 'host-rename', 'backup', 'github', 'effects'));
