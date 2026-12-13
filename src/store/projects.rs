//! Project helpers shared by both backends.

use time::OffsetDateTime;

use crate::domain::ProjectId;

/// The newest persisted task, message or linked-PR snapshot activity in one project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectActivity {
    pub project_id: ProjectId,
    pub project_name: String,
    pub project_key: String,
    /// `None` when the project has no task, message or linked-PR activity.
    pub latest_at: Option<OffsetDateTime>,
}
/// The key a local project gets when another project already has `key`: `<key>-<first 6
/// characters of the folder hash>`, so same-named folders on one host stay distinct.
pub fn suffixed_local_key(key: &str, folder: &str) -> String {
    let short: String = folder.chars().take(6).collect();
    format!("{key}-{short}")
}

/// How many numbered keys `local_key_candidates` offers after the two plain ones.
pub const LOCAL_KEY_TRIES: u32 = 100;

/// The keys a new local project tries, in order: `key`, then `suffixed_local_key`, then
/// `<suffixed>-2`, `-3`, … Retired local projects keep their keys (a reclaimed host name, see
/// `Store::release_host`, can leave both plain ones taken), so a new folder still gets one.
pub fn local_key_candidates(key: &str, folder: &str) -> impl Iterator<Item = String> {
    let suffixed = suffixed_local_key(key, folder);
    [key.to_string(), suffixed.clone()]
        .into_iter()
        .chain((2..=LOCAL_KEY_TRIES).map(move |n| format!("{suffixed}-{n}")))
}

/// How many repositories `Store::sync_forge_repos` writes per transaction.
pub const FORGE_SYNC_CHUNK: usize = 200;

/// One repository an App installation listed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForgeRepoSeen {
    /// The project key of the repository, as the bridge normalises a remote
    /// (`github.com/acme/web`, lowercase).
    pub key: String,
    /// The display name a project created for it gets.
    pub display_name: String,
    /// The forge's numeric repository id (stable across renames and transfers).
    pub repo_id: i64,
    /// `owner/name` as the forge lists it now.
    pub full_name: String,
    /// The repository is archived on the forge.
    pub archived: bool,
}

/// One installation's repository listing, for `Store::sync_forge_repos`.
#[derive(Debug, Clone, Copy)]
pub struct ForgeRepoSync<'a> {
    pub forge: &'a str,
    pub host: &'a str,
    /// The installation's account (`forge_accounts.external_id`).
    pub account_external_id: &'a str,
    pub repos: &'a [ForgeRepoSeen],
    /// `repos` is the installation's whole listing: links of this installation not seen
    /// since `run_started` are marked gone. A partial listing marks nothing gone.
    pub complete: bool,
    /// When the listing run began (before its first page was fetched).
    pub run_started: OffsetDateTime,
    pub now: OffsetDateTime,
}

/// What `Store::sync_forge_repos` did, counted per repository (the gone count per link).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ForgeRepoSyncOutcome {
    /// No project resolved the key: one was created and linked.
    pub created: u64,
    /// An existing project (an agent's checkout, or one an alias resolves to) gained a link
    /// to this repository.
    pub linked: u64,
    /// The link existed and was visible: its last-seen time and archived flag were updated.
    pub refreshed: u64,
    /// Links of this installation not seen in a complete run, now marked gone.
    pub gone: u64,
    /// The link existed but was gone: it is visible again.
    pub back: u64,
    /// `local/` keys, which are never created or linked from a forge listing.
    pub skipped_local: u64,
    /// A linked repository listed under a key nothing else holds (renamed or transferred on
    /// the forge): the key was recorded as an alias of the project its link names, so a
    /// checkout of the renamed repository resolves there. Also counted above.
    pub renamed: u64,
    /// A refreshed link whose repository was archived or unarchived on the forge since the
    /// last listing (`archived_upstream` flipped). Also counted in `refreshed`.
    pub archived_changed: u64,
}

/// Whether `key` names a local project (`local/<host>/<folder>`), which a forge listing
/// never creates or links.
pub fn is_local_key(key: &str) -> bool {
    key.starts_with("local/")
}

/// One repository link of a project (a row of `project_forge_repos`), with the
/// installation's account when its `forge_accounts` row is still there. For the Projects
/// pages: the archived filter and the project page's "last seen via" line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectForgeLink {
    pub project_id: crate::domain::ProjectId,
    pub forge: String,
    pub host: String,
    /// The installation id (`forge_accounts.external_id`).
    pub account_external_id: String,
    /// The installation's account login; `None` when the installation row is gone.
    pub account_login: Option<String>,
    /// `Organization` or `User`; `None` when the installation row is gone.
    pub account_kind: Option<String>,
    pub repo_id: i64,
    /// `owner/name` when last seen.
    pub full_name: String,
    /// The installation lists the repository now.
    pub visible: bool,
    /// The repository is archived on the forge.
    pub archived_upstream: bool,
    pub first_seen_at: OffsetDateTime,
    pub last_seen_at: OffsetDateTime,
    pub gone_at: Option<OffsetDateTime>,
}
