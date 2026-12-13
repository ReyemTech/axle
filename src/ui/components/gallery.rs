//! The component gallery (`/ui/components`, only with `AXL_UI_GALLERY=1`): every component in
//! every state on one page, for reviewing a UI change in both themes. Its fixtures are fixed
//! text, so the page is the same on every server.

use askama::Template;
use axum::Extension;
use axum::extract::{Query, State};
use axum::response::Response;

use serde::Deserialize;

use super::{
    Cell, Column, Composer, ConfirmDialog, DataTable, Nav, PickerOptions, ProjectPicker,
    ProjectScope, ScopeChoice, Shell,
};
use crate::http::AppState;
use crate::ui::SessionCtx;
use crate::ui::views::{UiError, UiResult, html};

/// A project as the pill macro reads it.
struct SampleProject {
    line: u8,
    key: &'static str,
    name: &'static str,
}

/// A local project whose folder found a git remote, as the adopt notice reads it.
struct SampleAdopt {
    id: &'static str,
    name: &'static str,
    adopt_exists: bool,
}

#[derive(Template)]
#[template(path = "components/gallery.html")]
struct Gallery {
    shell: Shell,
    projects: Vec<SampleProject>,
    adopt: SampleAdopt,
    /// `(aspect, word)` for every state mark.
    states: Vec<(&'static str, &'static str)>,
    /// `(data-chip, word)` for the chip tones.
    chips: Vec<(&'static str, &'static str)>,
    picker: ProjectPicker,
    picker_required: ProjectPicker,
    scope_navigation: ProjectScope,
    pick_one: PickerOptions,
    pick_many: PickerOptions,
    pick_search: PickerOptions,
    table: DataTable,
    table_empty: DataTable,
    confirm: ConfirmDialog,
    confirm_danger: ConfirmDialog,
    confirm_input: ConfirmDialog,
    composer: Composer,
    composer_quick: Composer,
}

