//! The component gallery (`/ui/components`, only with `AXL_UI_GALLERY=1`): every component in
//! every state on one page, for reviewing a UI change in both themes. Its fixtures are fixed
//! text, so the page is the same on every server.

use askama::Template;
use axum::Extension;
use axum::extract::State;
use axum::response::Response;

use super::{Cell, Column, Composer, ConfirmDialog, DataTable, Nav, ProjectPicker, Shell};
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
            ("ship-merge", "needs your merge"),
        ],
        projects,
        adopt: SampleAdopt {
            id: "p1",
            name: "spike",
            adopt_exists: true,
        },
        picker,
        picker_required,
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
