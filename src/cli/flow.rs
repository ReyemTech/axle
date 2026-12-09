//! The guided flow a person at a terminal sees for the setup commands (`axl install`,
//! `axl login`, `axl move`, `axl upgrade`, `axl uninstall`, `axl db backup`), and the plain
//! lines everyone else gets.
//!
//! Commands report what happens through a [`Flow`]: [`Flow::Plain`] writes exactly the lines
//! the command always printed to its writer (stdout, or a test's buffer), and
//! [`Flow::Clack`] draws the same events as a `cliclack` flow on stderr: an intro, a step
//! per phase, spinners while waiting, notes for manual steps, and an outro.
//!
//! Which one a run gets is decided once, by the binary, with [`select`]; the library default
//! is [`Flow::Plain`], so tests and every path that never selects (hook, guard, statusline,
//! bridge, serve, watch, report, `install --refresh`, service logs) stay plain. The rule is
//! [`flow_kind`]: stdin, stdout and stderr all terminals, and no `--yes`. A piped stdout keeps
//! the plain lines, so a script reading them sees no change.
//!
//! Colour follows `cliclack` (the `console` crate), which honours `NO_COLOR` and
//! `CLICOLOR=0`; every line keeps its words, so no glyph or colour carries meaning alone.

use std::fmt::Display;
use std::io::{self, IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering};

static STYLED: AtomicBool = AtomicBool::new(false);

/// How a command reports its progress.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flow {
    /// Today's lines, to the command's writer.
    Plain,
    /// A `cliclack` flow on stderr.
    Clack,
}

/// What a line says about the run; the plain flow prints only the text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    /// A phase starting or a neutral fact.
    Step,
    /// Information worth showing, no judgement.
    Info,
    /// Done.
    Success,
    /// Works, but worth a look.
    Warning,
    /// Did not work.
    Error,
}

/// [`flow_kind`]'s answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlowKind {
    Clack,
    Plain,
}

/// The rule: a flow only for a person at a terminal on every stream, and never with `--yes`
/// (an unattended run keeps the plain lines).
pub fn flow_kind(stdin_tty: bool, stdout_tty: bool, stderr_tty: bool, yes: bool) -> FlowKind {
    if stdin_tty && stdout_tty && stderr_tty && !yes {
        FlowKind::Clack
    } else {
        FlowKind::Plain
    }
}

/// [`flow_kind`] for this process's streams.
pub fn process_flow_kind(yes: bool) -> FlowKind {
    flow_kind(
        std::io::stdin().is_terminal(),
        std::io::stdout().is_terminal(),
        std::io::stderr().is_terminal(),
        yes,
    )
}

/// Sets the flow for the rest of this process. Only the binary calls this; the Clack flow
/// also restores the cursor on Ctrl-C.
pub fn select(kind: FlowKind) -> Flow {
    let styled = kind == FlowKind::Clack;
    if styled {
        // The same Ctrl-C handling as the styled prompts.
        let _ = super::prompt::interactive_prompt();
    }
    STYLED.store(styled, Ordering::Relaxed);
    current()
}

/// The flow [`select`] chose, [`Flow::Plain`] when nothing did.
pub fn current() -> Flow {
    if STYLED.load(Ordering::Relaxed) {
        Flow::Clack
    } else {
        Flow::Plain
    }
}

impl Flow {
    pub fn styled(self) -> bool {
        self == Flow::Clack
    }

    /// The flow's header (styled only): `axl install 0.1.14`.
    pub fn intro(self, title: impl Display) {
        if self.styled() {
            let _ = cliclack::intro(title);
        }
    }

    /// The flow's footer (styled only).
    pub fn outro(self, message: impl Display) {
        if self.styled() {
            let _ = cliclack::outro(message);
        }
    }

    /// The flow's footer for a run that stopped (styled only).
    pub fn outro_cancel(self, message: impl Display) {
        if self.styled() {
            let _ = cliclack::outro_cancel(message);
        }
    }

    /// One line: plain writes `text` and a newline to `out`; styled logs it at `level`.
    pub fn say(self, out: &mut dyn Write, level: Level, text: impl Display) {
        let text = text.to_string();
        self.say_as(out, level, &text, &text);
    }

