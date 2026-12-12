//! The top bar's scope navigation: one-click recent projects plus the full selector.

use askama::Template;

use crate::domain::ProjectId;

use super::ProjectPicker;

/// A project choice used by the scope quick switches.
#[derive(Clone)]
pub struct ScopeChoice {
    pub id: ProjectId,
    pub name: String,
}

/// The reusable, visible scope control in the top bar.
#[derive(Template)]
#[template(path = "components/project_scope.html")]
pub struct ProjectScope {
    token: String,
    current: Option<ProjectId>,
    all_current: bool,
    quick: Vec<ScopeChoice>,
    outside: Option<ScopeChoice>,
    picker: ProjectPicker,
}

impl ProjectScope {
    /// Builds the one-click choices and the full selector from the same scope and project list.
    pub fn new(
        token: &str,
        current: Option<ProjectId>,
        quick: Vec<ScopeChoice>,
        projects: impl IntoIterator<Item = (ProjectId, Option<String>, String)>,
    ) -> Self {
        let all: Vec<_> = projects.into_iter().collect();
        let outside = current
            .filter(|id| !quick.iter().any(|choice| choice.id == *id))
            .and_then(|id| {
                all.iter()
                    .find(|(project_id, _, _)| *project_id == id)
                    .map(|(_, _, name)| ScopeChoice {
                        id,
                        name: name.clone(),
                    })
            });
        let picker = all.iter().fold(
            ProjectPicker::new("scope-picker", "project", "Project scope")
                .with_all("All projects")
                .hidden_label()
                .autosubmit(),
            |picker, (id, key, name)| {
                picker.option(*id, key.as_deref(), name, current == Some(*id))
            },
        );
        Self {
            token: token.to_string(),
            current,
            all_current: current.is_none(),
            quick,
            outside,
            picker,
        }
    }

    fn is_current(&self, id: &ProjectId) -> bool {
        self.current.as_ref() == Some(id)
    }
}

impl askama::filters::HtmlSafe for ProjectScope {}