pub async fn gallery(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
) -> UiResult<Response> {
    if !state.config.ui_gallery {
        return Err(UiError::NotFound(
            "The component gallery is off (AXL_UI_GALLERY).",
        ));
    }
    let token = session.csrf.clone();
    let projects = vec![
        SampleProject {
            line: 1,
            key: "github.com/acme/web-app",
            name: "web-app",
        },
        SampleProject {
            line: 2,
            key: "github.com/acme/billing-api",
            name: "billing-api",
        },
        SampleProject {
            line: 3,
            key: "github.com/acme/docs",
            name: "docs-site",
        },
        SampleProject {
            line: 0,
            key: "local:mbp/spike",
            name: "spike",
        },
    ];
    let mut picker = ProjectPicker::new("gallery-project", "project", "Project")
        .with_all("All projects")
        .autosubmit();
    let mut picker_required =
        ProjectPicker::new("gallery-lead", "project", "Lead project").required();
    for (i, p) in projects.iter().enumerate() {
        picker = picker.option(p.name, Some(p.key), p.name, i == 1);
        picker_required = picker_required.option(p.name, Some(p.key), p.name, false);
    }
    let scope_ids: Vec<_> = projects
        .iter()
        .map(|_| crate::domain::ProjectId::new())
        .collect();
    let scope_navigation = ProjectScope::new(
        &token,
        Some(scope_ids[1]),
        vec![
            ScopeChoice {
                id: scope_ids[0],
                name: projects[0].name.into(),
            },
            ScopeChoice {
                id: scope_ids[1],
                name: projects[1].name.into(),
            },
        ],
        projects
            .iter()
            .zip(&scope_ids)
            .map(|(p, id)| (*id, Some(p.key.to_string()), p.name.to_string())),
    );
    html(&Gallery {
        shell: Shell::load(&state, &session, Nav::None).await?,
        states: vec![
            ("open", "open"),
            ("requested", "requested"),
            ("planning", "planning"),
            ("plan-submitted", "plan awaiting you"),
            ("claimed", "claimed"),
            ("blocked", "blocked"),
            ("review", "review"),
            ("delivering", "delivering"),
            ("done", "done"),
            ("cancelled", "cancelled"),
            ("live", "live"),
            ("stale", "stale"),
        ],
        chips: vec![
            ("priority-urgent", "urgent priority"),
            ("priority-high", "high priority"),
            ("priority-low", "low priority"),
            ("ci-ok", "CI passing"),
            ("ci-danger", "CI failing"),
            ("ci-warn", "CI pending"),
            ("merged", "merged 2h ago"),
            ("stalled", "stalled · GitHub token rejected"),
            ("ship-ready", "Ready to merge"),
            ("ship-merge", "needs your merge · CI failing"),
        ],
        projects,
        adopt: SampleAdopt {
            id: "p1",
            name: "spike",
            adopt_exists: true,
        },
        picker,
        picker_required,
        scope_navigation,
        pick_one: PickerOptions::new()
            .option("", "All agents", false)
            .option("a1", "claude-code@mbp", true)
            .option("a2", "codex@studio", false)
            .option("a3", "opencode@büro", false),
        pick_many: PickerOptions::new()
            .grouped("web-app", "a1", "claude-code@mbp", true)
            .grouped("web-app", "a2", "codex@studio", false)
            .grouped(
                "billing-api",
                "a3",
                "claude-code@ci-runner-with-a-long-name",
                true,
            )
            .grouped("billing-api", "a4", "opencode@büro", false)
            .grouped("docs-site", "a5", "codex@mbp", false),
        pick_search: PickerOptions::new().option("acme/web-app", "acme/web-app", true),
        table: DataTable::new(
            "Repositories",
            vec![
                Column::text("Repo"),
                Column::mono("Agent"),
                Column::num("PRs read"),
            ],
            "No repositories yet.",
        )
        .row(vec![
            Cell::link("acme/web-app", "/ui/projects"),
            Cell::new("web-app/mbp/claude-code"),
            Cell::new(12),
        ])
        .row(vec![
            Cell::new("acme/billing-api"),
            Cell::new("billing-api/studio/codex"),
            Cell::new(0),
        ]),
        table_empty: DataTable::new(
            "Repositories",
            vec![Column::text("Repo")],
            "No repositories yet.",
        ),
        confirm: ConfirmDialog::new(
            "gallery-confirm",
            "Release task…",
            "Release this task?",
            "claude@mbp loses the claim and the task reopens for any agent.",
            "/ui/components",
            "Release task",
            &token,
        ),
        confirm_danger: ConfirmDialog::new(
            "gallery-danger",
            "Cancel task…",
            "Cancel this task?",
            "It moves to Cancelled with its subtasks; agents stop working on it.",
            "/ui/components",
            "Cancel task",
            &token,
        )
        .danger(),
        confirm_input: ConfirmDialog::new(
            "gallery-rename",
            "Rename…",
            "Rename acme/web-app",
            "People and agents see the new name everywhere. The key stays as it is.",
            "/ui/components",
            "Rename",
            &token,
        )
        .input("display_name", "Display name", "acme/web-app", 80),
        composer: Composer::new(
            "gallery-post",
            "/ui/components",
            &token,
            "Message",
            "Post as you",
        )
        .with_importance(),
        composer_quick: Composer::new(
            "gallery-reply",
            "/ui/components",
            &token,
            "Or write a reply to codex@studio",
            "Send reply",
        )
        .hidden("reply_to", "00000000-0000-0000-0000-000000000000")
        .quick_replies(vec!["#312 first".into(), "#314 first".into()])
        .with_importance(),
    })
}

/// The repositories the gallery's server-search picker finds.
const SEARCH_SAMPLE: [&str; 8] = [
    "acme/web-app",
    "acme/billing-api",
    "acme/docs",
    "acme/platform-infra",
    "acme/mobile",
    "acme/design-system",
    "reyem/axle",
    "reyem/señal",
];

#[derive(Deserialize)]
pub struct SearchQuery {
    #[serde(default)]
    q: String,
}

/// The answer of a picker's `data-picker-src`: `<option>` elements, nothing else.
#[derive(Template)]
#[template(
    source = "{% for v in found %}<option value=\"{{ v }}\">{{ v }}</option>{% endfor %}",
    ext = "html"
)]
struct SearchResults {
    found: Vec<&'static str>,
}

/// `GET /ui/components/picker-search?q=`: the gallery's sample server search (gallery only).
pub async fn picker_search(
    State(state): State<AppState>,
    Query(query): Query<SearchQuery>,
) -> UiResult<Response> {
    if !state.config.ui_gallery {
        return Err(UiError::NotFound(
            "The component gallery is off (AXL_UI_GALLERY).",
        ));
    }
    let q = query.q.trim().to_lowercase();
    html(&SearchResults {
        found: SEARCH_SAMPLE
            .into_iter()
            .filter(|r| r.to_lowercase().contains(&q))
            .collect(),
    })
}
