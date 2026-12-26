//! Which expected plugins each machine has installed (`service::plugin_installs`).
use time::OffsetDateTime;
use uuid::Uuid;

/// One reported row: an expected source's plugin on a machine and harness.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginInstall {
    pub host: String,
    pub harness: String,
    /// `None`: installed at the harness's user scope, for every project on the machine.
    pub project_id: Option<Uuid>,
    /// The expected source's repository.
    pub repo: String,
    /// `name@marketplace`; empty when nothing from the source is installed.
    pub plugin: String,
    pub installed: bool,
    /// The harness's install scope: `user`, `project` or `local`.
    pub install_scope: Option<String>,
    pub version: Option<String>,
    pub git_commit_sha: Option<String>,
    /// Whether the harness updates the plugin's marketplace on its own; `None`: not reported.
    pub auto_update: Option<bool>,
    pub reported_at: OffsetDateTime,
}

/// One machine's report for one project: it replaces the machine's rows for that project
/// and its global (`project_id` NULL) rows, of the sources in `repos` only (a report from
/// another project leaves the rows of sources it does not cover alone).
#[derive(Debug, Clone)]
pub struct PluginInstallReport {
    pub host: String,
    pub harness: String,
    pub project_id: Option<Uuid>,
    /// The expected sources this report covers; every row's `repo` is one of them.
    pub repos: Vec<String>,
    /// Each row's `host`, `harness` and `reported_at` are the report's.
    pub rows: Vec<PluginInstall>,
    pub now: OffsetDateTime,
}

/// One machine's answer to "install this expected plugin?" (`service::plugin_asks`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginAnswer {
    pub host: String,
    pub harness: String,
    /// `None`: a source for every project, answered once per machine and harness.
    pub project_id: Option<Uuid>,
    pub repo: String,
    /// The plugin's name (without `@marketplace`).
    pub plugin: String,
    /// `installed`, `later` or `never` (install questions); `updated`, `later` or `skip`
    /// (update questions).
    pub answer: String,
    /// The approved commit the question was asked at.
    pub approved_commit: String,
    /// The approved version (manifest version, else commit) an update question named.
    pub version: Option<String>,
    pub answered_at: OffsetDateTime,
}

/// Which answer: one per machine, harness, project (or none), source and plugin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginAnswerKey {
    pub host: String,
    pub harness: String,
    pub project_id: Option<Uuid>,
    pub repo: String,
    pub plugin: String,
}
