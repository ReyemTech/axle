//! The data table: a caption, a header row, rows of plain-text cells (numbers right-aligned
//! and tabular, ids in mono) and an empty line when there are no rows. Cells are text, so
//! askama escapes them; a cell can link (`href`).

use askama::Template;

/// One column: its header and how its cells read.
pub struct Column {
    pub label: &'static str,
    /// Right-aligned tabular numbers.
    pub num: bool,
    /// Machine identifiers (The Mono Means Machine rule).
    pub mono: bool,
}

impl Column {
    pub fn text(label: &'static str) -> Self {
        Self {
            label,
            num: false,
            mono: false,
        }
    }
    pub fn num(label: &'static str) -> Self {
        Self {
            label,
            num: true,
            mono: false,
        }
    }
    pub fn mono(label: &'static str) -> Self {
        Self {
            label,
            num: false,
            mono: true,
        }
    }
}

/// One cell: its text and an optional link.
pub struct Cell {
    pub text: String,
    pub href: Option<String>,
}

impl Cell {
    pub fn new(text: impl ToString) -> Self {
        Self {
            text: text.to_string(),
            href: None,
        }
    }
    pub fn link(text: impl ToString, href: impl ToString) -> Self {
        Self {
            text: text.to_string(),
            href: Some(href.to_string()),
        }
    }
}

#[derive(Template)]
#[template(path = "components/table.html")]
pub struct DataTable {
    caption: &'static str,
    columns: Vec<Column>,
    rows: Vec<Vec<Cell>>,
    /// Said instead of the table when there are no rows.
    empty: &'static str,
}

impl DataTable {
    pub fn new(caption: &'static str, columns: Vec<Column>, empty: &'static str) -> Self {
        Self {
            caption,
            columns,
            rows: Vec::new(),
            empty,
        }
    }

    pub fn row(mut self, cells: Vec<Cell>) -> Self {
        self.rows.push(cells);
        self
    }

    fn class_of(&self, i: &usize) -> &'static str {
        match self.columns.get(*i) {
            Some(c) if c.num => "num",
            Some(c) if c.mono => "mono",
            _ => "",
        }
    }
}

impl askama::filters::HtmlSafe for DataTable {}
