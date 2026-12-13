//! The top bar's scope navigation: one searchable project picker that switches the scope on
//! choice. Its Recent group (shown before anything is typed) is the five most active
//! projects, "All projects" and the current scope.

use askama::Template;

use crate::domain::ProjectId;

use super::ProjectPicker;

/// The reusable, visible scope control in the top bar.
#[derive(Template)]
#[template(path = "components/project_scope.html")]
pub struct ProjectScope {
    token: String,
    picker: ProjectPicker,
}

impl ProjectScope {
    /// The picker over `projects` (id, key, name), `recent` (most active first) leading it,
    /// with `current` chosen.
    pub fn new(
        token: &str,
        current: Option<ProjectId>,
        recent: &[ProjectId],
        projects: impl IntoIterator<Item = (ProjectId, Option<String>, String)>,
    ) -> Self {
        let picker = projects.into_iter().fold(
            ProjectPicker::new("scope-picker", "project", "Project scope")
                .with_all("All projects")
                .hidden_label()
                .autosubmit()
                .recent(recent.iter().copied()),
            |picker, (id, key, name)| picker.option(id, key.as_deref(), &name, current == Some(id)),
        );
        Self {
            token: token.to_string(),
            picker,
        }
    }
}

impl askama::filters::HtmlSafe for ProjectScope {}
