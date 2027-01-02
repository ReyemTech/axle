//! The Settings page (UI rework phase 5, spec §D.4): one scope at a time, your defaults or
//! one project's overrides (the shared ProjectPicker; it follows the bar's project scope
//! unless `?scope=` names one), in 8 sections with an index and a search. Every value says
//! whether it is the built-in default, your default, or overridden for the project, and can
//! be reset to inherit; on your defaults each row names the projects that override it.
//!
//! A row saves on change (htmx) and the toast offers Undo; without script each section has
//! one Save button. Writes go through the registry (`crate::settings`), take effect on the
//! next request, publish `SettingsChanged`, and are recorded in the append-only settings
//! log. Also `GET /ui`, which lands where `ui.default_view` says.

use super::components::{Nav, PickerOptions, Shell};
use std::collections::HashMap;

use askama::Template;
use axum::Extension;
use axum::extract::{Form, Path, Query, State};
use axum::http::{HeaderMap, HeaderValue};
use axum::response::{Html, IntoResponse, Redirect, Response};
use serde::Deserialize;
use serde_json::{Value, json};

use super::SessionCtx;
use super::views::{UiError, UiResult, html};
use crate::domain::{Project, ProjectId};
use crate::events::Event;
use crate::http::AppState;
use crate::service::config_files::{self, subject_of};
use crate::service::settings::{self, SettingsError};
use crate::settings::{
    CURRENCIES, Effective, EffectiveSetting, KeySpec, Kind, LAYOUTS, PAGES, SettingScope, Source,
    StoredSetting, USAGE_SHOW, parse_clock,
};
use crate::store::StoreError;

// ---------------------------------------------------------------- landing

/// `GET /ui`: the page `ui.default_view` names, on its project when it names one that still
/// exists (else all projects).
pub async fn landing(State(state): State<AppState>) -> UiResult<Response> {
    let view = settings::effective(&*state.store, None)
        .await?
        .default_view();
    let project = match view.project {
        Some(key) => state.store.get_project_by_key(&key).await?,
        None => None,
    };
    let filter = |base: &str| match &project {
        Some(p) if base.contains('?') => format!("{base}&project={}", p.id),
        Some(p) => format!("{base}?project={}", p.id),
        None => base.to_string(),
    };
    let to = match view.page.as_str() {
        "needs-you" => "/ui/#needs-you".to_string(),
        "inbox" => "/ui/activity".to_string(),
        "tasks" => filter("/ui/activity?view=finished"),
        _ => filter("/ui/board"),
    };
    Ok(Redirect::to(&to).into_response())
}

// ---------------------------------------------------------------- page

#[derive(Deserialize, Default)]
pub struct SettingsQuery {
    /// `user` or blank (your defaults) or a project id; absent: the remembered project
    /// scope, else your defaults.
    #[serde(default)]
    pub scope: Option<String>,
    /// Narrows the rows to those whose label, key or help contains it (the no-script
    /// search; with script the box filters as you type).
    #[serde(default)]
    pub q: Option<String>,
    /// After a decision on a config file change: `approved`, `rejected` or `gone` (it was no
    /// longer open).
    #[serde(default)]
    pub decided: Option<String>,
}

pub struct Choice {
    pub value: String,
    pub label: String,
    pub selected: bool,
    /// A `picker-multi` option's group; blank for none.
    pub group: &'static str,
    /// A `picker-multi` option's description, under its label in the list.
    pub hint: String,
}

/// One form control of a setting.
#[derive(Default)]
pub struct Field {
    /// The form field name (`p0:name` for a field of a repeated group).
    pub name: String,
    pub label: &'static str,
    /// `select`, `number`, `text`, `textarea`, `check`, `lines` (the Settings list
    /// editor: one entry per line, monospace, never wrapped, checked as you type), or
    /// `picker-multi` (the searchable picker with chips over `options`; the form posts the
    /// field once per chosen value). A `lines` field with `options` holds `key = Name`
    /// lines whose keys are those options' values (checked as you type); with `words`,
    /// one word per line (fleet labels); otherwise globs.
    pub control: &'static str,
    /// A `lines` field of single words, checked as such as you type.
    pub words: bool,
    pub options: Vec<Choice>,
    pub value: String,
    pub min: i64,
    pub max: i64,
    /// A `number` field's step; blank for whole numbers.
    pub step: &'static str,
    pub checked: bool,
    pub placeholder: &'static str,
    /// A `lines` field's height in lines (it grows with what it holds).
    pub rows: usize,
    /// On the first field of a group of fields (one of your presets): the group's legend;
    /// the group is a fieldset up to the field marked `group_end`.
    pub group: String,
    pub group_end: bool,
    /// Shown only while the group's `:repeat` select holds one of these words (CSS, no
    /// script); blank: always shown.
    pub show_for: &'static str,
    /// A `note`'s text is a reason the group would be refused.
    pub bad: bool,
}

impl Field {
    /// A `picker-multi` field's options for `picker::select`.
    pub fn picker(&self) -> PickerOptions {
        self.options.iter().fold(PickerOptions::new(), |o, c| {
            let o = if c.group.is_empty() {
                o.option(&c.value, &c.label, c.selected)
            } else {
                o.grouped(c.group, &c.value, &c.label, c.selected)
            };
            o.hint(&c.hint)
        })
    }
}

/// The page's sections: `(anchor id, title)`, in order. A key's section comes from its
/// prefix ([`section_of`]), with the autonomy keys split out of `work.*`.
pub const SECTIONS: [(&str, &str); 10] = [
    ("interface", "Interface"),
    ("work", "Work and wake-ups"),
    ("autonomy", "Autonomy"),
    ("review", "Review"),
    ("delivery", "Delivery"),
    ("needs-you", "Needs you"),
    ("handoff", "Handoff"),
    ("knowledge", "Knowledge"),
    ("done", "Done"),
    ("agent", "Agent context"),
];

/// The section `key` is listed in.
pub fn section_of(key: &str) -> &'static str {
    match key.split_once('.').map_or(key, |(prefix, _)| prefix) {
        "ui" => "interface",
        "work"
            if key.starts_with("work.autonomy")
                || matches!(key, "work.plan_auto_approve" | "work.plan_low") =>
        {
            "autonomy"
        }
        "work" | "harness" | "tasks" | "fleet" => "work",
        "review" | "guardrails" => "review",
        "delivery" => "delivery",
        "needs_you" => "needs-you",
        "handoff" => "handoff",
        "knowledge" => "knowledge",
        "agent" | "sources" | "registry" => "agent",
        _ => "done",
    }
}

/// One setting on the page.
pub struct SettingRow {
    pub key: &'static str,
    pub label: &'static str,
    /// The help's first sentence, always shown.
    pub help: &'static str,
    /// The rest of the help, behind "More…".
    pub more: &'static str,
    /// The label's tooltip; blank for none.
    pub tip: &'static str,
    /// A link under "More…", `(href, text)`; blank for none.
    pub more_link: (&'static str, &'static str),
    /// Stored and shown, not acted on yet.
    pub later: bool,
    /// A dependent setting is disabled because review requests are off.
    pub disabled_reason: Option<&'static str>,
    /// The effective value in words.
    pub value: String,
    /// Where it comes from, in words.
    pub source: String,
    /// `default`, `user` or `project` (a hook for styling; the words above carry it).
    pub source_kind: &'static str,
    /// This scope sets the key itself, so it can be reset.
    pub overridden: bool,
    /// A project scope sets it (the "Overridden" label).
    pub project_override: bool,
    pub reset_label: &'static str,
    /// `false` on a project scope for a key set in the owner's defaults only.
    pub editable: bool,
    pub fields: Vec<Field>,
    /// On your defaults: the projects that override the key, `(name, link)`.
    pub overridden_in: Vec<(String, String)>,
    /// What the search box matches: label, key and help, lowercased.
    pub search: String,
    /// The row's controls take the row's full width (a Settings list editor).
    pub wide: bool,
    /// The value as pretty JSON, read-only under "View JSON"; blank for none.
    pub json: String,
    /// Why the no-script save refused this row; the fields hold what was typed.
    pub error: Option<String>,
    /// The risk-tiers row's "Test a path" answer and "What this covers"; `None` elsewhere.
    pub cover: Option<Cover>,
    /// The planning-model row: the models each machine's harness reported, one line per
    /// host and harness, in words; empty elsewhere.
    pub reported: Vec<String>,
    /// Why the row cannot be edited when the workspace repo's `axle.toml` locks it.
    pub lock: Option<String>,
    /// Config file changes to this key waiting for the owner.
    pub pending: Vec<PendingRow>,
}

impl SettingRow {
    /// Extra attributes of a `picker-multi` field's select: disabled with the row.
    pub fn picker_attrs(&self) -> &'static str {
        if self.disabled_reason.is_some() {
            "disabled"
        } else {
            ""
        }
    }
}

/// A config file's change to a gated key, waiting for the owner's Approve or Reject.
pub struct PendingRow {
    pub id: String,
    /// The file in words: "the workspace repo's axle.toml".
    pub file: &'static str,
    /// The file's commit, short.
    pub commit: String,
    /// The value in force (the last approved) and the file's, as compact JSON; `None`: not
    /// set.
    pub from: Option<String>,
    pub to: Option<String>,
    /// The live repo-local rules an `extension_enable` change moves, with their text.
    pub rules: Vec<RuleChange>,
    /// A registry subscription or extension change: reviewed on the Registry tab, which
    /// checks the registry entries the owner saw.
    pub registry: bool,
}

/// A live `local.*` rule an `extension_enable` change adds to, removes from or edits in
/// `extensions.live_rules`.
#[derive(Debug)]
pub struct RuleChange {
    pub name: String,
    /// `added`, `removed` or `changed`, for tests and styling.
    pub change: &'static str,
    /// What approving does to it, in words.
    pub words: &'static str,
    /// The rule as last approved into the live list, and as this change would approve it.
    pub before: RuleSide,
    pub after: RuleSide,
}

/// One side of a [`RuleChange`]: the rule's text, or why there is none.
#[derive(Debug)]
pub struct RuleSide {
    pub text: Option<RuleText>,
    pub note: &'static str,
}

/// A rule's `when`, `action` and `permissions`, as TOML a repo file would write.
#[derive(Debug)]
pub struct RuleText {
    pub when: String,
    pub action: String,
    pub permissions: String,
}

/// The live local rules change `c` moves (`extensions.live_rules` in its from and to
/// values), with their text from the project's applied repo file in `live`: the edited text
/// is its `local_rules`, the approved one its `pinned_rules` (`config_files::pinned_rule`).
pub(super) fn rule_changes(
    c: &crate::store::PendingChange,
    live: &[crate::store::ConfigSnapshot],
) -> Vec<RuleChange> {
    let Some((Some(project), _)) = subject_of(&c.subject).filter(|_| c.kind == "extension_enable")
    else {
        return Vec::new();
    };
    let parsed = live
        .iter()
        .find(|s| {
            s.project_id == Some(project.as_uuid())
                && s.path == crate::settings::ConfigFile::Repo.path()
        })
        .and_then(|s| s.parsed_json.as_ref());
    let pins = |v: &Option<Value>| {
        v.as_ref()
            .and_then(|v| v["live_rules"].as_object())
            .cloned()
            .unwrap_or_default()
    };
    let (old, new) = (pins(&c.from_value), pins(&c.to_value));
    let side = |name: &str, sum: Option<&Value>| match sum {
        None => RuleSide {
            text: None,
            note: "Not in the live list.",
        },
        Some(sum) => RuleSide {
            text: parsed
                .and_then(|p| config_files::pinned_rule(p, name, sum))
                .map(|r| RuleText {
                    when: toml_inline(&r["when"]),
                    action: toml_inline(&r["action"]),
                    permissions: r["permissions"]
                        .as_array()
                        .filter(|a| !a.is_empty())
                        .map_or("none".into(), |a| {
                            a.iter().map(toml_inline).collect::<Vec<_>>().join(", ")
                        }),
                }),
            note: "Its text was not recorded.",
        },
    };
    let mut names: Vec<&String> = old.keys().chain(new.keys()).collect();
    names.sort();
    names.dedup();
    names
        .into_iter()
        .filter(|n| old.get(*n) != new.get(*n))
        .map(|n| {
            let (change, words) = match (old.contains_key(n), new.contains_key(n)) {
                (false, _) => ("added", "Goes live: approving lets it act."),
                (_, false) => ("removed", "Leaves live: approving stops it acting."),
                _ => (
                    "changed",
                    "Edited: until you approve it only records (shadow); approving lets the new text act.",
                ),
            };
            RuleChange {
                name: n.clone(),
                change,
                words,
                before: side(n, old.get(n)),
                after: side(n, new.get(n)),
            }
        })
        .collect()
}

/// `v` as an inline TOML value: `{ "change.files" = { gt = 1 } }`.
fn toml_inline(v: &Value) -> String {
    match v {
        Value::Null => "not set".into(),
        Value::String(s) => toml_edit::Value::from(s.as_str()).to_string().trim().into(),
        Value::Array(a) => format!(
            "[{}]",
            a.iter().map(toml_inline).collect::<Vec<_>>().join(", ")
        ),
        Value::Object(o) => format!(
            "{{ {} }}",
            o.iter()
                .map(|(k, v)| format!(
                    "{} = {}",
                    toml_edit::Key::new(k).display_repr(),
                    toml_inline(v)
                ))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        other => other.to_string(),
    }
}

/// The file of a config layer in words.
fn file_words(project: Option<ProjectId>) -> &'static str {
    if project.is_some() {
        "this project's .axle/config.toml"
    } else {
        "the workspace repo's axle.toml"
    }
}

