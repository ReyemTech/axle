//! Shared terminal styles for the human-facing CLI screens (`axl status`, the lists).
//!
//! Colour is decoration only: every glyph comes with a word, and every coloured word reads
//! the same without colour. Styling is decided once per screen, from the real stdout
//! (`anstream`'s rules: a terminal, `NO_COLOR`, `CLICOLOR=0`, `CLICOLOR_FORCE`), and passed
//! down as a `bool`, so a writer that is not the terminal (a test's `Vec<u8>`, a pipe) gets
//! plain text unless the caller asks otherwise.
//!
//! Plain paths never come through here: `axl hook`, `statusline`, `bridge` (stdout is MCP),
//! `serve` logs, `watch`, `report`, `token create` and the piped lists print as before.

use std::io::IsTerminal;

use anstyle::{AnsiColor, Style};

/// A finished check.
pub const OK: Style = AnsiColor::Green.on_default();
/// Works, but worth a look.
pub const WARN: Style = AnsiColor::Yellow.on_default();
/// Needs the fix printed under it.
pub const ERR: Style = AnsiColor::Red.on_default();
/// Secondary text: information-only glyphs, rules.
pub const DIM: Style = Style::new().dimmed();
/// Commands to run.
pub const ACCENT: Style = AnsiColor::Cyan.on_default();
/// Screen and section headings.
pub const HEADING: Style = Style::new().bold();

/// Whether the screen printed to this process's stdout should carry ANSI styles.
pub fn stdout_color() -> bool {
    anstream::AutoStream::choice(&std::io::stdout()) != anstream::ColorChoice::Never
}

/// Whether stdout is a terminal (tables replace the script-friendly lists only then).
pub fn stdout_is_tty() -> bool {
    std::io::stdout().is_terminal()
}

/// `text` in `style` when `color`, else as is.
pub fn paint(text: &str, style: Style, color: bool) -> String {
    if color && !text.is_empty() {
        format!("{style}{text}{style:#}")
    } else {
        text.to_string()
    }
}

/// A heading line's text.
pub fn heading(text: &str, color: bool) -> String {
    paint(text, HEADING, color)
}

/// What a state means; the glyph and colour follow from it, the word is the caller's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Ok,
    Warn,
    Err,
    /// Information, no judgement.
    Info,
}

impl Kind {
    /// One-column glyph: `✓`, `!`, `✗`, or `·` for information.
    pub fn glyph(self) -> char {
        match self {
            Kind::Ok => '✓',
            Kind::Warn => '!',
            Kind::Err => '✗',
            Kind::Info => '·',
        }
    }

    fn style(self) -> Style {
        match self {
            Kind::Ok => OK,
            Kind::Warn => WARN,
            Kind::Err => ERR,
            Kind::Info => DIM,
        }
    }
}

/// `✓ word`: the glyph coloured, the word plain, so neither carries the meaning alone.
pub fn state(word: &str, kind: Kind, color: bool) -> String {
    let glyph = paint(&kind.glyph().to_string(), kind.style(), color);
    format!("{glyph} {word}")
}

/// `fix: <command>`, the command accented.
pub fn hint(command: &str, color: bool) -> String {
    format!(
        "{} {}",
        paint("fix:", WARN, color),
        paint(command, ACCENT, color)
    )
}

/// A table with box-drawing borders, for a terminal only.
pub fn table(header: &[&str]) -> comfy_table::Table {
    let mut t = comfy_table::Table::new();
    t.load_style(comfy_table::presets::UTF8_FULL_CONDENSED)
        .set_content_arrangement(comfy_table::ContentArrangement::Disabled)
        .set_header(header.iter().copied());
    t
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_without_color() {
        assert_eq!(state("valid", Kind::Ok, false), "✓ valid");
        assert_eq!(hint("axl login", false), "fix: axl login");
        assert_eq!(heading("Connection", false), "Connection");
    }

    #[test]
    fn styled_strips_back_to_plain() {
        let s = state("not configured", Kind::Err, true);
        assert!(s.contains('\x1b'));
        assert_eq!(
            anstream::adapter::strip_str(&s).to_string(),
            "✗ not configured"
        );
    }
}