    /// [`Flow::say`] with different wording for the two flows.
    pub fn say_as(self, out: &mut dyn Write, level: Level, plain: &str, styled: &str) {
        match self {
            Flow::Plain => {
                let _ = writeln!(out, "{plain}");
            }
            Flow::Clack => log(level, styled),
        }
    }

    /// [`Flow::say`] that reports a failed plain write, for commands that stop on one.
    pub fn try_say(self, out: &mut dyn Write, level: Level, text: impl Display) -> io::Result<()> {
        match self {
            Flow::Plain => writeln!(out, "{text}"),
            Flow::Clack => {
                log(level, &text.to_string());
                Ok(())
            }
        }
    }

    /// A line only the styled flow shows (the plain flow has always stayed quiet there).
    pub fn extra(self, level: Level, text: impl Display) {
        if self.styled() {
            log(level, &text.to_string());
        }
    }

    /// A boxed note (styled), or `plain` written to `out` as is (nothing when empty).
    pub fn note(self, out: &mut dyn Write, title: &str, body: &str, plain: &str) {
        match self {
            Flow::Plain => {
                if !plain.is_empty() {
                    let _ = write!(out, "{plain}");
                }
            }
            Flow::Clack => {
                let _ = cliclack::note(title, body.trim_end());
            }
        }
    }

    /// A spinner while something is waited for (styled only). Stop it with
    /// [`Spinner::stop`]; dropped without that, it ends as stopped.
    pub fn spinner(self, message: impl Display) -> Spinner {
        if !self.styled() {
            return Spinner(None);
        }
        let s = cliclack::spinner();
        s.start(message);
        Spinner(Some(s))
    }

    /// A command's error, after which it exits: plain `axl: <message>` on stderr (as
    /// always), styled an error line and a "did not finish" footer.
    pub fn fail(self, message: impl Display) {
        match self {
            Flow::Plain => eprintln!("axl: {message}"),
            Flow::Clack => {
                let _ = cliclack::log::error(message);
                let _ = cliclack::outro_cancel("Did not finish");
            }
        }
    }
}

fn log(level: Level, text: &str) {
    let _ = match level {
        Level::Step => cliclack::log::step(text),
        Level::Info => cliclack::log::info(text),
        Level::Success => cliclack::log::success(text),
        Level::Warning => cliclack::log::warning(text),
        Level::Error => cliclack::log::error(text),
    };
}

/// A running spinner, or nothing on the plain flow.
pub struct Spinner(Option<cliclack::ProgressBar>);

impl Spinner {
    /// Ends the spinner with a done line.
    pub fn stop(mut self, message: impl Display) {
        if let Some(s) = self.0.take() {
            s.stop(message);
        }
    }

    /// Ends the spinner with an error line.
    pub fn error(mut self, message: impl Display) {
        if let Some(s) = self.0.take() {
            s.error(message);
        }
    }
}

impl Drop for Spinner {
    fn drop(&mut self) {
        if let Some(s) = self.0.take() {
            s.error("Stopped");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flow_only_with_every_stream_a_terminal_and_no_yes() {
        for stdin in [false, true] {
            for stdout in [false, true] {
                for stderr in [false, true] {
                    for yes in [false, true] {
                        let want = if stdin && stdout && stderr && !yes {
                            FlowKind::Clack
                        } else {
                            FlowKind::Plain
                        };
                        assert_eq!(
                            flow_kind(stdin, stdout, stderr, yes),
                            want,
                            "stdin {stdin} stdout {stdout} stderr {stderr} yes {yes}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn nothing_selected_means_plain() {
        assert_eq!(current(), Flow::Plain);
    }

    #[test]
    fn plain_writes_the_plain_lines_only() {
        let mut out = Vec::new();
        let f = Flow::Plain;
        f.intro("axl install 0.0.0");
        f.say(
            &mut out,
            Level::Success,
            "Local service installed on http://x",
        );
        f.say_as(&mut out, Level::Step, "would log in to http://x", "Log in");
        f.extra(Level::Info, "only styled");
        f.note(&mut out, "Diff", "ignored", "--- a\n+++ b\n");
        f.note(&mut out, "Empty", "ignored", "");
        f.spinner("Waiting").stop("Ready");
        f.outro("Done");
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "Local service installed on http://x\nwould log in to http://x\n--- a\n+++ b\n"
        );
    }
}
