-- axl:rebuild Named with the SQLite rebuild of `project_findings` (same version and name in
-- both directories); on Postgres the kind CHECK is only dropped and added again, widened.
--
-- Knowledge: project docs (docs/superpowers/specs/2026-12-19-backlog-and-docs-design.md,
-- "Part 2"), Postgres flavour. Kept in step with
-- migrations/sqlite/202612200514_project_findings_doc_rebuild.sql.
--
-- `project_findings.kind` gains `doc`: a named, long, versioned Markdown document per project.
-- Every existing row passes the wider CHECK.
SET LOCAL lock_timeout = '5s';
ALTER TABLE project_findings DROP CONSTRAINT project_findings_kind_check;
ALTER TABLE project_findings ADD CONSTRAINT project_findings_kind_check
    CHECK (kind IN ('fact', 'failed', 'patch_summary', 'suggestion', 'doc'));