/// The first 7 characters of a commit.
fn short(commit: &str) -> &str {
    &commit[..commit.len().min(7)]
}

/// What a `delivery.auto_merge_tiers` value covers: each preset it names, then its own
/// lists; and the answer for the "Test a path" field.
pub struct Cover {
    /// Which tier the tested path takes and why; blank when no path is typed.
    pub test: String,
    pub layers: Vec<CoverLayer>,
}

/// One layer of a tiers value: a preset, or the row's own lists.
pub struct CoverLayer {
    pub title: String,
    /// How the test answer names a match in it: `preset rust`, or blank for the own lists.
    pub source: String,
    /// `None`: the preset does not exist.
    pub default: Option<&'static str>,
    pub high: Vec<String>,
    pub low: Vec<String>,
}

/// The cover of `tiers` (as the registry stores it) with `custom` presets, testing `path`.
/// The answer comes from the engine's own resolve and classify, so it cannot drift.
fn cover(tiers: &Value, custom: &Value, path: &str) -> Cover {
    use crate::delivery::engine::model::ChangedFile;
    use crate::delivery::engine::risk_tiers::{RiskTiers, Tier, classify};
    use crate::delivery::engine::tier_presets::{find, resolve};
    let strings = |v: &Value| -> Vec<String> {
        v.as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|g| g.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    };
    let mut layers: Vec<CoverLayer> = preset_names(tiers)
        .into_iter()
        .map(|key| match find(key, custom) {
            Some(p) => CoverLayer {
                title: format!("Preset {key}"),
                source: format!("preset {key}"),
                default: Some(p.default.as_str()),
                high: p.high,
                low: p.low,
            },
            None => CoverLayer {
                title: format!("Preset {key}: no such preset, so every path is high risk"),
                source: format!("preset {key}"),
                default: None,
                high: vec![],
                low: vec![],
            },
        })
        .collect();
    layers.push(CoverLayer {
        title: "This row's own lists".into(),
        source: String::new(),
        default: Some(if str_at(tiers, "default") == Some("low") {
            "low"
        } else {
            "high"
        }),
        high: strings(&tiers["high"]),
        low: strings(&tiers["low"]),
    });
    let path = path.trim();
    let test = if path.is_empty() {
        String::new()
    } else {
        match resolve(tiers, custom) {
            Err(why) => format!("High risk: {why}."),
            Ok(r) => {
                let t = RiskTiers::new(&r.high, &r.low, r.default);
                let file = ChangedFile {
                    path: path.to_string(),
                    additions: 0,
                    deletions: 0,
                    change: "modified".into(),
                    previous_path: None,
                };
                let verdict = classify(&t, &[file], true);
                let m = &verdict.matched[0];
                let tier = match m.tier {
                    Tier::High => "High risk",
                    Tier::Low => "Low risk",
                };
                match &m.glob {
                    Some(g) => {
                        let list = m.tier.as_str();
                        // The first layer that lists it (the merge keeps the first copy).
                        let from = layers
                            .iter()
                            .find(|l| match m.tier {
                                Tier::High => l.high.contains(g),
                                Tier::Low => l.low.contains(g),
                            })
                            .map_or(String::new(), |l| {
                                if l.source.is_empty() {
                                    format!(" (your {list} list)")
                                } else {
                                    format!(" ({}, {list} list)", l.source)
                                }
                            });
                        format!("{tier}: matched {g}{from}")
                    }
                    None => format!(
                        "{tier}: no glob matched; the default is {}",
                        r.default.as_str()
                    ),
                }
            }
        }
    };
    Cover { test, layers }
}

/// One setting row as a component: on the page, and alone (out of band) after an in-place
/// save, with the toast that offers Undo.
#[derive(Template)]
#[template(path = "_setting_row.html")]
pub struct SettingRowView {
    r: SettingRow,
    /// The session's CSRF token; blank renders the row read-only.
    token: String,
    /// Swap it in place of the row on the page (`hx-swap-oob`).
    oob: bool,
    /// Sent with another key's write (`data-setting-refresh`): static/settings.js never
    /// lets it replace a row edited since it was rendered.
    refresh: bool,
    /// The scope the row shows (`user` or the project id): the out-of-band swap targets
    /// only a row of that scope, so a write to one scope never replaces another's row.
    scope: String,
}

impl askama::filters::HtmlSafe for SettingRowView {}

impl SettingsPage {
    /// Whether any row is left after the search.
    fn any_rows(&self) -> bool {
        self.sections.iter().any(|s| !s.rows.is_empty())
    }
}

/// A section of rows.
pub struct Section {
    pub id: &'static str,
    /// `section-<id>`, its anchor.
    pub anchor: String,
    pub title: &'static str,
    pub rows: Vec<SettingRowView>,
}

#[derive(Template)]
#[template(path = "settings.html")]
struct SettingsPage {
    shell: Shell,
    /// The scope the forms write: `user` or the project id.
    scope: String,
    /// The project of a project scope, `(id, name)`.
    project: Option<(String, String)>,
    /// "Your defaults: …" or "Overrides for axle: …".
    scope_line: String,
    sections: Vec<Section>,
    /// The id of the line that says GitHub tokens moved to the Tokens page, so an old
    /// `#github-credentials` link still lands somewhere that says where they went.
    moved_anchor: &'static str,
    /// Rows before the search.
    total: usize,
    q: String,
    /// Whether the page links the instance admin's Server health page.
    instance_admin: bool,
    /// A refused no-script save: why, and the anchor of the row it names.
    error: Option<(String, String)>,
    /// Config files whose newest version was refused, while the last good one stays.
    file_errors: Vec<FileError>,
    /// Changes to the workspace repo's lock list waiting for the owner.
    lock_pending: Vec<PendingRow>,
    /// Registry subscription and extension changes, reviewed on the Registry tab.
    registry_pending: Vec<PendingRow>,
    /// The line that confirms a decision on a config file change; blank for none.
    decided: &'static str,
}

/// A config file whose newest version was refused.
pub struct FileError {
    /// "The workspace repo's axle.toml @ abc1234 was refused:".
    pub head: String,
    pub reasons: Vec<String>,
    /// What applies instead, in words.
    pub in_use: String,
}

/// The refused config file `f` in words, with its layer's project (`None`: the workspace
/// repo's); `None` for a registry's or source's snapshot. `live`: the layers in force, for
/// the last good version. Settings and Needs you both show it.
pub(super) fn file_error(
    f: &crate::store::ConfigSnapshot,
    live: &[crate::store::ConfigSnapshot],
) -> Option<(Option<ProjectId>, FileError)> {
    let project = f.project_id.map(ProjectId::from);
    let path = if project.is_some() {
        crate::settings::ConfigFile::Repo
    } else {
        crate::settings::ConfigFile::Workspace
    }
    .path();
    if f.source_id.is_some() || f.path != path {
        return None;
    }
    let files = config_files::file_layers(live, project);
    let good = if project.is_some() {
        files.repo
    } else {
        files.workspace
    };
    let file = file_words(project);
    Some((
        project,
        FileError {
            head: format!(
                "{}{} @ {} was refused:",
                file[..1].to_uppercase(),
                &file[1..],
                short(&f.commit_sha)
            ),
            reasons: f
                .errors
                .as_array()
                .into_iter()
                .flatten()
                .map(|e| e.as_str().map_or_else(|| e.to_string(), str::to_string))
                .collect(),
            in_use: match good {
                Some(g) => format!(
                    "The last good version, @ {}, is still in use until a fixed file is merged.",
                    short(&g.commit)
                ),
                None => "No earlier version was applied, so this file sets nothing until a \
                         fixed one is merged."
                    .to_string(),
            },
        },
    ))
}

/// The open change `c` as a row, with its layer's project and its key (`lock` for the lock
/// list); `None` for a subject it cannot read. `live`: the layers in force, for the commit
/// (a newer file would have superseded the change). Settings and Needs you both show it.
pub(super) fn pending_row<'a>(
    c: &'a crate::store::PendingChange,
    live: &[crate::store::ConfigSnapshot],
) -> Option<(Option<ProjectId>, &'a str, PendingRow)> {
    let text = |v: &Option<Value>| v.as_ref().map(Value::to_string);
    let (project, key) = subject_of(&c.subject)?;
    let layer = config_files::file_layers(live, project);
    let layer = if project.is_some() {
        layer.repo
    } else {
        layer.workspace
    };
    let commit = layer.map_or(String::new(), |l| short(&l.commit).to_string());
    Some((
        project,
        key,
        PendingRow {
            id: c.id.to_string(),
            file: file_words(project),
            commit,
            from: text(&c.from_value),
            to: text(&c.to_value),
            rules: rule_changes(c, live),
            registry: matches!(
                c.kind.as_str(),
                "registry_subscription" | "extension_enable"
            ),
        },
    ))
}

/// A no-script section save the registry refused: the page shows the section as typed, the
/// refused row with its reason.
struct Echo {
    section: &'static str,
    key: &'static str,
    /// The posted form, `<key>:<field>` → what was typed.
    form: HashMap<String, String>,
    /// The row's reason ("Not saved: …").
    why: String,
    /// The page's line ("<label>: Not saved: …").
    page_why: String,
}

/// The scope named by `?scope=` / the form's `scope`: `user` or an existing project's id.
async fn scope_of(
    state: &AppState,
    raw: Option<&str>,
) -> UiResult<(SettingScope, Option<Project>)> {
    match raw.map(str::trim).filter(|s| !s.is_empty() && *s != "user") {
        None => Ok((SettingScope::User, None)),
        Some(id) => {
            let id: ProjectId = id
                .parse()
                .map_err(|_| UiError::NotFound("No such project."))?;
            let p = state
                .store
                .get_project(id)
                .await?
                .ok_or(UiError::NotFound("No such project."))?;
            Ok((SettingScope::Project(p.id), Some(p)))
        }
    }
}

/// Every scope's stored rows from one read: the owner's, and each project's by id.
async fn stored(
    state: &AppState,
) -> UiResult<(Vec<StoredSetting>, HashMap<ProjectId, Vec<StoredSetting>>)> {
    let mut user = Vec::new();
    let mut projects: HashMap<ProjectId, Vec<StoredSetting>> = HashMap::new();
    for (scope, row) in state.store.all_settings().await? {
        match scope {
            SettingScope::User => user.push(row),
            SettingScope::Project(p) => projects.entry(p).or_default().push(row),
        }
    }
    Ok((user, projects))
}

/// What a row needs besides its setting: the projects, and on your defaults which projects
/// override each key.
struct RowContext {
    scope: SettingScope,
    all: Vec<Project>,
    /// Key → the projects that set it, `(name, link)`.
    overridden_in: HashMap<String, Vec<(String, String)>>,
    effective: crate::settings::Effective,
    /// What each host's harnesses reported they can run (the planning-model row).
    reported: Vec<crate::store::HarnessModels>,
    /// The server's local time, for the schedules' "Next run".
    now: time::OffsetDateTime,
    /// The project's standing job names, for a schedule's "Standing job" (none on your
    /// defaults).
    jobs: Vec<String>,
    /// Open config file changes to the layers this scope reads: the workspace repo's, and on
    /// a project its repo's.
    pending: Vec<crate::store::PendingChange>,
    /// The live snapshot of each config file layer, for a pending change's commit.
    live: Vec<crate::store::ConfigSnapshot>,
}

impl RowContext {
    /// `reported`: read what the machines reported, for a page or row showing the
    /// planning-model row.
    async fn load(state: &AppState, scope: SettingScope, reported: bool) -> UiResult<Self> {
        let mut all = state.store.list_projects().await?;
        all.sort_by(|a, b| {
            a.display_name
                .cmp(&b.display_name)
                .then_with(|| a.key.cmp(&b.key))
        });
        let (user, projects) = stored(state).await?;
        let live = state.store.live_config_snapshots().await?;
        let files = config_files::file_layers(&live, project_of(scope));
        let pending = state
            .store
            .open_pending_changes()
            .await?
            .into_iter()
            .filter(|c| {
                subject_of(&c.subject).is_some_and(|(p, _)| p.is_none() || p == project_of(scope))
            })
            .collect();
        let project = project_of(scope);
        let rows = project.map(|p| projects.get(&p).map_or(&[][..], Vec::as_slice));
        let effective = Effective::resolve_layers(&user, rows, &files);
        let effective = settings::with_presets(&*state.store, project, effective).await?;
        let mut overridden_in: HashMap<String, Vec<(String, String)>> = HashMap::new();
        if matches!(scope, SettingScope::User) {
            for p in &all {
                let Some(rows) = projects.get(&p.id) else {
                    continue;
                };
                for r in rows {
                    if crate::settings::spec(&r.key).is_some_and(|s| s.per_project) {
                        overridden_in.entry(r.key.clone()).or_default().push((
                            p.display_name.clone(),
                            format!("/ui/settings?scope={}#setting-{}", p.id, r.key),
                        ));
                    }
                }
            }
        }
        let jobs = match scope {
            SettingScope::User => Vec::new(),
            SettingScope::Project(p) => state
                .store
                .list_standing_jobs(p)
                .await?
                .into_iter()
                .map(|j| j.name)
                .collect(),
        };
        Ok(Self {
            scope,
            all,
            overridden_in,
            effective,
            jobs,
            pending,
            live,
            now: state.clock.local_now(),
            reported: if reported {
                state.store.reported_models().await?
            } else {
                Vec::new()
            },
        })
    }

