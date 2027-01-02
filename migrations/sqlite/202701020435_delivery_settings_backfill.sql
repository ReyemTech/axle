-- Release and deploy settings: copy each project's `project_delivery` values into its own
-- project-scope settings rows (`delivery.stages`, `delivery.release_source`,
-- `delivery.tag_pattern`, `delivery.deploy_source`, `delivery.required_environment`).
-- Kept in step with migrations/postgres/202701020435_delivery_settings_backfill.sql.
--
-- Expand only: `project_delivery` stays and is still written (a rolled-back binary reads
-- it); its five columns are dropped by a later contract step. Only values that differ from
-- the built-in default are written: no stages, `auto` sources (GitHub for a `github.com`
-- key, generic otherwise), no tag prefix, `production`. A folded project is skipped (its
-- survivor has its own row). A row the scope already sets is kept, so a rerun writes
-- nothing.

INSERT INTO settings (scope_id, scope, key, value, updated_at, updated_by)
SELECT scope_id, scope, key, value, updated_at, 'backfill' FROM (
    SELECT d.scope_id, d.project_id AS scope, 'delivery.stages' AS key, d.stages AS value,
           d.updated_at
      FROM project_delivery d
      JOIN projects p ON p.scope_id = d.scope_id AND p.id = d.project_id
     WHERE p.merged_into IS NULL AND json_array_length(d.stages) > 0
    UNION ALL
    SELECT d.scope_id, d.project_id, 'delivery.release_source', json_quote(d.release_source),
           d.updated_at
      FROM project_delivery d
      JOIN projects p ON p.scope_id = d.scope_id AND p.id = d.project_id
     WHERE p.merged_into IS NULL
       AND d.release_source <> CASE
               WHEN p.key = 'github.com' OR substr(p.key, 1, 11) = 'github.com/'
               THEN 'github_releases' ELSE 'generic' END
    UNION ALL
    SELECT d.scope_id, d.project_id, 'delivery.tag_pattern', json_quote(d.tag_pattern),
           d.updated_at
      FROM project_delivery d
      JOIN projects p ON p.scope_id = d.scope_id AND p.id = d.project_id
     WHERE p.merged_into IS NULL AND COALESCE(d.tag_pattern, '') <> ''
    UNION ALL
    SELECT d.scope_id, d.project_id, 'delivery.deploy_source', json_quote(d.deploy_source),
           d.updated_at
      FROM project_delivery d
      JOIN projects p ON p.scope_id = d.scope_id AND p.id = d.project_id
     WHERE p.merged_into IS NULL
       AND d.deploy_source <> CASE
               WHEN p.key = 'github.com' OR substr(p.key, 1, 11) = 'github.com/'
               THEN 'github_deployments' ELSE 'generic' END
    UNION ALL
    SELECT d.scope_id, d.project_id, 'delivery.required_environment',
           json_quote(d.required_environment), d.updated_at
      FROM project_delivery d
      JOIN projects p ON p.scope_id = d.scope_id AND p.id = d.project_id
     WHERE p.merged_into IS NULL AND d.required_environment <> 'production'
) WHERE true
ON CONFLICT (scope_id, scope, key) DO NOTHING;
