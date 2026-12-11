//! The reply composer: a labelled text box that posts a message, with optional quick
//! replies (one-click answers to a peer's question) and an importance choice. One component
//! for the inbox reply, the Needs you reply and the task thread's post box.

use askama::Template;

#[derive(Template)]
#[template(path = "components/composer.html")]
pub struct Composer {
    /// The text box's id (unique on the page).
    id: &'static str,
    action: String,
    token: String,
    /// The text box's label ("Reply to claude@mbp", "Message").
    label: String,
    /// The send button's verb ("Send reply", "Post as you").
    submit: &'static str,
    /// Hidden fields the target needs (`to`, `reply_to`, …).
    hidden: Vec<(&'static str, String)>,
    quick_replies: Vec<String>,
    importance: bool,
    rows: u8,
}

impl Composer {
    pub fn new(
        id: &'static str,
        action: impl ToString,
        token: impl ToString,
        label: impl ToString,
        submit: &'static str,
    ) -> Self {
        Self {
            id,
            action: action.to_string(),
            token: token.to_string(),
            label: label.to_string(),
            submit,
            hidden: Vec::new(),
            quick_replies: Vec::new(),
            importance: false,
            rows: 4,
        }
    }

    pub fn hidden(mut self, name: &'static str, value: impl ToString) -> Self {
        self.hidden.push((name, value.to_string()));
        self
    }

    /// One-click answers; each sends its text as `option`.
    pub fn quick_replies(mut self, options: Vec<String>) -> Self {
        self.quick_replies = options;
        self
    }

    /// Offers normal, high and urgent importance.
    pub fn with_importance(mut self) -> Self {
        self.importance = true;
        self
    }
}

impl askama::filters::HtmlSafe for Composer {}