    /// The row of `key`. `posted` is the form a save or a refused no-script save sent: the
    /// risk-tiers row keeps its "Test a path", and your presets keep their posted order.
    fn view(
        &self,
        key: &str,
        token: &str,
        oob: bool,
        posted: Option<&HashMap<String, String>>,
    ) -> Option<SettingRowView> {
        let e = self.effective.entries.iter().find(|e| e.spec.key == key)?;
        let custom = custom_presets(&self.effective);
        let mut r = row(
            e,
            self.scope,
            &self.all,
            &self.overridden_in,
            self.effective.review_request_as() == "none",
            &custom,
        );
        let test = posted
            .and_then(|f| form_field(f, key, TEST_PATH))
            .unwrap_or_default();
        if matches!(e.spec.kind, Kind::RiskPresets) && r.editable {
            let order: Vec<&str> = (0..)
                .map_while(|i| posted.and_then(|f| form_field(f, key, &format!("p{i}:name"))))
                .collect();
            r.fields = preset_fields(&e.value, &order);
        }
        if matches!(e.spec.kind, Kind::Schedules) && r.editable {
            let order: Vec<&str> = (0..)
                .map_while(|i| posted.and_then(|f| form_field(f, key, &format!("s{i}:name"))))
                .collect();
            r.fields = schedule_fields(&e.value, &order, self.now, &self.jobs);
        }
        if matches!(e.spec.kind, Kind::PlanningModels) {
            r.reported = reported_lines(&self.reported);
        }
        r.pending = self.pending_rows(Some(key));
        if matches!(e.spec.kind, Kind::RiskTiers) {
            r.pending.extend(self.pending_rows(Some("presets")));
        }
        if matches!(e.spec.kind, Kind::RiskTiers) && r.editable {
            r.cover = Some(cover(&e.value, &custom, test));
            if let Some(f) = r.fields.iter_mut().find(|f| f.name == TEST_PATH) {
                f.value = test.to_string();
            }
        }
        Some(SettingRowView {
            r,
            token: token.to_string(),
            oob,
            refresh: false,
            scope: self.scope.db_key(),
        })
    }
}

impl RowContext {
    /// The open changes to `key` (`None`: to the lock list) as rows.
    fn pending_rows(&self, key: Option<&str>) -> Vec<PendingRow> {
        self.pending
            .iter()
            .filter(|c| (c.kind == "lock") == key.is_none())
            .filter_map(|c| pending_row(c, &self.live))
            .filter(|(_, k, _)| key.is_none_or(|key| key == *k))
            .map(|(_, _, r)| r)
            .collect()
    }
}

/// The project of a project scope.
fn project_of(scope: SettingScope) -> Option<ProjectId> {
    match scope {
        SettingScope::User => None,
        SettingScope::Project(p) => Some(p),
    }
}

/// One line per host and harness: `codex on mac: gpt-6.3-astra (default), gpt-6.2-sol`; a
/// Claude Code alias names the model it maps to (`fable = claude-fable-5-2`).
fn reported_lines(reported: &[crate::store::HarnessModels]) -> Vec<String> {
    reported
        .iter()
        .map(|h| {
            let models: Vec<String> = h
                .models
                .iter()
                .map(|m| {
                    let mut t = m.id.clone();
                    if let Some(r) = m.resolved.as_deref().filter(|r| *r != m.id) {
                        t.push_str(&format!(" = {r}"));
                    }
                    if m.is_default {
                        t.push_str(" (default)");
                    }
                    t
                })
                .collect();
            format!("{} on {}: {}", h.harness, h.host, models.join(", "))
        })
        .collect()
}

/// The owner's custom and approved repo-local presets in effect.
fn custom_presets(effective: &Effective) -> Value {
    effective.auto_merge_presets_with_local()
}

pub async fn settings_page(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    Query(q): Query<SettingsQuery>,
) -> UiResult<Response> {
    // An explicit `?scope=` wins (blank or `user`: your defaults); else the bar's project.
    let raw = match q.scope {
        Some(s) => Some(s),
        None => super::nav::scoped_project(&state, &session, None).await?,
    };
    page_with(
        &state,
        &session,
        raw,
        q.q,
        None,
        decided_line(q.decided.as_deref()),
    )
    .await
}

/// The confirmation for `?decided=`; blank for none.
fn decided_line(decided: Option<&str>) -> &'static str {
    match decided {
        Some("approved") => "Change approved: the file's value is in force now.",
        Some("rejected") => "Change rejected: the value in force stays.",
        Some("gone") => {
            "That change was no longer waiting: it was decided already, or a newer file replaced it."
        }
        _ => "",
    }
}

/// The page for the scope `raw` names (see [`scope_of`]), narrowed by the search `q`.
async fn page_with(
    state: &AppState,
    session: &SessionCtx,
    raw: Option<String>,
    q: Option<String>,
    echo: Option<Echo>,
    decided: &'static str,
) -> UiResult<Response> {
    let q = SettingsQuery {
        scope: None,
        q,
        decided: None,
    };
    let (scope, project) = scope_of(state, raw.as_deref()).await?;
    let ctx = RowContext::load(state, scope, true).await?;
    let needle = q.q.as_deref().unwrap_or_default().trim().to_lowercase();
    let mut sections: Vec<Section> = SECTIONS
        .iter()
        .map(|(id, title)| Section {
            id,
            anchor: format!("section-{id}"),
            title,
            rows: Vec::new(),
        })
        .collect();
    let mut total = 0;
    for e in &ctx.effective.entries {
        total += 1;
        // A refused no-script save keeps the path being tested and the presets' order, too.
        let mut view = ctx
            .view(
                e.spec.key,
                &session.csrf,
                false,
                echo.as_ref().map(|e| &e.form),
            )
            .ok_or_else(|| UiError::Internal("setting vanished".into()))?;
        if let Some(echo) = &echo
            && section_of(e.spec.key) == echo.section
        {
            echo_fields(&mut view.r.fields, e.spec.key, e.spec.kind, &echo.form);
            if e.spec.key == echo.key {
                view.r.error = Some(echo.why.clone());
            }
        }
        if !needle.is_empty() && !view.r.search.contains(&needle) {
            continue;
        }
        let at = section_of(e.spec.key);
        if let Some(s) = sections.iter_mut().find(|s| s.id == at) {
            s.rows.push(view);
        }
    }
    let scope_line = match &project {
        None => {
            let n = ctx.overridden_in.len();
            format!(
                "Your defaults: projects inherit these unless they override them. {}",
                match n {
                    0 => "No project overrides any of them.".to_string(),
                    1 => "1 setting is overridden in a project; its row names where.".to_string(),
                    n => format!("{n} settings are overridden in a project; each row names where."),
                }
            )
        }
        Some(p) => {
            let n = ctx
                .effective
                .entries
                .iter()
                .filter(|e| e.project.is_some())
                .count();
            format!(
                "Overrides for {}: {n} set here, the rest inherited from your defaults.",
                p.display_name
            )
        }
    };
    let mut file_errors: Vec<FileError> = state
        .store
        .refused_config_snapshots()
        .await?
        .iter()
        .filter_map(|f| file_error(f, &ctx.live))
        .filter(|(p, _)| p.is_none_or(|p| Some(p) == project_of(scope)))
        .map(|(_, e)| e)
        .collect();
    if let Some(project) = project_of(scope) {
        let message = state.store.project_config_sync_error(project).await?;
        let last_good = ctx
            .live
            .iter()
            .filter(|snapshot| {
                snapshot.project_id == Some(project.as_uuid())
                    && snapshot.path == crate::settings::ConfigFile::Repo.path()
            })
            .max_by_key(|snapshot| snapshot.created_at);
        if let Some((message, last_good)) = message.zip(last_good) {
            file_errors.push(FileError {
                head: "The project repository is currently unreadable:".into(),
                reasons: vec![format!(
                    "Axle cannot currently read this repository. Check GitHub App access to this repository. {message}"
                )],
                in_use: format!(
                    "The last good project config, @ {}, is still in use until the repository can be read again.",
                    short(&last_good.commit_sha)
                ),
            });
        }
    }
    let lock_pending = ctx.pending_rows(None);
    let registry_pending = ctx
        .pending
        .iter()
        .filter_map(|c| pending_row(c, &ctx.live))
        .filter(|(_, _, r)| r.registry)
        .map(|(_, _, r)| r)
        .collect();
    let refused = echo.is_some();
    let mut res = html(&SettingsPage {
        file_errors,
        lock_pending,
        registry_pending,
        decided,
        error: echo.map(|e| (e.page_why, format!("setting-{}", e.key))),
        shell: Shell::load(state, session, Nav::Settings).await?,
        moved_anchor: super::github_credentials::ANCHOR,
        scope: scope.db_key(),
        project: project.map(|p| (p.id.to_string(), p.display_name)),
        scope_line,
        sections,
        total,
        instance_admin: state.instance_admin,
        q: q.q.unwrap_or_default().trim().to_string(),
    })?;
    if refused {
        *res.status_mut() = axum::http::StatusCode::UNPROCESSABLE_ENTITY;
    }
    Ok(res)
}

/// The words for option `value` of setting `key` (a structured setting's part is
/// `<key>.<field>`, such as `ui.default_view.layout`). Keyed by both, so one word can mean
/// different things in two settings (`none` is "nobody posts" in `review.request_as` but
/// "nothing clears the pane" in `handoff.driver`); an option without its own words is the
/// value, capitalised.
pub(crate) fn label_of(key: &str, value: &str) -> String {
    let words = match (key, value) {
        ("needs_you.question_stale_days", "never") => "Never",
        ("needs_you.question_stale_days", "3") => "3 days",
        ("needs_you.question_stale_days", "5") => "5 days",
        ("needs_you.question_stale_days", "7") => "7 days",
        ("needs_you.question_stale_days", "14") => "14 days",
        ("ui.default_view.page", "needs-you") => "Needs you (Overview)",
        ("ui.default_view.page", "tasks") => "Tasks (History)",
        ("ui.default_view.layout", "full") => "Full cards",
        ("ui.default_view.layout", "compact") => "Compact cards",
        ("ui.usage_display.show", "both") => "Tokens and cost",
        ("ui.usage_display.show", "cost") => "Cost only",
        ("ui.usage_display.show", "tokens") => "Tokens only",
        ("ui.theme", "system") => "Follow the system",
        ("ui.board_delivery_layout", "single") => "One Shipping column",
        ("ui.board_delivery_layout", "stages") => "A column per stage",
        ("work.schedules.repeat", "daily") => "Every day",
        ("work.schedules.repeat", "weekly") => "Every week",
        ("work.schedules.repeat", "monthly") => "Every month",
        ("work.schedules.repeat", "cron") => "Advanced: cron expression",
        ("work.schedules.weekday", "mon") => "Monday",
        ("work.schedules.weekday", "tue") => "Tuesday",
        ("work.schedules.weekday", "wed") => "Wednesday",
        ("work.schedules.weekday", "thu") => "Thursday",
        ("work.schedules.weekday", "fri") => "Friday",
        ("work.schedules.weekday", "sat") => "Saturday",
        ("work.schedules.weekday", "sun") => "Sunday",
        ("work.schedules.if_open", "skip") => "Skip this run",
        ("work.schedules.if_open", "stack") => "Create another task",
        ("work.autonomy", "resume") => "Resume held tasks",
        ("work.autonomy", "pickup") => "Resume and pick up",
        ("work.autonomy", "chain") => "Resume, pick up and chain",
        ("work.plan_auto_approve", "off") => "Off: I approve every plan",
        ("work.plan_auto_approve", "immediate") => "Immediately, no veto window",
        ("work.plan_auto_approve", "5m") => "After 5 minutes unless I stop it",
        ("work.plan_auto_approve", "15m") => "After 15 minutes unless I stop it",
        ("work.plan_auto_approve", "1h") => "After 1 hour unless I stop it",
        ("work.claim_over_limit", "warn") => "Warn: claim it and say so",
        ("work.claim_over_limit", "refuse") => "Refuse: claim nothing",
        ("handoff.driver", "herdr") => "herdr",
        ("handoff.driver", "tmux") => "tmux (unverified)",
        ("handoff.driver", "none") => "Nothing: I type /clear",
        ("review.local_reviewer", "auto") => "Auto: the other vendor first",
        ("review.source", "github") => "GitHub: the reviewer account only",
        ("review.source", "local") => "Local: a review job for every head",
        ("review.source", "either") => "Either: GitHub first, then a review job",
        ("guardrails.enforce", "off") => "Off: record results only",
        ("guardrails.enforce", "warn") => "Warn: complete and note it",
        ("guardrails.enforce", "block") => "Block: refuse task_complete",
        ("review.request_as" | "delivery.write_credential", "app") => "GitHub App",
        ("review.request_as" | "delivery.write_credential", "pat") => "Your own token (PAT)",
        ("review.request_as", "none") => "Nobody: don't request reviews",
        ("delivery.auto_merge", "shadow") => "Shadow: record what it would merge",
        ("delivery.auto_merge", "on") => "On: merge when every gate passes",
        ("delivery.auto_restack", "shadow") => "Shadow: record what it would restack",
        ("delivery.auto_restack", "on") => "On: restack when it applies cleanly",
        ("delivery.auto_merge_tiers.default", "low") => "Low risk",
        ("delivery.pr_labels.mode", "shadow") => "Shadow: record the labels it would apply",
        ("delivery.pr_labels.mode", "live") => {
            "Live: create and reconcile labels (needs Issues: write)"
        }
        ("delivery.auto_merge_tiers.default", "high") => "High risk",
        _ => {
            let mut c = value.chars();
            return c
                .next()
                .map(|f| f.to_uppercase().collect::<String>() + c.as_str())
                .unwrap_or_default();
        }
    };
    words.to_string()
}

