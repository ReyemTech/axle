//! The one project picker: the searchable picker (`static/picker.js`, DESIGN.md "Picker")
//! over a labelled native `<select data-picker>` that stays the no-script fallback. Every
//! project choice in the UI is one of these, so "All projects" is the same value (`""`)
//! everywhere, every option carries the project key as its tooltip, and every label is
//! `org › name` ([`crate::domain::project_label`]).
//!
//! Before anything is typed the picker shows its **Recent** group (options marked
//! `data-initial`): "All projects" where the caller offers it, the five most active projects
//! ([`ProjectPicker::recent`], the top bar's `project_activity` ranking) and the chosen
//! project when it is not among them. Typing searches every listed project through
//! `/ui/options/projects` (`data-picker-src`). With at most [`EMBED_MAX`] options the page
//! also embeds every project (in a **Projects** group), so the select works without
//! JavaScript; past that it embeds only the Recent group and leaves the rest to the search.

use askama::Template;

use crate::domain::project_label;

/// The most options a project picker embeds in the page. A longer list embeds only its
/// Recent group (and the chosen project); typing finds the rest through the server search.
pub const EMBED_MAX: usize = 40;

/// The server search every project picker types into.
pub const PROJECT_SRC: &str = "/ui/options/projects?q=";

/// The group of the choices shown before anything is typed.
pub const RECENT_GROUP: &str = "Recent";
/// The group of every other embedded project.
pub const PROJECTS_GROUP: &str = "Projects";

/// One choice in a [`ProjectPicker`].
pub struct PickerOption {
    pub value: String,
    /// `org › name`.
    pub label: String,
    /// The project key, shown as the option's tooltip.
    pub key: Option<String>,
    pub selected: bool,
}

/// One rendered option: a choice and whether an empty query shows it.
pub struct RenderedOption<'a> {
    pub value: &'a str,
    pub label: &'a str,
    pub key: Option<&'a str>,
    pub selected: bool,
    pub initial: bool,
}

/// A run of rendered options under one optgroup (`name` `None`: no optgroup).
pub struct RenderedGroup<'a> {
    pub name: Option<&'static str>,
    pub items: Vec<RenderedOption<'a>>,
}

/// A labelled project picker. Build it with [`ProjectPicker::new`] and the builder methods;
/// render it with `{{ picker }}` (the struct escapes its own values).
#[derive(Template)]
#[template(path = "components/project_picker.html")]
pub struct ProjectPicker {
    id: &'static str,
    name: &'static str,
    label: &'static str,
    label_hidden: bool,
    /// The label of the "every project" choice (value `""`), when the picker has one.
    all: Option<&'static str>,
    options: Vec<PickerOption>,
    /// The most active projects' ids (as option values), most active first.
    recent: Vec<String>,
    autosubmit: bool,
    required: bool,
    /// Typing searches every listed project on the server; `false` for a picker whose
    /// choices are restricted (the task page's), which then embeds every choice and filters
    /// only those.
    search: bool,
}

impl ProjectPicker {
    /// A picker with the element id `id`, the form field `name` and a visible `label`.
    pub fn new(id: &'static str, name: &'static str, label: &'static str) -> Self {
        Self {
            id,
            name,
            label,
            label_hidden: false,
            all: None,
            options: Vec::new(),
            recent: Vec::new(),
            autosubmit: false,
            required: false,
            search: true,
        }
    }

    /// The choices are a restricted set (a subtask's allowed projects, the projects a task
    /// can still add): no server search, which would offer any project, and every choice is
    /// embedded however many there are.
    pub fn restricted(mut self) -> Self {
        self.search = false;
        self
    }

    /// Offers "every project" first, as `label` with the value `""`.
    pub fn with_all(mut self, label: &'static str) -> Self {
        self.all = Some(label);
        self
    }

    /// Adds one project: its id, key (the tooltip and the org of its label), display name
    /// and whether it is chosen. The label is `org › name`.
    pub fn option(
        mut self,
        value: impl ToString,
        key: Option<&str>,
        name: &str,
        selected: bool,
    ) -> Self {
        let label = match key {
            Some(k) => project_label(k, name),
            None => name.to_string(),
        };
        self.options.push(PickerOption {
            value: value.to_string(),
            label,
            key: key.map(str::to_string),
            selected,
        });
        self
    }

    /// The most active projects, most active first (at most five are shown): the Recent
    /// group an empty query shows. Ids no option has are ignored.
    pub fn recent<T: ToString>(mut self, ids: impl IntoIterator<Item = T>) -> Self {
        self.recent = ids.into_iter().map(|id| id.to_string()).take(5).collect();
        self
    }

    /// Keeps the label for assistive tech only (the bar it sits in names it).
    pub fn hidden_label(mut self) -> Self {
        self.label_hidden = true;
        self
    }

    /// Submits its form on change (app.js); the form keeps a button for no-script use.
    pub fn autosubmit(mut self) -> Self {
        self.autosubmit = true;
        self
    }

    /// The form needs a choice.
    pub fn required(mut self) -> Self {
        self.required = true;
        self
    }

