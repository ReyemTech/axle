ALTER TABLE scopes ADD COLUMN inbox_seq INTEGER NOT NULL DEFAULT 0 CHECK (inbox_seq >= 0);
ALTER TABLE message_recipients ADD COLUMN inbox_seq INTEGER;
CREATE UNIQUE INDEX message_recipients_scope_inbox_seq
    ON message_recipients (scope_id, inbox_seq) WHERE inbox_seq IS NOT NULL;
