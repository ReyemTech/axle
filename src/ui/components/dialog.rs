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
        }
    }

    /// A destructive act: the danger button style.
    pub fn danger(mut self) -> Self {
        self.danger = true;
        self
    }
}

impl askama::filters::HtmlSafe for ConfirmDialog {}
