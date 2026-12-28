//! Shared foundation for the harness editors: which harnesses exist, the `axl` path to
//! write, planned edits with diffs and backups, marker blocks, and the manifest.

pub mod antigravity;
pub mod claude_code;
pub mod codex;
pub mod copilot;
pub mod cursor;
pub mod deepseek;
pub mod devin;
pub mod fsutil;
pub mod gemini;
pub mod git_guard;
pub mod goose;
pub mod grok;
pub mod hermes;
pub mod jsonc;
pub mod kiro;
pub mod manifest;
pub mod mcp_json;
pub mod mcp_only;
pub mod openclaw;
pub mod opencode;
pub mod openhands;
pub mod paths;
pub mod qwen;
pub mod statusline;

use std::ffi::OsStr;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use clap::ValueEnum;
use serde::{Deserialize, Serialize};

pub use fsutil::{
    BLOCK_END, BLOCK_START, BlockError, FileEdit, LinkEdit, Plan, apply, remove_block, render_diff,
    upsert_block,
};
pub use manifest::{EntryKind, GitGuardEntry, Manifest, ManifestEntry, StatuslineEntry};
pub use paths::axl_path;

/// The one source of the agent-facing instruction text (Claude Code's SKILL.md and the
/// Codex / OpenCode AGENTS.md blocks).
pub const INSTRUCTIONS: &str = include_str!("instructions.md");

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum Harness {
    ClaudeCode,
    Codex,
    Copilot,
    Opencode,
    Qwen,
    Goose,
    Deepseek,
    Gemini,
    Cursor,
    Grok,
    Kiro,
    Devin,
    Openclaw,
    Openhands,
    Antigravity,
    Hermes,
}

impl Harness {
    pub const ALL: [Harness; 16] = [
        Harness::ClaudeCode,
        Harness::Codex,
        Harness::Copilot,
        Harness::Opencode,
        Harness::Qwen,
        Harness::Goose,
        Harness::Deepseek,
        Harness::Gemini,
        Harness::Cursor,
        Harness::Grok,
        Harness::Kiro,
        Harness::Devin,
        Harness::Openclaw,
        Harness::Openhands,
        Harness::Antigravity,
        Harness::Hermes,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Harness::ClaudeCode => "claude-code",
            Harness::Codex => "codex",
            Harness::Copilot => "copilot",
            Harness::Opencode => "opencode",
            Harness::Qwen => "qwen",
            Harness::Goose => "goose",
            Harness::Deepseek => "deepseek",
            Harness::Gemini => "gemini",
            Harness::Cursor => "cursor",
            Harness::Grok => "grok",
            Harness::Kiro => "kiro",
            Harness::Devin => "devin",
            Harness::Openclaw => "openclaw",
            Harness::Openhands => "openhands",
            Harness::Antigravity => "antigravity",
            Harness::Hermes => "hermes",
        }
    }

    /// True for harnesses axl installs and identifies but never wakes: no hooks, and mail
    /// is read with `fetch_inbox` inside a turn. DeepSeek shares one MCP process across
    /// its chats; OpenClaw gives the MCP server no session or per-request id; Qwen and
    /// Goose have no receiver.
    pub fn pull_only(self) -> bool {
        matches!(
            self,
            Harness::Qwen | Harness::Goose | Harness::Deepseek | Harness::Openclaw
        )
    }

    /// True for harnesses whose hooks deliver mail (during a turn, or with the user's next
    /// prompt) but that axl cannot wake when idle (no receiver, no monitor).
    pub fn never_woken(self) -> bool {
        matches!(
            self,
            Harness::Kiro | Harness::Devin | Harness::Openhands | Harness::Hermes
        )
    }

    /// True when the harness's config directory exists under `home`, or its binary is an
    /// executable file in a `path_env` directory.
    pub fn detect(self, home: &Path, path_env: Option<&OsStr>) -> bool {
        self.detect_with(home, path_env, std::env::var("DSH_HOME").ok().as_deref())
    }

    /// `detect` with `$DSH_HOME` given, for DeepSeek's config directory.
    pub fn detect_with(
        self,
        home: &Path,
        path_env: Option<&OsStr>,
        dsh_home_env: Option<&str>,
    ) -> bool {
        let dir = match self {
            Harness::ClaudeCode => home.join(".claude"),
            Harness::Codex => home.join(".codex"),
            Harness::Copilot => copilot::home_dir(home),
            Harness::Opencode => home.join(".config").join("opencode"),
            Harness::Qwen => home.join(".qwen"),
            Harness::Goose => home.join(".config").join("goose"),
            Harness::Deepseek => deepseek::dsh_home(home, dsh_home_env),
            Harness::Gemini => home.join(".gemini"),
            Harness::Cursor => home.join(".cursor"),
            Harness::Grok => grok::home_dir(home),
            Harness::Kiro => kiro::home_dir(home),
            Harness::Devin => devin::home_dir(home),
            Harness::Openclaw => openclaw::home_dir(home),
            // Agent Canvas (`agent-canvas`), the CLI (`openhands`) or the persistence folder.
            Harness::Openhands => {
                if on_path(path_env, "agent-canvas") {
                    return true;
                }
                openhands::home_dir(home)
            }
            // `~/.gemini` alone is Gemini CLI's: Antigravity's own app data
            // (`~/.gemini/antigravity*`), its global config files, the App, or `agy`.
            Harness::Antigravity => {
                if antigravity::present_in(home) || antigravity_app_installed(home) {
                    return true;
                }
                antigravity::app_data_dir(home)
            }
            Harness::Hermes => hermes::home_dir(home),
        };
        dir.is_dir() || on_path(path_env, self.bin())
    }

    /// The harness's command-line program, as `detect` looks for it on the PATH.
    pub fn bin(self) -> &'static str {
        match self {
            Harness::ClaudeCode => "claude",
            Harness::Codex => "codex",
            Harness::Copilot => "copilot",
            Harness::Opencode => "opencode",
            Harness::Qwen => "qwen",
            Harness::Goose => "goose",
            Harness::Deepseek => "dsh",
            Harness::Gemini => "gemini",
            Harness::Cursor => "cursor",
            Harness::Grok => "grok",
            Harness::Kiro => "kiro-cli",
            Harness::Devin => "devin",
            Harness::Openclaw => "openclaw",
            Harness::Openhands => "openhands",
            Harness::Antigravity => "agy",
            Harness::Hermes => "hermes",
        }
    }
}

