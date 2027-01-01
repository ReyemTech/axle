//! The top-level `axl --help`, grouped into sections, and the man pages (`axl man`).
//!
//! Clap 4 cannot put subcommands under headings (clap#1553), so the top-level help leaves its
//! own command list out (`help_template`) and lists the commands from [`SECTIONS`] instead.
//! Each command's one-line description is clap's own `about`, never written twice. Per-command
//! help (`axl <cmd> --help`, `axl help <cmd>`) is clap's, unchanged. The man pages use the same
//! table: `axl.1` has a COMMANDS section per group, and every visible command and nested
//! command has its own page (`axl-github-repos-sync.1`). The pages carry no version, so the
//! copies committed in `man/` (which the release archives ship, see docs/releasing.md) change
//! only when the CLI does; `tests/cli_man.rs` fails when they are stale
//! (`cargo run -- man --out man` writes them again).

use std::io::{self, Write};
use std::path::Path;

use clap::Command;

/// How a section lists its commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layout {
    /// One row per command: its name and its `about`.
    Rows,
    /// The names on one line (commands people rarely type themselves).
    Compact,
}

/// One section of the top-level help: a heading and its commands, in order.
pub struct Section {
    pub heading: &'static str,
    pub commands: &'static [&'static str],
    pub layout: Layout,
}

/// Every top-level command, once, in the order the help lists them.
pub const SECTIONS: &[Section] = &[
    Section {
        heading: "Get started",
        commands: &[
            "install",
            "login",
            "status",
            "doctor",
            "upgrade",
            "uninstall",
            "logout",
            "account",
        ],
        layout: Layout::Rows,
    },
    Section {
        heading: "Projects & work",
        commands: &[
            "project", "scope", "config", "report", "usage", "move", "check", "worktree", "wake",
        ],
        layout: Layout::Rows,
    },
    Section {
        heading: "GitHub & delivery",
        commands: &[
            "github", "registry", "sources", "effects", "engine", "reviewer", "token", "stats",
        ],
        layout: Layout::Rows,
    },
    Section {
        heading: "Run a server",
        commands: &[
            "serve", "service", "server", "host", "node", "migrate", "db",
        ],
        layout: Layout::Rows,
    },
    Section {
        heading: "Agent plumbing (used by harnesses)",
        commands: &[
            "bridge",
            "hook",
            "watch",
            "guard",
            "statusline",
            "claude",
            "codex",
            "copilot",
            "opencode",
            "gemini",
        ],
        layout: Layout::Compact,
    },
];

/// The first line of a command's `about` (empty when it has none).
fn about(cmd: &Command) -> String {
    cmd.get_about()
        .map(|a| a.to_string())
        .unwrap_or_default()
        .lines()
        .next()
        .unwrap_or_default()
        .trim()
        .to_string()
}

/// The top-level help's command sections, styled with `cmd`'s own clap styles (headers and
/// literals), so they look like the rest of the help and lose their colour where clap's do.
pub fn sections_text(cmd: &Command) -> String {
    let styles = cmd.get_styles();
    let header = styles.get_header();
    let literal = styles.get_literal();
    let width = SECTIONS
        .iter()
        .filter(|s| s.layout == Layout::Rows)
        .flat_map(|s| s.commands.iter())
        .map(|c| c.len())
        .max()
        .unwrap_or(0);
    let mut out = String::new();
    for (i, s) in SECTIONS.iter().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        out.push_str(&format!(
            "{}{}:{}\n",
            header.render(),
            s.heading,
            header.render_reset()
        ));
        match s.layout {
            Layout::Rows => {
                for name in s.commands {
                    let text = cmd.find_subcommand(name).map(about).unwrap_or_default();
                    let pad = " ".repeat(width - name.len());
                    out.push_str(&format!(
                        "  {}{name}{}{pad}  {text}\n",
                        literal.render(),
                        literal.render_reset()
                    ));
                }
            }
            Layout::Compact => {
                let names: Vec<String> = s
                    .commands
                    .iter()
                    .map(|n| format!("{}{n}{}", literal.render(), literal.render_reset()))
                    .collect();
                out.push_str(&format!("  {}\n", names.join(", ")));
            }
        }
    }
    out
}