/// The options of `key` (see `label_of`), `selected` marked.
fn choices(key: &str, options: &[&str], selected: Option<&str>) -> Vec<Choice> {
    options
        .iter()
        .map(|o| Choice {
            value: (*o).to_string(),
            label: label_of(key, o),
            selected: selected == Some(*o),
            group: "",
            hint: String::new(),
        })
        .collect()
}

fn select(name: &str, label: &'static str, options: Vec<Choice>) -> Field {
    Field {
        name: name.into(),
        label,
        control: "select",
        options,
        ..Field::default()
    }
}

/// A one-line `text` field.
fn text_field(name: &str, label: &'static str, value: &str, placeholder: &'static str) -> Field {
    Field {
        name: name.into(),
        label,
        control: "text",
        value: value.to_string(),
        placeholder,
        ..Field::default()
    }
}

/// A `lines` field (the Settings list editor) holding the strings of `list`, one per line.
fn lines_field(name: &str, label: &'static str, placeholder: &'static str, list: &Value) -> Field {
    let value = list
        .as_array()
        .map(|globs| {
            globs
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default();
    Field {
        name: name.into(),
        label,
        control: "lines",
        rows: lines_rows(&value),
        value,
        placeholder,
        ..Field::default()
    }
}

fn str_at<'a>(v: &'a Value, name: &str) -> Option<&'a str> {
    v.get(name).and_then(Value::as_str)
}