/// Whether `bin` is an executable file in a `path_env` directory.
fn on_path(path_env: Option<&OsStr>, bin: &str) -> bool {
    path_env.is_some_and(|p| {
        std::env::split_paths(p).any(|d| {
            std::fs::metadata(d.join(bin))
                .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
                .unwrap_or(false)
        })
    })
}

/// Whether the Antigravity App is installed in `/Applications`, checked only for the real
/// home (`$HOME`), so a test's temporary home never sees the machine's apps.
fn antigravity_app_installed(home: &Path) -> bool {
    std::env::var_os("HOME").is_some_and(|h| Path::new(&h) == home)
        && Path::new(antigravity::APP_BUNDLE).is_dir()
}

/// Matches `axl hook <event>` and `<any path>/axl hook <event>` (path may be quoted),
/// optionally followed by `--harness <name>` where `<name>` is a known harness (the shape
/// `axl install` writes for Codex).
pub fn is_axl_hook_command(cmd: &str) -> Option<crate::hook::Event> {
    // Splits off the last whitespace-separated word: `(rest, word)`.
    fn pop(s: &str) -> Option<(&str, &str)> {
        let s = s.trim_end();
        let (i, ws) = s.char_indices().rev().find(|(_, c)| c.is_whitespace())?;
        Some((&s[..i], &s[i + ws.len_utf8()..]))
    }
    let (mut rest, mut event) = pop(cmd)?;
    // The only argument allowed after the event: `--harness <known harness>`.
    if let Some((before, flag)) = pop(rest)
        && flag == "--harness"
    {
        Harness::from_str(event, false).ok()?;
        (rest, event) = pop(before)?;
    }
    let (prog, hook) = pop(rest)?;
    if hook != "hook" {
        return None;
    }
    let prog = prog.trim().trim_matches(['"', '\'']);
    let base = prog.rsplit('/').next()?;
    if base != "axl" {
        return None;
    }
    crate::hook::Event::from_str(event, true).ok()
}

/// Why a harness editor could not produce a plan.
#[derive(Debug)]
pub enum EditError {
    /// The file is not in a shape the editor can change without rewriting what the user
    /// wrote. `snippet` is what to add by hand.
    NeedsManual {
        file: PathBuf,
        reason: String,
        snippet: String,
    },
    Io(std::io::Error),
}

impl std::fmt::Display for EditError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EditError::NeedsManual {
                file,
                reason,
                snippet,
            } => write!(
                f,
                "manual step needed in {}: {reason}\nadd this yourself:\n{snippet}",
                file.display()
            ),
            EditError::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for EditError {}

impl From<std::io::Error> for EditError {
    fn from(e: std::io::Error) -> Self {
        EditError::Io(e)
    }
}
