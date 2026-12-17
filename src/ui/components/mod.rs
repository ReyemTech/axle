//! The UI component library (docs/superpowers/specs/2026-12-11-ui-rework-design.md §B).
//!
//! Two kinds, one rule: a page composes components and never writes their markup itself
//! (`tests/ui/lint.rs` enforces it, with no exceptions).
//!
//! - **Macros** in `templates/components/{ui,forms,layout,pulse,picker}.html` for small stateless
//!   pieces: the CSRF field, the project pill, state marks, chips, short ids, empty, loading
//!   and error lines, flashes, action forms, field rows, page heads, cards, lists and
//!   settings sections; the searchable picker (`picker::select`, its options a
//!   [`PickerOptions`]).
//! - **Typed components** here, each a struct with its template under
//!   `templates/components/`, for anything with data or logic: the page [`Shell`] and its
//!   [`TopBar`], the [`ProjectPicker`], the [`DataTable`], the [`ConfirmDialog`] and the
//!   [`Composer`]. Each marks itself `HtmlSafe` because askama escapes every value inside
//!   it, so a page renders one with `{{ component }}` and no `|safe`.
//!
//! `/ui/components` (with `AXL_UI_GALLERY=1`) renders every component in every state.

mod composer;
mod dialog;
pub mod gallery;
mod picker;
mod project_picker;
mod project_scope;
mod shell;
mod table;

pub use composer::Composer;
pub use dialog::{ConfirmDialog, NO_CHOICES};
pub use picker::{PickerGroup, PickerItem, PickerOptions};
pub use project_picker::{EMBED_MAX, PickerOption, ProjectPicker};
pub use project_scope::ProjectScope;
pub use shell::{GO_KEYS, GoKey, NAV_ITEMS, Nav, NavGroup, NavItem, Shell, TopBar, go_keys};
pub use table::{Cell, Column, DataTable};

/// A fresh element id for a tip (`ui::tipped`): unique across every render, so a fragment
/// swapped in live never repeats an id already on the page, even when another replica or a
/// restarted server rendered the page (the prefix is per process).
pub fn tip_id() -> String {
    use std::sync::LazyLock;
    use std::sync::atomic::{AtomicU64, Ordering};
    static PROCESS: LazyLock<String> =
        LazyLock::new(|| uuid::Uuid::now_v7().simple().to_string()[20..].to_string());
    static NEXT: AtomicU64 = AtomicU64::new(1);
    format!("tip-{}-{}", *PROCESS, NEXT.fetch_add(1, Ordering::Relaxed))
}
