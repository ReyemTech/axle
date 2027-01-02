-- Release and deploy settings: copy each project's `project_delivery` values into its own
-- project-scope settings rows (`delivery.stages`, `delivery.release_source`,
-- `delivery.tag_pattern`, `delivery.deploy_source`, `delivery.required_environment`).
-- Kept in step with migrations/sqlite/202701020435_delivery_settings_backfill.sql.
--
-- Expand only: `project_delivery` stays and is still written (a rolled-back binary reads
-- it); its five columns are dropped by a later contract step. Only values that differ from
-- the built-in default are written: no stages, `auto` sources (GitHub for a `github.com`
-- key, generic otherwise), no tag prefix, `production`. A folded project is skipped (its
-- survivor has its own row). It binds each scope in turn (row-level security is forced),
-- and a row the scope already sets is kept, so a rerun writes nothing.

SET LOCAL lock_timeout = '5s';

DO $$
DECLARE
    sc uuid;
BEGIN
    FOR sc IN SELECT id FROM scopes ORDER BY id LOOP
        PERFORM set_config('axl.scope_id', sc::text, true);

        INSERT INTO settings (scope_id, scope, key, value, updated_at, updated_by)
        SELECT sc, v.project_id::text, v.key, v.value, v.updated_at, 'backfill'
          FROM project_delivery d
          JOIN projects p ON p.scope_id = sc AND p.id = d.project_id
          CROSS JOIN LATERAL (VALUES
              (d.project_id, 'delivery.stages', d.stages, d.updated_at,
               jsonb_array_length(d.stages) > 0),
              (d.project_id, 'delivery.release_source', to_jsonb(d.release_source),
               d.updated_at,
               d.release_source <> CASE WHEN split_part(p.key, '/', 1) = 'github.com'
                                        THEN 'github_releases' ELSE 'generic' END),
              (d.project_id, 'delivery.tag_pattern', to_jsonb(COALESCE(d.tag_pattern, '')),
               d.updated_at, COALESCE(d.tag_pattern, '') <> ''),
              (d.project_id, 'delivery.deploy_source', to_jsonb(d.deploy_source),
               d.updated_at,
               d.deploy_source <> CASE WHEN split_part(p.key, '/', 1) = 'github.com'
                                       THEN 'github_deployments' ELSE 'generic' END),
              (d.project_id, 'delivery.required_environment',
               to_jsonb(d.required_environment), d.updated_at,
               d.required_environment <> 'production')
          ) AS v(project_id, key, value, updated_at, differs)
         WHERE d.scope_id = sc AND p.merged_into IS NULL AND v.differs
        ON CONFLICT (scope_id, scope, key) DO NOTHING;
    END LOOP;
    PERFORM set_config('axl.scope_id', '', true);
END $$;
