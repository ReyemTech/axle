//! The confirm dialog: a native `<dialog>` that names the act and its consequence before a
//! destructive POST, in place of `window.confirm`. A labelled button opens it
//! (`data-dialog-open`, app.js); Esc or Cancel closes it and focus returns to the opener.

use askama::Template;

#[derive(Template)]
#[template(path = "components/dialog.html")]
pub struct ConfirmDialog {
    /// The `<dialog>` element's id (unique on the page).
    id: String,
    /// The opener button's label.
    opener: &'static str,
    title: String,
    /// One sentence: what happens if you go ahead.
    consequence: String,
    /// The form's POST target.
    action: String,
    /// The confirm button's verb ("Cancel task", "Delete webhook").
    verb: &'static str,
    /// Destructive: the danger button style on the opener and the verb.
    danger: bool,
    token: String,
    /// Hidden form fields sent with the confirm (`name`, `value`).
    fields: Vec<(&'static str, String)>,
    /// Submit as a full page load, not a boosted one (the act changes the top bar).
    reload: bool,
    /// A labelled text field the act needs (Rename's new name).
    input: Option<DialogInput>,
}

/// A text field inside a dialog's form.
struct DialogInput {
    name: &'static str,
    label: &'static str,
    value: String,
    maxlength: usize,
}

impl ConfirmDialog {
    pub fn new(
        id: impl ToString,
        opener: &'static str,
        title: impl ToString,
        consequence: impl ToString,
        action: impl ToString,
        verb: &'static str,
        token: impl ToString,
    ) -> Self {
        Self {
            id: id.to_string(),
            opener,
            title: title.to_string(),
            consequence: consequence.to_string(),
            action: action.to_string(),
            verb,
            danger: false,
            token: token.to_string(),
            fields: Vec::new(),
            reload: false,
            input: None,
        }
    }

    /// Sends the hidden field `name=value` with the confirm.
    pub fn field(mut self, name: &'static str, value: impl ToString) -> Self {
        self.fields.push((name, value.to_string()));
        self
    }

    /// Asks for a required text value in the form (`name`, shown as `label`, prefilled).
    pub fn input(
        mut self,
        name: &'static str,
        label: &'static str,
        value: impl ToString,
        maxlength: usize,
    ) -> Self {
        self.input = Some(DialogInput {
            name,
            label,
            value: value.to_string(),
            maxlength,
        });
        self
    }

    /// Submits as a full page load, so a kept top bar shows the change.
    pub fn reload(mut self) -> Self {
        self.reload = true;
        self
    }

    /// A destructive act: the danger button style.
    pub fn danger(mut self) -> Self {
        self.danger = true;
        self
    }
}

impl ConfirmDialog {
    fn input_name(&self) -> &str {
        self.input.as_ref().map_or("", |i| i.name)
    }
    fn input_label(&self) -> &str {
        self.input.as_ref().map_or("", |i| i.label)
    }
    fn input_value(&self) -> &str {
        self.input.as_ref().map_or("", |i| i.value.as_str())
    }
    fn input_max(&self) -> usize {
        self.input.as_ref().map_or(0, |i| i.maxlength)
    }
}

impl askama::filters::HtmlSafe for ConfirmDialog {}
