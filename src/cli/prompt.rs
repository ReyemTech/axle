//! The styled prompts (`cliclack`) for a person at a terminal, and the choice between them
//! and the plain [`TerminalPrompt`].
//!
//! Call sites build the plain wording (`"Switch to X? [y/N]"`, `"Name this machine [mac]:"`)
//! so the plain prompt and the scripted test prompts see exactly today's questions;
//! [`CliclackPrompt`] strips those suffixes and shows the default in its own way.
//!
//! cliclack draws on stderr and has no fallback when stderr is not a terminal, so it is used
//! only when stdin and stderr are both terminals ([`interactive_prompt`]). Everything else
//! (pipes, CI, `--yes`) keeps the plain prompt.

use std::io::{self, IsTerminal};

use super::install::{Prompt, TerminalPrompt};

/// The exit code for a prompt cancelled with Ctrl-C or Esc (128 + SIGINT).
pub const CANCELLED_EXIT: i32 = 130;

/// The prompt for this process: [`CliclackPrompt`] when stdin and stderr are terminals,
/// else [`TerminalPrompt`].
pub fn interactive_prompt() -> &'static dyn Prompt {
    match prompt_kind(io::stdin().is_terminal(), io::stderr().is_terminal()) {
        PromptKind::Styled => {
            on_ctrl_c_restore_terminal();
            &CliclackPrompt
        }
        PromptKind::Plain => &TerminalPrompt,
    }
}

/// The styled prompts hide the cursor while they draw, and Ctrl-C reaches the process as
/// SIGINT (the terminal keeps signals on), so the default action would leave the cursor
/// hidden. This handler shows it again, says "Cancelled" and exits with 130.
fn on_ctrl_c_restore_terminal() {
    extern "C" fn handle(_: libc::c_int) {
        const MSG: &[u8] = b"\x1b[?25h\n\xe2\x94\x94  Cancelled\n";
        // SAFETY: write(2) and _exit(2) are async-signal-safe.
        unsafe {
            libc::write(libc::STDERR_FILENO, MSG.as_ptr().cast(), MSG.len());
            libc::_exit(CANCELLED_EXIT);
        }
    }
    // SAFETY: installs a handler that only calls async-signal-safe functions.
    unsafe {
        libc::signal(libc::SIGINT, handle as *const () as libc::sighandler_t);
    }
}

/// Which prompt [`interactive_prompt`] uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptKind {
    /// [`CliclackPrompt`].
    Styled,
    /// [`TerminalPrompt`].
    Plain,
}

/// [`interactive_prompt`]'s rule, with the terminal checks passed in.
pub fn prompt_kind(stdin_tty: bool, stderr_tty: bool) -> PromptKind {
    if stdin_tty && stderr_tty {
        PromptKind::Styled
    } else {
        PromptKind::Plain
    }
}

/// Whether a typed answer to a y/N question means yes: only `y` and `yes` (any case) do; an
/// empty answer takes `default`.
pub fn is_yes(answer: &str, default: bool) -> bool {
    match answer.trim().to_ascii_lowercase().as_str() {
        "" => default,
        "y" | "yes" => true,
        _ => false,
    }
}

/// The question as the plain prompt shows it: `"Name this machine [mac]:"` with a default,
/// else the question as given.
pub fn plain_input_question(question: &str, default: Option<&str>) -> String {
    match default {
        Some(d) => format!("{question} [{d}]:"),
        None => question.to_string(),
    }
}

/// `question` without the plain prompt's trailing hints: a `[y/N]`/`[Y/n]`, a `[default]:`
/// and a final `:`. The styled prompt shows the default itself.
pub fn display_question(question: &str) -> &str {
    let mut q = question.trim_end();
    q = q.strip_suffix(':').unwrap_or(q).trim_end();
    if q.ends_with(']')
        && let Some(open) = q.rfind(" [")
    {
        q = q[..open].trim_end();
    }
    q
}

/// A cancelled prompt ends the run here: a short note and exit code 130. Exiting in place
/// means no caller can mistake a cancel for a "no".
fn cancel_or(e: io::Error) -> io::Error {
    if e.kind() == io::ErrorKind::Interrupted {
        let _ = cliclack::outro_cancel("Cancelled");
        std::process::exit(CANCELLED_EXIT);
    }
    if e.kind() == io::ErrorKind::UnexpectedEof {
        return io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "no answer (stdin closed); re-run with --yes, --local or --server URL",
        );
    }
    e
}

/// Styled prompts on stderr (arrow-key menus, y/n toggles, inline validation).
pub struct CliclackPrompt;

