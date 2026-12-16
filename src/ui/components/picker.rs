//! The choices of a searchable picker (`templates/components/picker.html`, `picker::select`).
//!
//! The macro renders a real `<select data-picker>` that works without JavaScript;
//! `static/picker.js` turns it into a combobox with a filterable listbox, and chips when it
//! is `multiple`. This type holds its options: each with a value, a label, an optional group
//! (consecutive options of one group share an `<optgroup>`), an optional hint (a line under
//! the label in the list, not in a chip) and whether it is selected, so one or many values
//! can be selected.

/// One option.
pub struct PickerItem {
    pub value: String,
    pub label: String,
    pub group: Option<String>,
    /// A muted line under the label in the list (and the option's tooltip); blank for none.
    pub hint: String,
    pub selected: bool,
}

/// A run of consecutive options in one group (`name` is `None` outside any group).
pub struct PickerGroup<'a> {
    pub name: Option<&'a str>,
    pub items: Vec<&'a PickerItem>,
}

/// The options of a picker, in order. Build with [`PickerOptions::new`] and
/// [`PickerOptions::option`] / [`PickerOptions::grouped`].
#[derive(Default)]
pub struct PickerOptions {
    items: Vec<PickerItem>,
}

impl PickerOptions {
    pub fn new() -> Self {
        Self::default()
    }

    /// No options (usable in a `static`).
    pub const fn empty() -> Self {
        Self { items: Vec::new() }
    }

    /// Whether there are no options.
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Adds an option outside any group.
    pub fn option(mut self, value: impl ToString, label: impl ToString, selected: bool) -> Self {
        self.items.push(PickerItem {
            value: value.to_string(),
            label: label.to_string(),
            group: None,
            hint: String::new(),
            selected,
        });
        self
    }

    /// Adds an option in the group `group`.
    pub fn grouped(
        mut self,
        group: impl ToString,
        value: impl ToString,
        label: impl ToString,
        selected: bool,
    ) -> Self {
        self.items.push(PickerItem {
            value: value.to_string(),
            label: label.to_string(),
            group: Some(group.to_string()),
            hint: String::new(),
            selected,
        });
        self
    }

    /// Gives the option added last the hint `hint`.
    pub fn hint(mut self, hint: impl ToString) -> Self {
        if let Some(last) = self.items.last_mut() {
            last.hint = hint.to_string();
        }
        self
    }

    /// Every option, in order.
    pub fn items(&self) -> &[PickerItem] {
        &self.items
    }

    /// Whether no option is selected.
    pub fn none_selected(&self) -> bool {
        !self.items.iter().any(|i| i.selected)
    }

    /// The options as runs of one group each, for `<optgroup>`s.
    pub fn groups(&self) -> Vec<PickerGroup<'_>> {
        let mut out: Vec<PickerGroup<'_>> = Vec::new();
        for item in &self.items {
            let name = item.group.as_deref();
            match out.last_mut() {
                Some(g) if g.name == name => g.items.push(item),
                _ => out.push(PickerGroup {
                    name,
                    items: vec![item],
                }),
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn consecutive_options_of_a_group_share_one_run() {
        let o = PickerOptions::new()
            .option("", "Anyone", true)
            .grouped("Claude", "a", "claude@mbp", false)
            .grouped("Claude", "b", "claude@studio", false)
            .grouped("Codex", "c", "codex@mbp", false);
        let runs: Vec<(Option<&str>, usize)> =
            o.groups().iter().map(|g| (g.name, g.items.len())).collect();
        assert_eq!(runs, [(None, 1), (Some("Claude"), 2), (Some("Codex"), 1)]);
        assert!(!o.none_selected());
        assert!(PickerOptions::new().option("x", "X", false).none_selected());
    }
}