/// `cmd` (the top-level `axl` command) with its help grouped into [`SECTIONS`]: usage, the
/// sections, then the options, and a pointer to per-command help.
pub fn grouped(cmd: Command) -> Command {
    let sections = sections_text(&cmd).replace('{', "{{").replace('}', "}}");
    let h = cmd.get_styles().get_header();
    let template = format!(
        "{{about-with-newline}}\n{{usage-heading}} {{usage}}\n\n{sections}\n{}Options:{}\n{{options}}{{after-help}}",
        h.render(),
        h.render_reset()
    );
    cmd.help_template(template).after_help(
        "Run `axl help <command>` or `axl <command> --help` for a command's options; \
         `man axl` for the manual.",
    )
}

/// The visible top-level commands, by name (not hidden; not clap's own `help`).
pub fn visible_commands(cmd: &Command) -> Vec<String> {
    cmd.get_subcommands()
        .filter(|c| !c.is_hide_set() && c.get_name() != "help")
        .map(|c| c.get_name().to_string())
        .collect()
}

/// `text` safe in a roff line: backslashes and hyphens escaped, and a leading `.` or `'`
/// guarded so it is never read as a request.
fn roff(text: &str) -> String {
    let t = text.replace('\\', "\\e").replace('-', "\\-");
    if t.starts_with('.') || t.starts_with('\'') {
        format!("\\&{t}")
    } else {
        t
    }
}

/// The COMMANDS section of `axl.1`: one subsection per [`SECTIONS`] group.
fn man_commands(cmd: &Command) -> String {
    let mut out = String::from(".SH COMMANDS\n");
    for s in SECTIONS {
        out.push_str(&format!(".SS \"{}\"\n", roff(s.heading)));
        for name in s.commands {
            let sub = cmd.find_subcommand(name);
            let text = sub.map(about).unwrap_or_default();
            // A visible command links its own page (`axl-install(1)`); a hidden one, which
            // has none, is named as typed.
            let entry = match sub {
                Some(c) if !c.is_hide_set() => {
                    format!(
                        "\\fB{}\\fR(1)",
                        roff(page_name(&[name]).trim_end_matches(".1"))
                    )
                }
                _ => format!("\\fBaxl {}\\fR", roff(name)),
            };
            out.push_str(&format!(".TP\n{entry}\n{}\n", roff(&text)));
        }
    }
    out
}

/// A command page's SUBCOMMANDS section: each visible nested command (not clap's `help`),
/// its page and its `about`; empty when it has none. (Written here rather than by
/// clap_mangen, whose list loses its place around hidden commands.)
fn man_subcommands(cmd: &Command, path: &[&str]) -> String {
    let subs: Vec<&Command> = cmd
        .get_subcommands()
        .filter(|c| !c.is_hide_set() && c.get_name() != "help")
        .collect();
    if subs.is_empty() {
        return String::new();
    }
    let mut out = String::from(".SH SUBCOMMANDS\n");
    for sub in subs {
        let mut parts = path.to_vec();
        parts.push(sub.get_name());
        let page = page_name(&parts);
        out.push_str(&format!(
            ".TP\n\\fB{}\\fR(1)\n{}\n",
            roff(page.trim_end_matches(".1")),
            roff(&about(sub))
        ));
    }
    out
}

/// A SYNOPSIS section that names every value: `\fBaxl github app create\fR [\fB\-\-org\fR
/// \fIORG\fR] …` (clap_mangen's own synopsis drops option values). Optional options and
/// flags are in brackets, a positional is its value name, nested commands end it.
fn man_synopsis(cmd: &Command, typed: &str) -> String {
    let mut parts = vec![format!("\\fB{}\\fR", roff(typed))];
    for a in cmd.get_arguments() {
        if a.is_hide_set() {
            continue;
        }
        let id = a.get_id().as_str();
        // clap's generated `--help` and `--version` flags, not an argument the command
        // itself names `help` or `version` (`axl report released VERSION`).
        if matches!(
            a.get_action(),
            clap::ArgAction::Help
                | clap::ArgAction::HelpShort
                | clap::ArgAction::HelpLong
                | clap::ArgAction::Version
        ) {
            continue;
        }
        let values: Vec<String> = a
            .get_value_names()
            .map(|v| v.iter().map(|n| format!("\\fI{}\\fR", roff(n))).collect())
            .unwrap_or_else(|| vec![format!("\\fI{}\\fR", roff(&id.to_uppercase()))]);
        let takes_value = a.get_action().takes_values();
        let item = if a.is_positional() {
            let v = values.join(" ");
            if a.get_num_args().is_some_and(|n| n.max_values() > 1) {
                format!("{v}...")
            } else {
                v
            }
        } else {
            let mut names = Vec::new();
            if let Some(c) = a.get_short() {
                names.push(format!("\\fB\\-{c}\\fR"));
            }
            if let Some(l) = a.get_long() {
                names.push(format!("\\fB\\-\\-{}\\fR", roff(l)));
            }
            let flag = names.join("|");
            if takes_value {
                format!("{flag} {}", values.join(" "))
            } else {
                flag
            }
        };
        parts.push(if a.is_required_set() {
            item
        } else {
            format!("[{item}]")
        });
    }
    if cmd.has_subcommands() {
        let subcommand = "<\\fIcommand\\fR>";
        if cmd.is_args_conflicts_with_subcommands_set() && !cmd.is_subcommand_required_set() {
            return format!(
                ".SH SYNOPSIS\n{}\n.br\n{} {subcommand}\n",
                parts.join(" "),
                parts[0]
            );
        }
        parts.push(subcommand.to_string());
    }
    format!(".SH SYNOPSIS\n{}\n", parts.join(" "))
}