impl Prompt for CliclackPrompt {
    fn choose(&self, question: &str, options: &[&str]) -> io::Result<usize> {
        let items: Vec<(usize, &str, &str)> = options
            .iter()
            .enumerate()
            .map(|(i, o)| (i, *o, ""))
            .collect();
        cliclack::select(display_question(question))
            .items(&items)
            .initial_value(0)
            .interact()
            .map_err(cancel_or)
    }

    fn ask(&self, question: &str) -> io::Result<String> {
        cliclack::input(display_question(question))
            .required(false)
            .interact::<String>()
            .map(|s| s.trim().to_string())
            .map_err(cancel_or)
    }

    fn confirm(&self, question: &str, default: bool) -> io::Result<bool> {
        cliclack::confirm(display_question(question))
            .initial_value(default)
            .interact()
            .map_err(cancel_or)
    }

    fn input(
        &self,
        question: &str,
        default: Option<&str>,
        validate: fn(&str) -> Result<String, String>,
    ) -> io::Result<String> {
        let mut input = cliclack::input(display_question(question))
            .validate(move |s: &String| validate(s).map(|_| ()));
        if let Some(d) = default {
            input = input.default_input(d);
        }
        let raw: String = input.interact().map_err(cancel_or)?;
        // The validator accepted it (or it is the default); normalise it the same way.
        Ok(validate(&raw).unwrap_or(raw))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_question_strips_plain_hints() {
        assert_eq!(
            display_question("This machine is connected to A. Switch to B? [y/N]"),
            "This machine is connected to A. Switch to B?"
        );
        assert_eq!(
            display_question("Name this machine [mac-1]:"),
            "Name this machine"
        );
        assert_eq!(
            display_question("Server URL (for example https://axle.example.com):"),
            "Server URL (for example https://axle.example.com)"
        );
        assert_eq!(display_question("Run it now?"), "Run it now?");
        assert_eq!(
            display_question("Stop it? Its data is kept. [y/N]"),
            "Stop it? Its data is kept."
        );
    }

    #[test]
    fn yes_needs_y_or_yes_and_empty_takes_the_default() {
        for a in ["y", "Y", "yes", " YES "] {
            assert!(is_yes(a, false), "{a}");
        }
        for a in ["n", "no", "yep", "1", "ok"] {
            assert!(!is_yes(a, false), "{a}");
            assert!(!is_yes(a, true), "{a}");
        }
        assert!(!is_yes("", false));
        assert!(is_yes("  ", true));
    }

    #[test]
    fn plain_input_question_shows_the_default() {
        assert_eq!(
            plain_input_question("Name this machine", Some("mac")),
            "Name this machine [mac]:"
        );
        assert_eq!(plain_input_question("Server URL:", None), "Server URL:");
    }

    /// A scripted prompt that only implements `choose`/`ask`, to pin the defaults.
    struct Scripted(
        std::cell::RefCell<Vec<&'static str>>,
        std::cell::RefCell<Vec<String>>,
    );

    impl Prompt for Scripted {
        fn choose(&self, _: &str, _: &[&str]) -> io::Result<usize> {
            Ok(0)
        }
        fn ask(&self, question: &str) -> io::Result<String> {
            self.1.borrow_mut().push(question.to_string());
            Ok(self.0.borrow_mut().remove(0).to_string())
        }
    }

    fn scripted(answers: Vec<&'static str>) -> Scripted {
        Scripted(answers.into(), Vec::new().into())
    }

    #[test]
    fn default_confirm_asks_the_question_as_given() {
        let p = scripted(vec!["yes", "", "nope"]);
        assert!(p.confirm("Go? [y/N]", false).unwrap());
        assert!(!p.confirm("Go? [y/N]", false).unwrap());
        assert!(!p.confirm("Go? [y/N]", false).unwrap());
        assert_eq!(*p.1.borrow(), vec!["Go? [y/N]"; 3]);
    }

    fn even(s: &str) -> Result<String, String> {
        match s.trim().parse::<u32>() {
            Ok(n) if n % 2 == 0 => Ok(n.to_string()),
            _ => Err("an even number".into()),
        }
    }

    #[test]
    fn default_input_reasks_until_valid_and_empty_takes_the_default() {
        let p = scripted(vec!["3", "x", " 4 "]);
        assert_eq!(p.input("Pick", Some("2"), even).unwrap(), "4");
        assert_eq!(*p.1.borrow(), vec!["Pick [2]:"; 3]);
        let p = scripted(vec![""]);
        assert_eq!(p.input("Pick", Some("2"), even).unwrap(), "2");
    }

    #[test]
    fn non_terminals_get_the_plain_prompt() {
        for (i, e) in [(false, false), (true, false), (false, true)] {
            assert_eq!(
                prompt_kind(i, e),
                PromptKind::Plain,
                "stdin {i}, stderr {e}"
            );
        }
        assert_eq!(prompt_kind(true, true), PromptKind::Styled);
    }
}