    /// The server search, for the picker's `data-picker-src` (`""`: none).
    fn src(&self) -> &'static str {
        if self.search { PROJECT_SRC } else { "" }
    }

    /// The options as rendered: the Recent group (All, the recent projects, the chosen one)
    /// then, while the list is at most [`EMBED_MAX`], every other project by label. Without
    /// a recent project there is no Recent group: the list is flat and an empty query shows
    /// it all.
    pub fn groups(&self) -> Vec<RenderedGroup<'_>> {
        fn render(o: &PickerOption, initial: bool) -> RenderedOption<'_> {
            RenderedOption {
                value: o.value.as_str(),
                label: o.label.as_str(),
                key: o.key.as_deref(),
                selected: o.selected,
                initial,
            }
        }
        let none_selected = !self.options.iter().any(|o| o.selected);
        let all = self.all.map(|a| RenderedOption {
            value: "",
            label: a,
            key: None,
            selected: none_selected,
            initial: true,
        });
        let recent: Vec<&PickerOption> = self
            .recent
            .iter()
            .filter_map(|id| self.options.iter().find(|o| &o.value == id))
            .collect();
        let mut rest: Vec<&PickerOption> = self
            .options
            .iter()
            .filter(|o| !recent.iter().any(|r| r.value == o.value))
            .collect();
        rest.sort_by(|a, b| a.label.cmp(&b.label).then_with(|| a.value.cmp(&b.value)));
        let embed_all = !self.search || self.options.len() <= EMBED_MAX;
        if recent.is_empty() {
            // No Recent group: nothing is marked, so an empty query shows every option.
            let mut items: Vec<RenderedOption<'_>> = all
                .map(|a| RenderedOption {
                    initial: false,
                    ..a
                })
                .into_iter()
                .collect();
            let shown = rest
                .iter()
                .enumerate()
                .filter(|(i, o)| embed_all || *i < EMBED_MAX || o.selected);
            items.extend(shown.map(|(_, o)| render(o, false)));
            return vec![RenderedGroup { name: None, items }];
        }
        let mut first: Vec<RenderedOption<'_>> = all.into_iter().collect();
        first.extend(recent.iter().map(|o| render(o, true)));
        // The chosen project leads the rest when it is not recent.
        let chosen: Vec<&PickerOption> = rest.iter().copied().filter(|o| o.selected).collect();
        first.extend(chosen.iter().map(|o| render(o, true)));
        let mut out = vec![RenderedGroup {
            name: Some(RECENT_GROUP),
            items: first,
        }];
        if embed_all {
            let others: Vec<RenderedOption<'_>> = rest
                .iter()
                .filter(|o| !o.selected)
                .map(|o| render(o, false))
                .collect();
            if !others.is_empty() {
                out.push(RenderedGroup {
                    name: Some(PROJECTS_GROUP),
                    items: others,
                });
            }
        }
        out
    }
}

impl askama::filters::HtmlSafe for ProjectPicker {}

#[cfg(test)]
mod tests {
    use super::*;

    fn picker(n: usize) -> ProjectPicker {
        (0..n).fold(
            ProjectPicker::new("p", "project", "Project").with_all("All projects"),
            |p, i| {
                p.option(
                    format!("id{i:02}"),
                    Some(&format!("github.com/org{i:02}/repo")),
                    &format!("repo{i:02}"),
                    i == 7,
                )
            },
        )
    }

    fn initial(p: &ProjectPicker) -> Vec<String> {
        p.groups()
            .iter()
            .flat_map(|g| g.items.iter())
            .filter(|o| o.initial)
            .map(|o| o.value.to_string())
            .collect()
    }

    #[test]
    fn the_recent_group_is_all_the_recent_five_and_the_chosen() {
        let p = picker(10).recent(["id03", "id01", "id09", "id00", "id02", "id04"]);
        assert_eq!(
            initial(&p),
            ["", "id03", "id01", "id09", "id00", "id02", "id07"]
        );
        let groups = p.groups();
        assert_eq!(groups[0].name, Some(RECENT_GROUP));
        assert_eq!(groups[1].name, Some(PROJECTS_GROUP));
        // Every option is embedded once, the labels name the org.
        let all: Vec<&str> = groups
            .iter()
            .flat_map(|g| g.items.iter())
            .map(|o| o.value)
            .collect();
        assert_eq!(all.len(), 11);
        assert!(groups[0].items[1].label == "org03 › repo03");
    }

    #[test]
    fn a_restricted_picker_embeds_every_choice_and_searches_nothing() {
        let p = picker(EMBED_MAX + 5).recent(["id01"]).restricted();
        assert_eq!(p.src(), "");
        let n: usize = p.groups().iter().map(|g| g.items.len()).sum();
        assert_eq!(n, EMBED_MAX + 6);
    }

    #[test]
    fn a_long_list_embeds_only_the_recent_group() {
        let p = picker(EMBED_MAX + 5).recent(["id01"]);
        let groups = p.groups();
        assert_eq!(groups.len(), 1);
        assert_eq!(initial(&p), ["", "id01", "id07"]);
        // Without activity a long list keeps its first EMBED_MAX and the chosen one.
        let long = picker(EMBED_MAX + 5);
        let flat = long.groups();
        assert_eq!(flat.len(), 1);
        assert_eq!(flat[0].items.len(), EMBED_MAX + 1);
        assert!(flat[0].items.iter().all(|o| !o.initial));
    }
}
