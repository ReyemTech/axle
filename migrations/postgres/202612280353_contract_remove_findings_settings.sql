-- axl:contract Remove findings.embeddings_* compatibility rows after the new settings names have shipped.
DO $$
DECLARE
    s uuid;
BEGIN
    FOR s IN SELECT id FROM scopes ORDER BY id LOOP
        PERFORM set_config('axl.scope_id', s::text, true);
        DELETE FROM settings
         WHERE scope_id = s AND key IN (
             'findings.embeddings_provider',
             'findings.embeddings_endpoint',
             'findings.embeddings_model',
             'findings.embeddings_region'
         );
    END LOOP;
    PERFORM set_config('axl.scope_id', '', true);
END $$;
