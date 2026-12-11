//! The one project picker: a labelled native `<select>`. It replaces the per-page selects
//! and the Settings tab strip, so "All projects" is the same value (`""`) everywhere and
//! every option carries the project key as its tooltip.

use askama::Template;

/// One choice in a [`ProjectPicker`].
pub struct PickerOption {
    pub value: String,
    pub label: String,
    /// The project key, shown as the option's tooltip.
    pub key: Option<String>,
    pub selected: bool,
}

/// A labelled project `<select>`. Build it with [`ProjectPicker::new`] and the builder
/// methods; render it with `{{ picker }}` (the struct escapes its own values).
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
    autosubmit: bool,
    required: bool,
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
            autosubmit: false,
            required: false,
        }
    }

    /// Offers "every project" first, as `label` with the value `""`.
    pub fn with_all(mut self, label: &'static str) -> Self {
        self.all = Some(label);
        self
    }

    /// Adds one project: its id, key (the tooltip), name and whether it is chosen.
    pub fn option(
        mut self,
        value: impl ToString,
        key: Option<&str>,
        label: &str,
        selected: bool,
    ) -> Self {
        self.options.push(PickerOption {
            value: value.to_string(),
            label: label.to_string(),
            key: key.map(str::to_string),
            selected,
        });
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

    /// The "every project" choice is selected when no project is.
    fn all_selected(&self) -> bool {
        !self.options.iter().any(|o| o.selected)
    }
}

impl askama::filters::HtmlSafe for ProjectPicker {}