/// The man page file name of the command at `path` (`["github", "repos", "sync"]`).
pub fn page_name(path: &[&str]) -> String {
    let mut name = String::from("axl");
    for p in path {
        name.push('-');
        name.push_str(p);
    }
    format!("{name}.1")
}

/// The `.TH` source field of every man page: the program, without its version.
const MAN_SOURCE: &str = "axl";

/// Writes `axl.1` and one page per visible command and nested command into `dir` (created
/// when missing). Returns the file names written, `axl.1` first.
pub fn write_man(cmd: &Command, dir: &Path) -> io::Result<Vec<String>> {
    std::fs::create_dir_all(dir)?;
    let mut cmd = cmd.clone();
    cmd.build();
    let mut written = Vec::new();
    // The top page: clap_mangen's sections, with COMMANDS from the table. The `.TH` source is
    // plain `axl` on every page, never clap_mangen's default `<name> <version>`, so a release's
    // version bump never makes the committed pages stale.
    let man = clap_mangen::Man::new(cmd.clone()).source(MAN_SOURCE);
    let mut top = Vec::new();
    man.render_title(&mut top)?;
    man.render_name_section(&mut top)?;
    top.write_all(man_synopsis(&cmd, "axl").as_bytes())?;
    man.render_description_section(&mut top)?;
    man.render_options_section(&mut top)?;
    top.write_all(man_commands(&cmd).as_bytes())?;
    top.write_all(
        b".SH \"SEE ALSO\"\nEach command has its own page, e.g. \\fBaxl\\-install\\fR(1); \
          \\fBaxl help\\fR \\fIcommand\\fR shows the same text.\n",
    )?;
    std::fs::write(dir.join("axl.1"), top)?;
    written.push("axl.1".to_string());
    fn walk(
        cmd: &Command,
        path: &mut Vec<String>,
        dir: &Path,
        written: &mut Vec<String>,
    ) -> io::Result<()> {
        for sub in cmd.get_subcommands() {
            if sub.is_hide_set() || sub.get_name() == "help" {
                continue;
            }
            path.push(sub.get_name().to_string());
            let parts: Vec<&str> = path.iter().map(String::as_str).collect();
            let file = page_name(&parts);
            let title = file.trim_end_matches(".1").to_string();
            // The page names the command as typed (`axl github repos sync`).
            let page_cmd = sub
                .clone()
                .name(title.clone())
                .bin_name(format!("axl {}", parts.join(" ")));
            let man = clap_mangen::Man::new(page_cmd)
                .title(title)
                .source(MAN_SOURCE);
            let mut buf = Vec::new();
            man.render_title(&mut buf)?;
            man.render_name_section(&mut buf)?;
            buf.write_all(man_synopsis(sub, &format!("axl {}", parts.join(" "))).as_bytes())?;
            man.render_description_section(&mut buf)?;
            man.render_options_section(&mut buf)?;
            buf.write_all(man_subcommands(sub, &parts).as_bytes())?;
            std::fs::write(dir.join(&file), buf)?;
            written.push(file);
            walk(sub, path, dir, written)?;
            path.pop();
        }
        Ok(())
    }
    walk(&cmd, &mut Vec::new(), dir, &mut written)?;
    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_command_is_listed_twice() {
        let mut seen = std::collections::HashSet::new();
        for s in SECTIONS {
            for c in s.commands {
                assert!(seen.insert(*c), "{c} is in two sections");
            }
        }
    }

    #[test]
    fn roff_guards_requests_and_hyphens() {
        assert_eq!(roff(".x-y"), "\\&.x\\-y");
        assert_eq!(roff("a\\b"), "a\\eb");
        assert_eq!(
            page_name(&["github", "repos", "sync"]),
            "axl-github-repos-sync.1"
        );
    }
}
