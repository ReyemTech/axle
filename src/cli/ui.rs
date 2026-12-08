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

/// Columns to wrap the human screens at: the terminal's width when stdout is one, else
/// [`PLAIN_WIDTH`].
pub fn stdout_width() -> usize {
    if !stdout_is_tty() {
        return PLAIN_WIDTH;
    }
    // SAFETY: TIOCGWINSZ only fills the winsize struct passed to it.
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    let ok = unsafe { libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut ws) } == 0;
    if ok && ws.ws_col > 0 {
        usize::from(ws.ws_col)
    } else {
        PLAIN_WIDTH
    }
}

/// The wrap width when there is no terminal to measure (pipes, tests).
pub const PLAIN_WIDTH: usize = 100;

/// `text` split at spaces into lines of at most `width` characters; a word longer than
/// `width` stays whole on its own line.
pub fn wrap(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut lines = Vec::new();
    let mut cur = String::new();
    for word in text.split(' ').filter(|w| !w.is_empty()) {
        let len = cur.chars().count();
        if len > 0 && len + 1 + word.chars().count() > width {
            lines.push(std::mem::take(&mut cur));
        }
        if !cur.is_empty() {
            cur.push(' ');
        }
        cur.push_str(word);
    }
    if !cur.is_empty() || lines.is_empty() {
        lines.push(cur);
    }
    lines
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
    fn wraps_at_spaces_and_keeps_long_words_whole() {
        assert_eq!(wrap("a bb ccc dddd", 6), ["a bb", "ccc", "dddd"]);
        assert_eq!(wrap("short", 100), ["short"]);
        assert_eq!(wrap("averylongword x", 4), ["averylongword", "x"]);
        assert_eq!(wrap("", 10), [""]);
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