/// `ranges` as the text field shows them: `22:00-07:00, 12:00-13:00`.
fn ranges_text(v: &Value) -> String {
    v.get("ranges")
        .and_then(Value::as_array)
        .map(|rs| {
            rs.iter()
                .filter_map(|r| Some(format!("{}-{}", str_at(r, "start")?, str_at(r, "end")?)))
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default()
}

fn project_name(all: &[Project], key: &str) -> String {
    all.iter()
        .find(|p| p.key == key)
        .map(|p| p.display_name.clone())
        .unwrap_or_else(|| format!("{key} (no such project now: lands on all projects)"))
}

/// The value in words.
pub(super) fn value_text(e: &EffectiveSetting, all: &[Project]) -> String {
    let v = &e.value;
    match e.spec.kind {
        Kind::Bool => if v.as_bool() == Some(true) {
            "On"
        } else {
            "Off"
        }
        .into(),
        Kind::Int { .. } => match (e.spec.key, v.as_i64()) {
            ("done.auto_ack_days", Some(0)) => "Off (never auto-ack)".into(),
            ("done.auto_ack_days", Some(n)) => format!("{n} day{}", if n == 1 { "" } else { "s" }),
            ("ui.board_column_cap", Some(n)) => format!("{n} cards"),
            (
                "work.stall_minutes"
                | "work.autonomy_idle_minutes"
                | "work.followup_owner_grace"
                | "review.first_round_wait",
                Some(n),
            ) => {
                format!("{n} minutes")
            }
            ("needs_you.escalate_after_hours", Some(0)) => "At once".into(),
            ("needs_you.conflict_after_hours", Some(0)) => "Off (never shown)".into(),
            ("work.stall_release_hours", Some(0)) => "Off (never release)".into(),
            (
                "needs_you.conflict_after_hours"
                | "needs_you.escalate_after_hours"
                | "work.stall_release_hours",
                Some(n),
            ) => {
                format!("{n} hour{}", if n == 1 { "" } else { "s" })
            }
            ("review.local_rounds", Some(n)) => {
                format!("{n} round{}", if n == 1 { "" } else { "s" })
            }
            ("handoff.context_percent", Some(n)) => format!("{n}% context"),
            ("delivery.github_budget_percent", Some(n)) => {
                format!("{n}% of each GitHub credential's rate budget")
            }
            ("work.fruitless_release_limit", Some(0)) => "Off (never park)".into(),
            ("work.fruitless_release_limit", Some(n)) => {
                format!("{n} release{}", if n == 1 { "" } else { "s" })
            }
            ("work.autonomy_max_nudges", Some(n)) => {
                format!("{n} nudge{}", if n == 1 { "" } else { "s" })
            }
            ("work.autonomy_limit_percent", Some(n)) => {
                format!("{n}% of a 5-hour or weekly limit")
            }
            ("work.autonomy_daily_budget", Some(n)) => format!("${n} a day, API-key sessions"),
            ("work.autonomy_daily_budget_all", Some(0)) => "none".into(),
            ("work.autonomy_daily_budget_all", Some(n)) => {
                format!("${n} a day, all projects' API-key sessions")
            }
            (_, Some(n)) => n.to_string(),
            _ => v.to_string(),
        },
        Kind::Float { .. } => v.to_string(),
        Kind::Choice(_) => label_of(e.spec.key, v.as_str().unwrap_or_default()),
        Kind::DefaultView => {
            let project = match str_at(v, "project") {
                Some("all") | None => "all projects".to_string(),
                Some(key) => project_name(all, key),
            };
            format!(
                "{} · {} · {}",
                label_of("ui.default_view.page", str_at(v, "page").unwrap_or("board")),
                label_of(
                    "ui.default_view.layout",
                    str_at(v, "layout").unwrap_or("full")
                ),
                project
            )
        }
        Kind::UsageDisplay => format!(
            "{} · {}",
            label_of("ui.usage_display.show", str_at(v, "show").unwrap_or("both")),
            str_at(v, "currency").unwrap_or("USD")
        ),
        Kind::QuietHours => {
            let ranges = ranges_text(v);
            if ranges.is_empty() {
                "None".into()
            } else if v.get("human_mail_only").and_then(Value::as_bool) == Some(true) {
                format!("{ranges} · your mail still wakes agents")
            } else {
                format!("{ranges} · no wake-ups at all")
            }
        }
        Kind::Text { .. } | Kind::Login | Kind::Environment => {
            v.as_str().unwrap_or_default().to_string()
        }
        Kind::NodeName => match v.as_str().unwrap_or_default() {
            "" => "Any node".into(),
            n => n.to_string(),
        },
        Kind::TagPattern => match v.as_str().unwrap_or_default() {
            "" => "Every tag".into(),
            n => n.to_string(),
        },
        Kind::Labels | Kind::Globs | Kind::Stages => match labels_text(v) {
            t if t.is_empty() => "None".into(),
            t => t,
        },
        Kind::Instructions => match v.as_str().map(str::trim).unwrap_or_default() {
            "" => "None".into(),
            t => format!(
                "{} · {} of {} bytes",
                t.lines()
                    .next()
                    .unwrap_or_default()
                    .chars()
                    .take(80)
                    .collect::<String>(),
                t.len(),
                crate::service::context::MAX_LAYER
            ),
        },
        Kind::EngineRules => {
            let pairs = engine_rules_text(v);
            if pairs.is_empty() {
                "Built-in rules on the engine; embedder rules in shadow".into()
            } else {
                pairs
            }
        }
        Kind::RiskTiers => {
            let globs = |name: &str| {
                let n = v.get(name).and_then(Value::as_array).map_or(0, Vec::len);
                format!("{n} {name}-risk glob{}", if n == 1 { "" } else { "s" })
            };
            let presets = presets_text(v);
            let default = str_at(v, "default").unwrap_or("high");
            if presets.is_empty() {
                format!(
                    "{} · {} · other paths {default}",
                    globs("high"),
                    globs("low")
                )
            } else {
                // The presets' defaults count too (the strictest wins), so this layer's
                // default is not the whole answer.
                format!(
                    "presets {presets} · plus {} · {} · own default {default}, the strictest \
                     default applies",
                    globs("high"),
                    globs("low")
                )
            }
        }
        Kind::RiskPresets => match v.as_object().map_or(0, |o| o.len()) {
            0 => "None".into(),
            1 => "1 preset".into(),
            n => format!("{n} presets"),
        },
        Kind::Schedules => match v.as_object().map_or(0, |o| o.len()) {
            0 => "None".into(),
            1 => "1 schedule".into(),
            n => format!("{n} schedules"),
        },
        Kind::Triggers => match v.as_object().map_or(0, |o| o.len()) {
            0 => "None".into(),
            1 => "1 trigger".into(),
            n => format!("{n} triggers"),
        },
        Kind::ChecklistItems => match v.as_array().map_or(0, |a| a.len()) {
            0 => "None".into(),
            1 => "1 item".into(),
            n => format!("{n} items"),
        },
        Kind::LabelPolicy => {
            let mode = str_at(v, "mode").unwrap_or("shadow");
            let names = v
                .get("names")
                .and_then(Value::as_object)
                .map_or(0, |o| o.len());
            let mode = if mode == "live" { "Live" } else { "Shadow" };
            match names {
                0 => format!("{mode} · default label names"),
                1 => format!("{mode} · 1 label renamed"),
                n => format!("{mode} · {n} labels renamed"),
            }
        }
        Kind::PlanningModels => match v.as_object().filter(|o| !o.is_empty()) {
            None => "Best model for every harness".into(),
            Some(o) => o
                .iter()
                .map(|(h, m)| format!("{h}: {}", m.as_str().unwrap_or_default()))
                .collect::<Vec<_>>()
                .join(" · "),
        },
    }
}

/// The presets a `delivery.auto_merge_tiers` value names.
fn preset_names(v: &Value) -> Vec<&str> {
    v.get("presets")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default()
}

/// The presets a `delivery.auto_merge_tiers` value names, comma-separated.
fn presets_text(v: &Value) -> String {
    preset_names(v).join(", ")
}

/// The presets picker's options: the built-in ones, then `custom:<name>` from `custom`
/// (`delivery.auto_merge_presets`), each with its description; `selected` marked. A
/// selected name that names no preset stays, selected and labelled "(unknown)", so a save
/// never drops it unseen.
fn preset_choices(selected: &[&str], custom: &Value) -> Vec<Choice> {
    use crate::delivery::engine::tier_presets::{CUSTOM_PREFIX, builtin};
    let choice = |value: String, label: String, group, hint: &str| Choice {
        selected: selected.contains(&value.as_str()),
        value,
        label,
        group,
        hint: hint.to_string(),
    };
    let mut out: Vec<Choice> = builtin()
        .iter()
        .map(|p| {
            let hint = format!(
                "{} · {} high, {} low",
                p.description,
                p.high.len(),
                p.low.len()
            );
            choice(p.key.clone(), p.key.clone(), "Built-in", &hint)
        })
        .collect();
    if let Some(mine) = custom.as_object() {
        out.extend(mine.iter().map(|(name, p)| {
            let (key, group) = if name.starts_with("local.") {
                (name.clone(), "Repo presets")
            } else {
                (format!("{CUSTOM_PREFIX}{name}"), "Your presets")
            };
            let hint = p["description"].as_str().unwrap_or_default();
            choice(key.clone(), key, group, hint)
        }));
    }
    unknown_presets(&mut out, selected.iter().copied());
    out
}

/// Adds each of `names` that is not among `options` as a selected "(unknown)" option.
fn unknown_presets<'a>(options: &mut Vec<Choice>, names: impl IntoIterator<Item = &'a str>) {
    for name in names {
        if !options.iter().any(|o| o.value == name) {
            options.push(Choice {
                value: name.to_string(),
                label: format!("{name} (unknown)"),
                selected: true,
                group: "",
                hint: "No such preset now: every path is high risk until you remove it."
                    .to_string(),
            });
        }
    }
}

/// `delivery.engine_rules` as `rule=owner` pairs, in rule order.
fn engine_rules_text(v: &Value) -> String {
    v.as_object()
        .map(|o| {
            o.iter()
                .map(|(k, v)| format!("{k}={}", v.as_str().unwrap_or_default()))
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default()
}

/// The form controls for `e`, filled with its effective value; `custom` is
/// `delivery.auto_merge_presets` in effect (the presets picker offers them).
fn fields(e: &EffectiveSetting, all: &[Project], custom: &Value) -> Vec<Field> {
    let v = &e.value;
    match e.spec.kind {
        Kind::Bool => vec![select(
            "value",
            "Value",
            vec![
                Choice {
                    value: "true".into(),
                    label: "On".into(),
                    selected: v.as_bool() == Some(true),
                    group: "",
                    hint: String::new(),
                },
                Choice {
                    value: "false".into(),
                    label: "Off".into(),
                    selected: v.as_bool() != Some(true),
                    group: "",
                    hint: String::new(),
                },
            ],
        )],
        Kind::Int { min, max } => vec![Field {
            name: "value".into(),
            label: "Value",
            control: "number",
            options: vec![],
            value: v.as_i64().map(|n| n.to_string()).unwrap_or_default(),
            min,
            max,
            checked: false,
            placeholder: "",
            rows: 0,
            ..Field::default()
        }],
        Kind::Float { min, max } => vec![Field {
            name: "value".into(),
            label: "Value",
            control: "number",
            value: v.as_f64().map(|n| n.to_string()).unwrap_or_default(),
            min: min as i64,
            max: max as i64,
            step: "0.01",
            ..Field::default()
        }],
        Kind::Choice(options) => vec![select(
            "value",
            "Value",
            choices(e.spec.key, options, v.as_str()),
        )],
        Kind::DefaultView => {
            let current = str_at(v, "project").unwrap_or("all");
            let mut projects = vec![Choice {
                value: "all".into(),
                label: "All projects".into(),
                selected: current == "all",
                group: "",
                hint: String::new(),
            }];
            // Hidden and no-longer-visible projects stay out, unless one is chosen.
            projects.extend(
                all.iter()
                    .filter(|p| p.listed() || p.key == current)
                    .map(|p| Choice {
                        value: p.key.clone(),
                        label: p.display_name.clone(),
                        selected: p.key == current,
                        group: "",
                        hint: String::new(),
                    }),
            );
            if current != "all" && !all.iter().any(|p| p.key == current) {
                projects.push(Choice {
                    value: current.to_string(),
                    label: format!("{current} (no such project now)"),
                    selected: true,
                    group: "",
                    hint: String::new(),
                });
            }
            vec![
                select(
                    "page",
                    "Page",
                    choices("ui.default_view.page", PAGES, str_at(v, "page")),
                ),
                select(
                    "layout",
                    "Layout",
                    choices("ui.default_view.layout", LAYOUTS, str_at(v, "layout")),
                ),
                select("project", "Project", projects),
            ]
        }
        Kind::UsageDisplay => vec![
            select(
                "show",
                "Show",
                choices("ui.usage_display.show", USAGE_SHOW, str_at(v, "show")),
            ),
            select(
                "currency",
                "Currency",
                choices(
                    "ui.usage_display.currency",
                    CURRENCIES,
                    str_at(v, "currency"),
                ),
            ),
        ],
        Kind::QuietHours => vec![
            Field {
                name: "ranges".into(),
                label: "Ranges (local time)",
                control: "text",
                options: vec![],
                value: ranges_text(v),
                min: 0,
                max: 0,
                checked: false,
                placeholder: "22:00-07:00, 12:00-13:00",
                rows: 0,
                ..Field::default()
            },
            Field {
                name: "human_mail_only".into(),
                label: "Still wake agents for your own mail",
                control: "check",
                options: vec![],
                value: "on".into(),
                min: 0,
                max: 0,
                checked: v.get("human_mail_only").and_then(Value::as_bool) == Some(true),
                placeholder: "",
                rows: 0,
                ..Field::default()
            },
        ],
        // Free text may hold line breaks, which a one-line input would drop on save.
        Kind::Text { .. } | Kind::Login => vec![Field {
            name: "value".into(),
            label: "Value",
            control: if matches!(e.spec.kind, Kind::Text { .. }) {
                "textarea"
            } else {
                "text"
            },
            options: vec![],
            value: v.as_str().unwrap_or_default().to_string(),
            min: 0,
            max: 0,
            checked: false,
            placeholder: match e.spec.kind {
                Kind::Login => "chatgpt-codex-connector[bot]",
                _ => "@codex review",
            },
            rows: 0,
            ..Field::default()
        }],
        Kind::NodeName | Kind::TagPattern | Kind::Environment => vec![Field {
            name: "value".into(),
            label: "Value",
            control: "text",
            value: v.as_str().unwrap_or_default().to_string(),
            placeholder: match e.spec.kind {
                Kind::TagPattern => "v*",
                Kind::Environment => "production",
                _ => "macmini",
            },
            ..Field::default()
        }],
        Kind::Stages => vec![lines_field("value", "Stages, one per line", "merged", v)],
        Kind::Labels => vec![Field {
            words: true,
            ..lines_field("value", "Labels, one per line", "arm64", v)
        }],
        Kind::Globs => vec![lines_field("value", "Globs, one per line", "docs/**", v)],
        Kind::Instructions => vec![Field {
            name: "value".into(),
            label: "Value",
            control: "textarea",
            value: v.as_str().unwrap_or_default().to_string(),
            placeholder: "Markdown every agent session should read",
            rows: 10,
            ..Field::default()
        }],
        Kind::EngineRules => vec![Field {
            name: "rules".into(),
            label: "Embedder rules (rule=shadow or engine)",
            control: "text",
            options: vec![],
            value: engine_rules_text(v),
            min: 0,
            max: 0,
            checked: false,
            placeholder: "ci_note=engine, findings_note=engine",
            rows: 0,
            ..Field::default()
        }],
        Kind::RiskTiers => vec![
            select(
                "default",
                "Default for unmatched paths",
                choices(
                    "delivery.auto_merge_tiers.default",
                    RISK_TIERS_LOW_FIRST,
                    str_at(v, "default"),
                ),
            ),
            Field {
                name: "presets".into(),
                label: "Presets",
                control: "picker-multi",
                options: preset_choices(&preset_names(v), custom),
                placeholder: "Add presets",
                ..Field::default()
            },
            lines_field(
                "high",
                "High-risk paths, one glob per line",
                "src/store/**",
                &v["high"],
            ),
            lines_field(
                "low",
                "Low-risk paths, one glob per line",
                "docs/**",
                &v["low"],
            ),
            // Never saved: the live preview answers which tier this path takes.
            text_field(TEST_PATH, "Test a path", "", "src/store/tasks.rs"),
        ],
        // One group per preset, then an empty one: naming it adds a preset, clearing a
        // preset's name removes it.
        Kind::RiskPresets => preset_fields(v, &[]),
        // One group per schedule, then an empty one, as for presets; `RowContext::view`
        // builds them, since their "Next run" needs the clock.
        Kind::Schedules => Vec::new(),
        Kind::ChecklistItems => vec![Field {
            name: "value".into(),
            label: "Items (JSON)",
            control: "textarea",
            value: serde_json::to_string_pretty(v).unwrap_or_default(),
            placeholder: r#"[{"id": "qa", "text": "QA signed off", "reset_on_push": true}]"#,
            rows: 8,
            ..Field::default()
        }],
        Kind::Triggers => vec![Field {
            name: "value".into(),
            label: "Rules (JSON)",
            control: "textarea",
            value: serde_json::to_string_pretty(v).unwrap_or_default(),
            placeholder: r#"{"bugs": {"on": "webhook", "title": "Bug report", "key": "/issue/id"}}"#,
            rows: 12,
            ..Field::default()
        }],
        Kind::LabelPolicy => {
            let names = v
                .get("names")
                .and_then(Value::as_object)
                .map(|o| {
                    o.iter()
                        .map(|(k, n)| format!("{k} = {}", n.as_str().unwrap_or_default()))
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .unwrap_or_default();
            vec![
                select(
                    "mode",
                    "Mode",
                    choices(
                        "delivery.pr_labels.mode",
                        &["shadow", "live"],
                        str_at(v, "mode"),
                    ),
                ),
                Field {
                    name: "names".into(),
                    label: "Label names, one key = Name per line",
                    control: "lines",
                    // The keys the live check accepts (static/settings.js).
                    options: crate::settings::PR_LABEL_KEYS
                        .iter()
                        .map(|k| Choice {
                            value: (*k).to_string(),
                            label: (*k).to_string(),
                            selected: false,
                            group: "",
                            hint: String::new(),
                        })
                        .collect(),
                    rows: lines_rows(&names),
                    value: names,
                    placeholder: "feature = type: feature",
                    ..Field::default()
                },
            ]
        }
        Kind::PlanningModels => {
            let models = v
                .as_object()
                .map(|o| {
                    o.iter()
                        .map(|(h, m)| format!("{h} = {}", m.as_str().unwrap_or_default()))
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .unwrap_or_default();
            vec![Field {
                name: "models".into(),
                label: "Models, one harness = model per line",
                control: "lines",
                // The harnesses the live check accepts (static/settings.js).
                options: crate::install::Harness::ALL
                    .iter()
                    .map(|h| Choice {
                        value: h.name().to_string(),
                        label: h.name().to_string(),
                        selected: false,
                        group: "",
                        hint: String::new(),
                    })
                    .collect(),
                rows: lines_rows(&models),
                value: models,
                placeholder: "claude-code = fable",
                ..Field::default()
            }]
        }
    }
}

/// The groups of your presets: one per preset, then an empty one (naming it adds a preset,
/// clearing a preset's name removes it). `order` names presets to put first, in that order:
/// an in-place save re-renders them in the order they were posted, so a group keeps its
/// index (and its field ids) while the stored map sorts by name.
fn preset_fields(v: &Value, order: &[&str]) -> Vec<Field> {
    let empty = json!({});
    let all = v.as_object();
    let posted = order.iter().filter_map(|n| Some((*n, all?.get(*n)?)));
    let rest = all
        .into_iter()
        .flatten()
        .filter(|(n, _)| !order.contains(&n.as_str()))
        .map(|(n, p)| (n.as_str(), p));
    let mut seen: Vec<&str> = vec![];
    posted
        .chain(rest)
        .filter(|(n, _)| {
            let new = !seen.contains(n);
            seen.push(n);
            new
        })
        .chain([("", &empty)])
        .enumerate()
        .flat_map(|(i, (name, p))| {
            let at = |field: &str| format!("p{i}:{field}");
            let mut group = vec![
                text_field(&at("name"), "Name", name, "mine"),
                text_field(
                    &at("description"),
                    "Description",
                    str_at(p, "description").unwrap_or_default(),
                    "",
                ),
                select(
                    &at("default"),
                    "Default for unmatched paths",
                    choices(
                        "delivery.auto_merge_tiers.default",
                        RISK_TIERS_LOW_FIRST,
                        Some(str_at(p, "default").unwrap_or("high")),
                    ),
                ),
                lines_field(
                    &at("high"),
                    "High-risk paths, one glob per line",
                    "src/store/**",
                    &p["high"],
                ),
                lines_field(
                    &at("low"),
                    "Low-risk paths, one glob per line",
                    "docs/**",
                    &p["low"],
                ),
            ];
            group[0].group = if name.is_empty() {
                "New preset: name it to add it".into()
            } else {
                format!("Preset {name}: clear its name to remove it")
            };
            if let Some(last) = group.last_mut() {
                last.group_end = true;
            }
            group
        })
        .collect()
}

/// `work.schedules` as one group per schedule, posted ones first in `order`, then an empty
/// group: naming it adds a schedule, clearing a name removes it. Each group's "Next run" is
/// from `now`, the server's local time. `jobs` are the project's standing jobs; with none
/// the group has no "Standing job".
fn schedule_fields(
    v: &Value,
    order: &[&str],
    now: time::OffsetDateTime,
    jobs: &[String],
) -> Vec<Field> {
    let empty = json!({});
    let all = v.as_object();
    let posted = order.iter().filter_map(|n| Some((*n, all?.get(*n)?)));
    let rest = all
        .into_iter()
        .flatten()
        .filter(|(n, _)| !order.contains(&n.as_str()))
        .map(|(n, s)| (n.as_str(), s));
    let priorities = crate::domain::Priority::ALL.map(|p| p.as_str());
    posted
        .chain(rest)
        .chain([("", &empty)])
        .enumerate()
        .flat_map(|(i, (name, s))| {
            let at = |field: &str| format!("s{i}:{field}");
            let str_of = |f: &str| str_at(s, f).unwrap_or_default();
            let when = str_of("when");
            let (repeat, weekday, day, clock, cron) = when_parts(when);
            let (next, bad) = next_run(if when.is_empty() { "daily 09:00" } else { when }, now);
            let mut group = vec![
                text_field(&at("name"), "Name", name, "triage"),
                text_field(
                    &at("title"),
                    "Task title",
                    str_of("title"),
                    "Triage new issues",
                ),
                select(
                    &at("repeat"),
                    "Repeats",
                    choices("work.schedules.repeat", SCHEDULE_REPEATS, Some(repeat)),
                ),
                Field {
                    show_for: "weekly",
                    ..select(
                        &at("weekday"),
                        "On",
                        choices("work.schedules.weekday", SCHEDULE_WEEKDAYS, Some(&weekday)),
                    )
                },
                Field {
                    name: at("day"),
                    label: "Day of the month (1 to 28)",
                    control: "number",
                    value: day,
                    min: 1,
                    max: 28,
                    show_for: "monthly",
                    ..Field::default()
                },
                Field {
                    name: at("time"),
                    label: "At (server time)",
                    control: "time",
                    value: clock,
                    show_for: "daily weekly monthly",
                    ..Field::default()
                },
                Field {
                    show_for: "cron",
                    ..text_field(
                        &at("cron"),
                        "Cron expression (minute hour day-of-month month day-of-week)",
                        &cron,
                        "0 9 * * mon-fri",
                    )
                },
                Field {
                    name: at("next"),
                    label: "Next run",
                    control: "note",
                    value: next,
                    bad,
                    ..Field::default()
                },
                Field {
                    name: at("body"),
                    label: "Task body",
                    control: "textarea",
                    value: str_of("body").to_string(),
                    rows: 3,
                    ..Field::default()
                },
                select(
                    &at("if_open"),
                    "While the last one is open",
                    choices(
                        "work.schedules.if_open",
                        crate::settings::SCHEDULE_IF_OPEN,
                        Some(str_at(s, "if_open").unwrap_or("skip")),
                    ),
                ),
                select(
                    &at("priority"),
                    "Priority",
                    choices(
                        "work.schedules.priority",
                        &priorities,
                        Some(str_at(s, "priority").unwrap_or("normal")),
                    ),
                ),
                Field {
                    name: at("start_now"),
                    label: "Start it at once (route it to an agent)",
                    control: "check",
                    value: "on".into(),
                    checked: s.get("start_now").and_then(Value::as_bool) == Some(true),
                    ..Field::default()
                },
            ];
            // A named job that was since deleted is not offered: saving the form drops it,
            // as the ticker already ignores it.
            if !jobs.is_empty() {
                let job = str_of("job");
                let options = std::iter::once("")
                    .chain(jobs.iter().map(String::as_str))
                    .map(|j| Choice {
                        value: j.to_string(),
                        label: if j.is_empty() {
                            "None".into()
                        } else {
                            j.to_string()
                        },
                        selected: j == job,
                        group: "",
                        hint: String::new(),
                    })
                    .collect();
                group.push(select(&at("job"), "Standing job", options));
            }
            group[0].group = if name.is_empty() {
                "New schedule: name it to add it".into()
            } else {
                format!("Schedule {name}: clear its name to remove it")
            };
            if let Some(last) = group.last_mut() {
                last.group_end = true;
            }
            group
        })
        .collect()
}

/// The schedule form's "Repeats" choices: the presets, or `cron` for the advanced field.
const SCHEDULE_REPEATS: &[&str] = &["daily", "weekly", "monthly", "cron"];
const SCHEDULE_WEEKDAYS: &[&str] = &["mon", "tue", "wed", "thu", "fri", "sat", "sun"];

/// A stored `when` as the form's parts: `(repeat, weekday, day of month, HH:MM, cron)`. A
/// new schedule starts as `daily 09:00`; anything but a preset is a cron expression. A
/// preset's cron field holds the same slots, so switching to cron starts from them.
fn when_parts(when: &str) -> (&'static str, String, String, String, String) {
    let words: Vec<&str> = when.split_whitespace().collect();
    let first = words.first().map(|w| w.to_ascii_lowercase());
    let (repeat, weekday, day, at) = match (first.as_deref(), &words[..]) {
        (None, _) => ("daily", "mon".to_string(), "1", "09:00"),
        (Some("daily"), [_, at]) => ("daily", "mon".into(), "1", *at),
        (Some("weekly"), [_, d, at]) => {
            let d: String = d.to_ascii_lowercase().chars().take(3).collect();
            ("weekly", d, "1", *at)
        }
        (Some("monthly"), [_, d, at]) => ("monthly", "mon".into(), *d, *at),
        _ => ("cron", "mon".into(), "1", "09:00"),
    };
    match parse_clock(at).filter(|_| repeat != "cron") {
        Some(m) => {
            let (h, m) = (m / 60, m % 60);
            let cron = match repeat {
                "weekly" => format!("{m} {h} * * {weekday}"),
                "monthly" => format!("{m} {h} {day} * *"),
                _ => format!("{m} {h} * * *"),
            };
            (repeat, weekday, day.into(), format!("{h:02}:{m:02}"), cron)
        }
        None => (
            "cron",
            weekday,
            day.into(),
            "09:00".into(),
            when.to_string(),
        ),
    }
}

/// Group `i`'s `when` as the form posted it: a preset from its parts, the cron field, or
/// (a client without the parts) `s<i>:when` itself.
fn posted_when(form: &HashMap<String, String>, key: &str, i: usize) -> String {
    let get = |f: &str| form_field(form, key, &format!("s{i}:{f}")).unwrap_or_default();
    match get("repeat") {
        "daily" => format!("daily {}", get("time")),
        "weekly" => format!("weekly {} {}", get("weekday"), get("time")),
        "monthly" => format!("monthly {} {}", get("day"), get("time")),
        "cron" => get("cron").to_string(),
        _ => get("when").to_string(),
    }
}

/// The "Next run" line for `when` from `now` (local), and whether it is a refusal instead.
pub(super) fn next_run(when: &str, now: time::OffsetDateTime) -> (String, bool) {
    let when = match crate::schedule::When::parse(when) {
        Ok(w) => w,
        Err(why) => return (format!("Not valid, not saved: {why}"), true),
    };
    let at = time::PrimitiveDateTime::new(now.date(), now.time());
    let Some(next) = when.next_after(at) else {
        return ("No run in the next eight years".into(), false);
    };
    // No UTC offset: today's could be wrong for a run across a daylight-saving change.
    (
        format!(
            "Next run: {} {} {} {}, {:02}:{:02}, in the server's time zone",
            next.weekday(),
            next.day(),
            next.month(),
            next.year(),
            next.hour(),
            next.minute(),
        ),
        false,
    )
}

/// The risk-tiers row's "Test a path" field: never saved, only previewed.
const TEST_PATH: &str = "test";
/// The tiers as the default selects offer them.
const RISK_TIERS_LOW_FIRST: &[&str] = &["low", "high"];

/// A `lines` field's height: what it holds plus a line to type in, at least 3, at most 24
/// (past that it scrolls).
fn lines_rows(value: &str) -> usize {
    (value.lines().count() + 1).clamp(3, 24)
}

/// Fills `fields` with what the no-script form posted for `key` (`<key>:<field>`), so a
/// refused save shows what was typed, not the stored value. A field the form did not send
/// keeps its value; a checkbox follows the form only when the row was posted at all.
fn echo_fields(fields: &mut [Field], key: &str, kind: Kind, form: &HashMap<String, String>) {
    let posted = |name: &str| form.get(&format!("{key}:{name}"));
    let row_posted = posted(first_field(kind)).is_some();
    for f in fields {
        match f.control {
            "check" => {
                if row_posted {
                    f.checked = posted(&f.name).is_some();
                }
            }
            "select" => {
                if let Some(raw) = posted(&f.name) {
                    for o in &mut f.options {
                        o.selected = &o.value == raw;
                    }
                }
            }
            // The picker posts its field once per value; the form map joins them with
            // commas (`form_map`). Nothing posted is nothing chosen, once the row was sent.
            "picker-multi" => {
                if row_posted {
                    let raw = posted(&f.name).map_or("", String::as_str);
                    let names: Vec<&str> =
                        raw.split([',', ' ']).filter(|n| !n.is_empty()).collect();
                    for o in &mut f.options {
                        o.selected = names.contains(&o.value.as_str());
                    }
                    unknown_presets(&mut f.options, names);
                }
            }
            _ => {
                if let Some(raw) = posted(&f.name) {
                    f.value = raw.replace("\r\n", "\n");
                    if f.control == "lines" {
                        f.rows = lines_rows(&f.value);
                    }
                }
            }
        }
    }
}

/// The tooltip of `key`'s label (its words are in the help too, so nothing hides there).
fn tip_of(key: &str) -> &'static str {
    match key {
        "review.request_as" => crate::settings::REVIEW_REQUEST_AS_TIP,
        _ => "",
    }
}

/// The link under `key`'s "More…": `review.request_as = pat` posts with a stored token,
/// managed in the GitHub credentials section.
fn more_link_of(key: &str) -> (&'static str, &'static str) {
    match key {
        "review.request_as" => (
            "#github-credentials",
            "Manage GitHub tokens in GitHub credentials",
        ),
        _ => ("", ""),
    }
}

/// `help` split after its first sentence: what shows, and what "More…" opens.
fn split_help(help: &'static str) -> (&'static str, &'static str) {
    match help.find(". ") {
        Some(at) => (&help[..=at], help[at + 2..].trim()),
        None => (help, ""),
    }
}

/// The scope's own stored text of an instructions key; blank when it sets none.
fn own_layer(e: &EffectiveSetting, scope: SettingScope) -> &str {
    let own = match scope {
        SettingScope::User => &e.user,
        SettingScope::Project(_) => &e.project,
    };
    own.as_ref().and_then(Value::as_str).unwrap_or_default()
}

fn row(
    e: &EffectiveSetting,
    scope: SettingScope,
    all: &[Project],
    overridden_in: &HashMap<String, Vec<(String, String)>>,
    review_requests_off: bool,
    custom: &Value,
) -> SettingRow {
    let on_project = matches!(scope, SettingScope::Project(_));
    let editable = !on_project || e.spec.per_project;
    let disabled_reason = (e.locked
        || review_requests_off
            && matches!(
                e.spec.key,
                "review.request_message"
                    | "review.reviewer_login"
                    | "review.max_rounds"
                    | "review.first_round_wait"
            ))
    .then_some("Off because Post review requests is None");
    let source = match (e.source, on_project) {
        (_, true) if !e.spec.per_project => "Set in your defaults only".to_string(),
        (Source::Project, _) => "Overridden for this project".to_string(),
        (Source::User, true) => "Inherited from your defaults".to_string(),
        (Source::User, false) => "Your default".to_string(),
        (Source::Default, true) => "Inherited: built-in default".to_string(),
        (Source::Default, false) => "Built-in default".to_string(),
        (Source::WorkspaceRepo, _) => format!(
            "Set by the workspace repo's axle.toml @ {}",
            short(e.commit.as_deref().unwrap_or_default())
        ),
        (Source::RepoFile, _) => format!(
            "Set by this project's .axle/config.toml @ {}",
            short(e.commit.as_deref().unwrap_or_default())
        ),
    };
    // A row's own value hides a file's: say so, since Reset brings the file's back.
    let source = match (e.source, &e.repo, &e.workspace) {
        (Source::Project, Some(_), _) => format!("{source}; overrides .axle/config.toml"),
        (Source::User | Source::Project, _, Some(_)) => format!("{source}; overrides axle.toml"),
        _ => source,
    };
    let lock = e.locked.then(|| match e.source {
        Source::WorkspaceRepo => format!(
            "Locked by the workspace repo's axle.toml @ {}: change it there, not here.",
            short(e.commit.as_deref().unwrap_or_default())
        ),
        _ => "Locked by the workspace repo's axle.toml, which sets no value, so the built-in \
              default applies: change it there, not here."
            .to_string(),
    });
    let source = if e.locked {
        format!("Locked: {source}")
    } else {
        source
    };
    let overridden = editable
        && match scope {
            SettingScope::User => e.user.is_some(),
            SettingScope::Project(_) => e.project.is_some(),
        };
    let (help, more) = split_help(e.spec.help);
    SettingRow {
        key: e.spec.key,
        label: e.spec.label,
        help,
        more,
        tip: tip_of(e.spec.key),
        more_link: more_link_of(e.spec.key),
        later: !e.spec.enforced,
        disabled_reason,
        value: value_text(e, all),
        source,
        source_kind: e.source.as_str(),
        overridden,
        project_override: on_project && overridden,
        reset_label: if on_project {
            "Reset to inherit"
        } else {
            "Reset to built-in default"
        },
        editable,
        fields: if editable {
            let mut fields = fields(e, all, custom);
            // Instructions add up across layers, so the editor holds this scope's own layer:
            // an inherited owner text saved into a project would reach sessions twice.
            if matches!(e.spec.kind, Kind::Instructions) {
                for f in &mut fields {
                    f.value = own_layer(e, scope).to_string();
                }
            }
            fields
        } else {
            vec![]
        },
        overridden_in: overridden_in.get(e.spec.key).cloned().unwrap_or_default(),
        search: format!("{} {} {}", e.spec.label, e.spec.key, e.spec.help).to_lowercase(),
        wide: matches!(
            e.spec.kind,
            Kind::RiskTiers
                | Kind::RiskPresets
                | Kind::LabelPolicy
                | Kind::PlanningModels
                | Kind::Schedules
                | Kind::Triggers
                | Kind::ChecklistItems
                | Kind::Labels
                | Kind::Globs
        ),
        json: if matches!(
            e.spec.kind,
            Kind::RiskTiers
                | Kind::RiskPresets
                | Kind::LabelPolicy
                | Kind::PlanningModels
                | Kind::Schedules
                | Kind::Triggers
                | Kind::ChecklistItems
                | Kind::Labels
                | Kind::Globs
        ) {
            serde_json::to_string_pretty(&e.value).unwrap_or_default()
        } else {
            String::new()
        },
        error: None,
        cover: None,
        reported: Vec::new(),
        lock,
        pending: Vec::new(),
    }
}

// ---------------------------------------------------------------- writes
//
// Three ways to write, one rule each: `set` and `reset` write one key (a row's control
// saving on change, or its Reset); `undo` writes back the value a toast's Undo carries (the
// settings log is append-only, so Undo is a new write); `section` is the no-script Save
// for a whole section and writes only the keys whose value changed. With htmx
// (`HX-Request`), the one-key writes answer with the row, out of band, and a toast; else they
// redirect back to the row.

/// The page for `scope`, at `anchor`. Your defaults say so (`?scope=user`), so a remembered
/// project scope does not take over.
fn back(scope: SettingScope, anchor: &str) -> String {
    match scope {
        SettingScope::User => format!("/ui/settings?scope=user#{anchor}"),
        SettingScope::Project(p) => format!("/ui/settings?scope={p}#{anchor}"),
    }
}

fn write_error(e: SettingsError) -> UiError {
    match e {
        SettingsError::Invalid(e) => UiError::Invalid(format!("Not saved: {e}.")),
        SettingsError::Store(StoreError::NotFound(_)) => UiError::NotFound("No such project."),
        SettingsError::Store(e) => e.into(),
    }
}

/// A posted settings form as a map. The presets picker posts its field once per chosen
/// value; those values join with commas, as the old comma-separated field posted them. Any
/// other repeated field keeps its last value.
fn form_map(pairs: Vec<(String, String)>) -> HashMap<String, String> {
    let mut out: HashMap<String, String> = HashMap::new();
    for (name, value) in pairs {
        match out.get_mut(&name) {
            Some(joined) if name == "presets" || name.ends_with(":presets") => {
                joined.push(',');
                joined.push_str(&value);
            }
            _ => {
                out.insert(name, value);
            }
        }
    }
    out
}

/// The form field holding `key`'s `name`: the section form's `<key>:<name>`, else a bare
/// `<name>` (a form for one key).
fn form_field<'a>(form: &'a HashMap<String, String>, key: &str, name: &str) -> Option<&'a str> {
    form.get(&format!("{key}:{name}"))
        .or_else(|| form.get(name))
        .map(|s| s.trim())
}

/// Like [`form_field`], untrimmed, so a list editor's line numbers count its leading blank
/// lines too; blank when absent.
fn untrimmed<'a>(form: &'a HashMap<String, String>, key: &str, name: &str) -> &'a str {
    form.get(&format!("{key}:{name}"))
        .or_else(|| form.get(name))
        .map_or("", String::as_str)
}

/// The first field `kind`'s controls send: whether a form carries a value for the key.
fn first_field(kind: Kind) -> &'static str {
    match kind {
        Kind::Bool
        | Kind::Int { .. }
        | Kind::Float { .. }
        | Kind::Choice(_)
        | Kind::Text { .. }
        | Kind::Login
        | Kind::NodeName
        | Kind::Labels
        | Kind::Globs
        | Kind::Stages
        | Kind::TagPattern
        | Kind::Environment
        | Kind::Instructions => "value",
        // The empty group is always there, so `s0:name` is always posted.
        Kind::Schedules => "s0:name",
        Kind::Triggers => "value",
        Kind::ChecklistItems => "value",
        // The empty group is always there, so `p0:name` is always posted.
        Kind::RiskPresets => "p0:name",
        Kind::LabelPolicy => "mode",
        Kind::PlanningModels => "models",
        Kind::RiskTiers => "default",
        Kind::DefaultView => "page",
        Kind::UsageDisplay => "show",
        Kind::QuietHours => "ranges",
        Kind::EngineRules => "rules",
    }
}

/// The form's value for `key` (of `kind`) as the JSON the registry validates.
fn form_value(key: &str, kind: Kind, form: &HashMap<String, String>) -> UiResult<Value> {
    let get = |name: &str| form_field(form, key, name).unwrap_or_default();
    Ok(match kind {
        Kind::Bool => match get("value") {
            "true" => json!(true),
            "false" => json!(false),
            _ => return Err(UiError::BadRequest("Choose on or off.")),
        },
        Kind::Int { .. } => match get("value").parse::<i64>() {
            Ok(n) => json!(n),
            Err(_) => return Err(UiError::Invalid("Not saved: enter a whole number.".into())),
        },
        Kind::Float { .. } => match get("value").trim().parse::<f64>() {
            Ok(n) if n.is_finite() => json!(n),
            _ => return Err(UiError::Invalid("Not saved: enter a number.".into())),
        },
        Kind::Choice(_) | Kind::Login | Kind::NodeName | Kind::TagPattern | Kind::Environment => {
            json!(get("value"))
        }
        Kind::Stages => json!(
            untrimmed(form, key, "value")
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .collect::<Vec<_>>()
        ),
        Kind::Labels => crate::settings::labels_from_lines(untrimmed(form, key, "value"))
            .map_err(|why| UiError::Invalid(format!("Not saved: {why}.")))?,
        Kind::Globs => crate::settings::globs_from_lines(untrimmed(form, key, "value"))
            .map_err(|why| UiError::Invalid(format!("Not saved: {why}.")))?,
        // A textarea posts its line breaks as CRLF; store them as LF.
        Kind::Text { .. } | Kind::Instructions => json!(get("value").replace("\r\n", "\n")),
        Kind::DefaultView => json!({
            "page": get("page"),
            "layout": get("layout"),
            "project": get("project"),
        }),
        Kind::UsageDisplay => json!({"show": get("show"), "currency": get("currency")}),
        Kind::QuietHours => {
            let mut ranges = vec![];
            for part in get("ranges")
                .split([',', ';', '\n'])
                .map(str::trim)
                .filter(|p| !p.is_empty())
            {
                let parsed = part
                    .split_once(['-', '\u{2013}'])
                    .map(|(a, b)| (a.trim(), b.trim()))
                    .filter(|(a, b)| parse_clock(a).is_some() && parse_clock(b).is_some());
                let Some((start, end)) = parsed else {
                    return Err(UiError::Invalid(format!(
                        "Not saved: {part:?} is not a range like 22:00-07:00."
                    )));
                };
                ranges.push(json!({"start": start, "end": end}));
            }
            json!({"ranges": ranges, "human_mail_only": get("human_mail_only") == "on"})
        }
        Kind::EngineRules => {
            let mut rules = serde_json::Map::new();
            for part in get("rules")
                .split([',', ';', '\n'])
                .map(str::trim)
                .filter(|p| !p.is_empty())
            {
                let Some((rule, owner)) = part
                    .split_once(['=', ':'])
                    .map(|(a, b)| (a.trim(), b.trim()))
                else {
                    return Err(UiError::Invalid(format!(
                        "Not saved: {part:?} is not a pair like ci_note=engine."
                    )));
                };
                rules.insert(rule.to_string(), json!(owner));
            }
            Value::Object(rules)
        }
        // The list editor posts `default`, `high` and `low` (one glob per line); a client
        // that posts the whole value as JSON in `value` still can.
        Kind::RiskTiers => match form_field(form, key, "default") {
            Some(default) => {
                let lines = |name: &str| untrimmed(form, key, name);
                crate::settings::risk_tiers_from_lines(
                    get("presets"),
                    lines("high"),
                    lines("low"),
                    default,
                )
                .map_err(|why| UiError::Invalid(format!("Not saved: {why}.")))?
            }
            None => serde_json::from_str(get("value")).map_err(|e| {
                UiError::Invalid(format!("Not saved: the tiers are not valid JSON ({e})."))
            })?,
        },
        // One group of fields per preset (`p<i>:name`, …), up to the first index not
        // posted; a client that posts the whole value as JSON in `value` still can.
        Kind::RiskPresets if form_field(form, key, "p0:name").is_some() => {
            let fields: Vec<[&str; 5]> = (0..)
                .map_while(|i| {
                    form_field(form, key, &format!("p{i}:name"))?;
                    Some(
                        ["name", "description", "default", "high", "low"]
                            .map(|f| untrimmed(form, key, &format!("p{i}:{f}"))),
                    )
                })
                .collect();
            let groups: Vec<crate::settings::PresetFields> = fields
                .iter()
                .map(
                    |&[name, description, default, high, low]| crate::settings::PresetFields {
                        name,
                        description,
                        default,
                        high,
                        low,
                    },
                )
                .collect();
            crate::settings::risk_presets_from_fields(&groups)
                .map_err(|why| UiError::Invalid(format!("Not saved: {why}.")))?
        }
        // One group per schedule (`s<i>:name`, …), up to the first index not posted; a
        // blank name drops its group. A client may still post the whole value as JSON.
        Kind::Schedules if form_field(form, key, "s0:name").is_some() => {
            let mut out = serde_json::Map::new();
            for i in 0.. {
                let at = |f: &str| format!("s{i}:{f}");
                let Some(name) = form_field(form, key, &at("name")) else {
                    break;
                };
                let name = name.trim();
                if name.is_empty() {
                    continue;
                }
                if out.contains_key(name) {
                    return Err(UiError::Invalid(format!(
                        "Not saved: two schedules are named {name}."
                    )));
                }
                out.insert(
                    name.to_string(),
                    json!({
                        "title": get(&at("title")),
                        "body": untrimmed(form, key, &at("body")).replace("\r\n", "\n"),
                        "when": posted_when(form, key, i),
                        "if_open": get(&at("if_open")),
                        "start_now": get(&at("start_now")) == "on",
                        "priority": get(&at("priority")),
                        "job": get(&at("job")),
                    }),
                );
            }
            Value::Object(out)
        }
        Kind::Schedules => serde_json::from_str(get("value")).map_err(|e| {
            UiError::Invalid(format!(
                "Not saved: the schedules are not valid JSON ({e})."
            ))
        })?,
        Kind::Triggers => serde_json::from_str(get("value")).map_err(|e| {
            UiError::Invalid(format!("Not saved: the triggers are not valid JSON ({e})."))
        })?,
        Kind::ChecklistItems => serde_json::from_str(get("value")).map_err(|e| {
            UiError::Invalid(format!(
                "Not saved: the checklist items are not valid JSON ({e})."
            ))
        })?,
        Kind::RiskPresets => serde_json::from_str(get("value")).map_err(|e| {
            UiError::Invalid(format!("Not saved: the presets are not valid JSON ({e})."))
        })?,
        // The mode and one `key = Name` per line; or the whole value as JSON in `value`.
        Kind::LabelPolicy => match form_field(form, key, "mode") {
            Some(mode) => {
                crate::settings::label_policy_from_lines(mode, untrimmed(form, key, "names"))
                    .map_err(|why| UiError::Invalid(format!("Not saved: {why}.")))?
            }
            None => serde_json::from_str(get("value")).map_err(|e| {
                UiError::Invalid(format!(
                    "Not saved: the label policy is not valid JSON ({e})."
                ))
            })?,
        },
        Kind::PlanningModels => {
            crate::settings::planning_models_from_lines(untrimmed(form, key, "models"))
                .map_err(|why| UiError::Invalid(format!("Not saved: {why}.")))?
        }
    })
}

/// What a one-key write does.
enum Write {
    Set(Value),
    Reset,
}

/// The shell's "Autonomy off" banner (`_autonomy_notice.html`); see [`autonomy_notice`].
#[derive(Template)]
#[template(path = "_autonomy_notice.html")]
struct AutonomyNotice {
    /// Empty: autonomy is on for the scope, and the banner is not shown.
    text: String,
    /// The project in scope, `(id, name)`, for "Enable for this project".
    project: Option<(String, String)>,
    /// The override link, when the project's own override turned it off.
    override_href: Option<String>,
    token: String,
}

/// `GET /ui/autonomy/notice`: the banner under the top bar while `work.autonomy` is `off`
/// for the scope in view (empty otherwise). Its buttons post to `/ui/settings/set`.
pub async fn autonomy_notice(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
) -> UiResult<Response> {
    let project = match session.scope {
        Some(id) => state.store.get_project(id).await?,
        None => None,
    };
    let effective = settings::effective(&*state.store, project.as_ref().map(|p| p.id)).await?;
    let off = |e: Option<&EffectiveSetting>| e.is_none_or(|e| e.value == json!("off"));
    let entry = effective.get("work.autonomy");
    const MEANS: &str = "agents are not woken to keep working.";
    let mut notice = AutonomyNotice {
        text: String::new(),
        project: None,
        override_href: None,
        token: session.csrf.clone(),
    };
    if !off(entry) {
        return html(&notice);
    }
    let by_override = entry.is_some_and(|e| e.source == Source::Project);
    notice.text = match &project {
        Some(p) if by_override => {
            notice.override_href =
                Some(format!("/ui/settings?scope={}#setting-work.autonomy", p.id));
            format!(
                "Autonomy is off for {} by this project's override: {MEANS}",
                p.display_name
            )
        }
        Some(p) => format!(
            "Autonomy is off for {} (from your defaults): {MEANS}",
            p.display_name
        ),
        None => {
            // The board chip's source, so both count the same live projects.
            let on = state.autonomy.current_snapshot().await?.projects.len();
            let mut text = format!("Autonomy is off in your defaults: {MEANS}");
            match on {
                0 => {}
                1 => text.push_str(" On in 1 project by override."),
                n => text.push_str(&format!(" On in {n} projects by override.")),
            }
            text
        }
    };
    notice.project = project.map(|p| (p.id.to_string(), p.display_name));
    html(&notice)
}

/// The toast after an in-place write: what happened, and Undo (the scope's value before).
#[derive(Template)]
#[template(path = "_setting_toast.html")]
struct SettingToast {
    text: String,
    scope: String,
    key: &'static str,
    /// The scope's own value before the write, as JSON; blank when it set none.
    previous: String,
    undo: bool,
    token: String,
}

/// Writes `w` for `key` in `scope`; returns the spec, the scope's own value before, and
/// whether anything changed (a change is published).
async fn write(
    state: &AppState,
    scope: SettingScope,
    key: &str,
    w: Write,
) -> UiResult<(&'static KeySpec, Option<Value>, bool)> {
    let value = match &w {
        Write::Set(v) => Some(v),
        Write::Reset => None,
    };
    let w = settings::write(
        &*state.store,
        &state.bus,
        state.clock.now(),
        scope,
        key,
        value,
    )
    .await
    .map_err(write_error)?;
    Ok((w.spec, w.previous, w.changed))
}

/// The answer to a one-key write: with htmx, the row out of band and a toast with Undo
/// (a refused write is a warning toast, the row as typed); else back to the row.
async fn answer(
    state: &AppState,
    session: &SessionCtx,
    headers: &HeaderMap,
    scope: SettingScope,
    verb: &str,
    done: UiResult<(&'static KeySpec, Option<Value>, bool)>,
    posted: Option<&HashMap<String, String>>,
) -> UiResult<Response> {
    if !super::transport::is_item_request(headers) {
        let (spec, _, _) = done?;
        return Ok(Redirect::to(&back(scope, &format!("setting-{}", spec.key))).into_response());
    }
    let (spec, previous, changed) = match done {
        Ok(d) => d,
        Err(UiError::Invalid(why)) => return Ok(super::transport::item_refused(&why)),
        Err(UiError::BadRequest(why)) => return Ok(super::transport::item_refused(why)),
        Err(e) => return Err(e),
    };
    let ctx = RowContext::load(state, scope, spec.key == "work.planning_model").await?;
    let view = ctx
        .view(spec.key, &session.csrf, true, posted)
        .ok_or(UiError::BadRequest("Unknown setting."))?;
    let text = if changed {
        format!("{verb} {}: {}.", spec.label, view.r.value)
    } else {
        format!("No change: {} is {}.", spec.label, view.r.value)
    };
    let toast = SettingToast {
        text,
        scope: scope.db_key(),
        key: spec.key,
        previous: previous.map(|v| v.to_string()).unwrap_or_default(),
        undo: changed,
        token: session.csrf.clone(),
    };
    let mut body = view.render()?;
    // The risk-tiers picker offers your presets: when they change, its row comes back too
    // (out of band, same scope), so a new `custom:<name>` can be picked without a reload.
    if changed
        && spec.key == "delivery.auto_merge_presets"
        && let Some(mut tiers) = ctx.view("delivery.auto_merge_tiers", &session.csrf, true, None)
    {
        tiers.refresh = true;
        body.push_str(&tiers.render()?);
    }
    let mut res = Html(format!("{body}{}", toast.render()?)).into_response();
    // The theme is on the page's <html>: a changed theme reloads the page.
    if changed && spec.key == "ui.theme" {
        res.headers_mut()
            .insert("hx-refresh", HeaderValue::from_static("true"));
    }
    Ok(res)
}

/// `POST /ui/settings/set`: `scope`, `key` and the key's fields (bare, or as the section
/// form names them, `<key>:<field>`).
pub async fn set_setting(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    headers: HeaderMap,
    Form(form): Form<Vec<(String, String)>>,
) -> UiResult<Response> {
    let form = form_map(form);
    let (scope, _) = scope_of(&state, form.get("scope").map(String::as_str)).await?;
    let key = form.get("key").map(String::as_str).unwrap_or_default();
    let done = async {
        let spec = crate::settings::check_key(scope, key)
            .map_err(|e| write_error(SettingsError::Invalid(e)))?;
        let value = form_value(spec.key, spec.kind, &form)?;
        // Leaving "Test a path" fires the row's save too: tiers that equal what applies now
        // are not written, so testing never turns an inherited value into an override.
        if matches!(spec.kind, Kind::RiskTiers)
            && let Ok((_, normal)) = crate::settings::check(scope, spec.key, &value)
            && settings::effective(&*state.store, project_of(scope))
                .await?
                .entries
                .iter()
                .any(|e| e.spec.key == spec.key && e.value == normal)
        {
            return Ok((spec, None, false));
        }
        write(&state, scope, spec.key, Write::Set(value)).await
    }
    .await;
    // The row comes back with the path being tested (never saved) and the presets in the
    // order they were posted.
    answer(
        &state,
        &session,
        &headers,
        scope,
        "Saved",
        done,
        Some(&form),
    )
    .await
}

/// The live "View JSON" of a row (`_setting_json.html`): the value the form would save, or
/// why it would not.
#[derive(Template)]
#[template(path = "_setting_json.html")]
struct SettingJson {
    json: String,
    error: Option<String>,
    /// The row's key, for the out-of-band cover.
    key: String,
    /// The risk-tiers row's test answer and cover, swapped in out of band.
    cover: Option<Cover>,
    /// The schedules row's "Next run" lines, out of band: `(field id, text, bad)`.
    next_runs: Vec<(String, String, bool)>,
}

/// `POST /ui/settings/preview`: `scope`, `key` and the key's fields, as `set` takes them.
/// Parses and checks them exactly as a save does, writes nothing, and answers with the
/// pretty JSON a save would store, or the reason a save would be refused.
pub async fn preview_setting(
    State(state): State<AppState>,
    Form(form): Form<Vec<(String, String)>>,
) -> UiResult<Response> {
    let form = form_map(form);
    let (scope, _) = scope_of(&state, form.get("scope").map(String::as_str)).await?;
    let key = form.get("key").map(String::as_str).unwrap_or_default();
    let checked = crate::settings::check_key(scope, key)
        .map_err(|e| write_error(SettingsError::Invalid(e)))
        .and_then(|spec| form_value(spec.key, spec.kind, &form))
        .and_then(|value| {
            crate::settings::check(scope, key, &value)
                .map_err(|e| write_error(SettingsError::Invalid(e)))
        });
    // Each schedule's next run, or why its when is refused, even when another field
    // refuses the save.
    let next_runs = if crate::settings::spec(key).is_some_and(|s| matches!(s.kind, Kind::Schedules))
    {
        let now = state.clock.local_now();
        (0..)
            .take_while(|i| form_field(&form, key, &format!("s{i}:name")).is_some())
            .map(|i| {
                let (text, bad) = next_run(&posted_when(&form, key, i), now);
                (format!("{key}-s{i}:next"), text, bad)
            })
            .collect()
    } else {
        Vec::new()
    };
    // Refused tiers clear the test answer and the cover, which would describe older tiers.
    let tiers = crate::settings::spec(key).is_some_and(|s| matches!(s.kind, Kind::RiskTiers));
    let refused = |why: String| SettingJson {
        json: String::new(),
        error: Some(why),
        key: key.to_string(),
        cover: tiers.then(|| Cover {
            test: if form_field(&form, key, TEST_PATH)
                .unwrap_or_default()
                .is_empty()
            {
                String::new()
            } else {
                "Not tested: a save would refuse these tiers (see View JSON).".into()
            },
            layers: vec![],
        }),
        next_runs: next_runs.clone(),
    };
    let view = match checked {
        Ok((spec, value)) => {
            let cover = if matches!(spec.kind, Kind::RiskTiers) {
                let effective =
                    settings::effective_with_presets(&*state.store, project_of(scope)).await?;
                let test = form_field(&form, key, TEST_PATH).unwrap_or_default();
                Some(cover(&value, &custom_presets(&effective), test))
            } else {
                None
            };
            SettingJson {
                json: serde_json::to_string_pretty(&value).unwrap_or_default(),
                error: None,
                key: key.to_string(),
                cover,
                next_runs: next_runs.clone(),
            }
        }
        Err(UiError::Invalid(why)) => refused(why),
        Err(UiError::BadRequest(why)) => refused(why.to_string()),
        Err(e) => return Err(e),
    };
    html(&view)
}

/// `POST /ui/settings/reset`: clears `key` in `scope`, so it inherits again.
pub async fn reset_setting(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    headers: HeaderMap,
    Form(form): Form<HashMap<String, String>>,
) -> UiResult<Response> {
    let (scope, _) = scope_of(&state, form.get("scope").map(String::as_str)).await?;
    let key = form.get("key").map(String::as_str).unwrap_or_default();
    let done = write(&state, scope, key, Write::Reset).await;
    answer(&state, &session, &headers, scope, "Reset", done, None).await
}

/// `POST /ui/settings/pending/{decision}` (`approve` or `reject`): the owner's decision on
/// the open config file change `id`, then back to its row on the page `scope` names, with a
/// line that says what happened; from a Needs you card (`back`), back there. Only the
/// owner's UI session reaches it (CSRF checked).
pub async fn decide_pending(
    State(state): State<AppState>,
    Path(decision): Path<String>,
    Form(form): Form<HashMap<String, String>>,
) -> UiResult<Response> {
    let approve = match decision.as_str() {
        "approve" => true,
        "reject" => false,
        _ => return Err(UiError::NotFound("No such decision.")),
    };
    let id: uuid::Uuid = form
        .get("id")
        .and_then(|s| s.trim().parse().ok())
        .ok_or(UiError::BadRequest("Which change? The form named none."))?;
    let (scope, _) = scope_of(&state, form.get("scope").map(String::as_str)).await?;
    let decided =
        config_files::decide(&*state.store, state.clock.now(), id, approve, "owner").await?;
    let (word, anchor) = match decided
        .as_ref()
        .and_then(|c| Some((c, subject_of(&c.subject)?)))
    {
        None => ("gone", "config-files".to_string()),
        Some((c, (project, key))) => {
            // A rejection changes no value, but the event still refreshes Needs you's counts.
            let layer = project.map_or(SettingScope::User, SettingScope::Project);
            state.bus.emit(Event::settings_changed(layer, key)).await;
            let anchor = if matches!(c.kind.as_str(), "lock" | "sources" | "context") {
                "config-files".to_string()
            } else {
                format!("setting-{key}")
            };
            (if approve { "approved" } else { "rejected" }, anchor)
        }
    };
    // Decided from a Needs you card: back to it, where the card is gone.
    if let Some(back) = form.get("back")
        && super::actions::needs_return(back).is_some()
    {
        return Ok(super::actions::back_to_needs(back));
    }
    Ok(Redirect::to(&format!(
        "/ui/settings?scope={}&decided={word}#{anchor}",
        scope.db_key()
    ))
    .into_response())
}

/// `POST /ui/settings/undo`: `scope`, `key` and `previous`, the scope's own value before
/// the write being undone (JSON; blank: it set none, so this resets). Validated like any
/// write, and recorded in the log as one.
pub async fn undo_setting(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    headers: HeaderMap,
    Form(form): Form<HashMap<String, String>>,
) -> UiResult<Response> {
    let (scope, _) = scope_of(&state, form.get("scope").map(String::as_str)).await?;
    let key = form.get("key").map(String::as_str).unwrap_or_default();
    let previous = form.get("previous").map(|s| s.trim()).unwrap_or_default();
    let done = async {
        let w = if previous.is_empty() {
            Write::Reset
        } else {
            Write::Set(
                serde_json::from_str(previous)
                    .map_err(|_| UiError::BadRequest("Bad value to restore."))?,
            )
        };
        write(&state, scope, key, w).await
    }
    .await;
    answer(
        &state,
        &session,
        &headers,
        scope,
        "Undone, back to",
        done,
        None,
    )
    .await
}

/// `POST /ui/settings/section`: the no-script Save for one section (`scope`, `section`, and
/// each row's fields as `<key>:<field>`). Every value is checked first; then only the keys
/// whose value differs from what applies now are written, so saving a project's section
/// never turns inherited values into overrides. A refused value answers with the page
/// itself (422): the section as typed, the refused row saying why, so nothing typed is lost.
pub async fn save_section(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    Form(form): Form<Vec<(String, String)>>,
) -> UiResult<Response> {
    let form = form_map(form);
    let (scope, project) = scope_of(&state, form.get("scope").map(String::as_str)).await?;
    let section = form.get("section").map(String::as_str).unwrap_or_default();
    let Some((section, _)) = SECTIONS.iter().find(|(id, _)| *id == section) else {
        return Err(UiError::BadRequest("Unknown settings section."));
    };
    let effective = settings::effective(&*state.store, project.map(|p| p.id)).await?;
    let mut writes = Vec::new();
    for e in &effective.entries {
        let spec = e.spec;
        if section_of(spec.key) != *section
            || crate::settings::check_key(scope, spec.key).is_err()
            || form_field(&form, spec.key, first_field(spec.kind)).is_none()
        {
            continue;
        }
        let checked = form_value(spec.key, spec.kind, &form).and_then(|value| {
            crate::settings::check(scope, spec.key, &value)
                .map_err(|e| write_error(SettingsError::Invalid(e)))
        });
        // The instructions editor holds the scope's own layer, not the effective value.
        let current = match spec.kind {
            Kind::Instructions => json!(own_layer(e, scope)),
            _ => e.value.clone(),
        };
        // Checked here, before any key of the section is written, not only inside `set`.
        let checked = match checked {
            Ok((_, value)) if value != current => {
                settings::check_jobs(&*state.store, scope, spec.key, &value)
                    .await
                    .map_err(write_error)
                    .map(|()| Some(value))
            }
            Ok(_) => Ok(None),
            Err(e) => Err(e),
        };
        match checked {
            Ok(Some(value)) => writes.push((spec.key, value)),
            Ok(None) => {}
            Err(UiError::Invalid(why)) => {
                let echo = Echo {
                    section,
                    key: spec.key,
                    page_why: format!("{}: {why}", spec.label),
                    why,
                    form: form.clone(),
                };
                let raw = form.get("scope").cloned();
                return page_with(&state, &session, raw, None, Some(echo), "").await;
            }
            Err(e) => return Err(e),
        }
    }
    for (key, value) in writes {
        write(&state, scope, key, Write::Set(value)).await?;
    }
    Ok(Redirect::to(&back(scope, &format!("section-{section}"))).into_response())
}

/// A `Kind::Labels` value as the comma list its summary shows.
fn labels_text(v: &Value) -> String {
    let list: Vec<String> = serde_json::from_value(v.clone()).unwrap_or_default();
    list.join(", ")
}

/// Labels typed into Run on fleet as one line, split on commas and spaces.
pub(crate) fn split_labels(text: &str) -> Vec<String> {
    text.split([',', ' ', '\n', '\t'])
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::{KEYS, Kind};

    #[test]
    fn repo_local_presets_are_picker_options() {
        let options = preset_choices(
            &["local.acme"],
            &json!({"local.acme": {"description": "Acme tiers"}}),
        );
        let local = options.iter().find(|o| o.value == "local.acme").unwrap();
        assert_eq!(local.group, "Repo presets");
        assert!(local.selected);
        assert_eq!(local.hint, "Acme tiers");
    }

    #[test]
    fn a_word_shared_by_two_settings_is_labelled_for_each() {
        let request = label_of("review.request_as", "none");
        assert_eq!(request, "Nobody: don't request reviews");
        assert!(!request.contains("/clear"), "{request}");
        assert_eq!(label_of("handoff.driver", "none"), "Nothing: I type /clear");
        assert_eq!(
            label_of("delivery.write_credential", "pat"),
            "Your own token (PAT)"
        );
        // No words of its own: the value, capitalised.
        assert_eq!(label_of("work.autonomy", "off"), "Off");
        assert_eq!(label_of("review.blocking_severity", "P2"), "P2");
    }

    /// Every option of every choice setting has words that are its own: not empty, distinct
    /// within the setting, and naming `/clear` (a pane driver's words) only for
    /// `handoff.driver`.
    #[test]
    fn every_choice_setting_has_its_own_option_labels() {
        for spec in &KEYS {
            let Kind::Choice(options) = spec.kind else {
                continue;
            };
            let labels: Vec<String> = options.iter().map(|o| label_of(spec.key, o)).collect();
            for (o, l) in options.iter().zip(&labels) {
                assert!(!l.trim().is_empty(), "{} {o}", spec.key);
                if spec.key != "handoff.driver" {
                    assert!(!l.contains("/clear"), "{} {o}: {l}", spec.key);
                }
            }
            let mut unique = labels.clone();
            unique.sort();
            unique.dedup();
            assert_eq!(unique.len(), labels.len(), "{}: {labels:?}", spec.key);
        }
    }
}
