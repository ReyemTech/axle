use std::net::SocketAddr;
use std::process::ExitCode;
#[cfg(feature = "server")]
use std::sync::Arc;

#[cfg(feature = "server")]
use axle::clock::{Clock, SystemClock};
#[cfg(feature = "server")]
use axle::config::{Overrides, ServerConfig, backend_from_env};
use axle::domain::TokenId;
#[cfg(feature = "server")]
use axle::service::auth::AuthService;
#[cfg(feature = "server")]
use axle::store::{Store, open_store};
use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};
#[cfg(feature = "server")]
use time::format_description::well_known::Rfc3339;

#[derive(Parser)]
#[command(name = "axl", version = axle::version::VERSION, about = "MCP coordination server")]
struct Cli {
    /// Use this configured server for this one command (see `axl server list`); goes before
    /// the command, e.g. `axl --server home status`
    #[arg(long, value_name = "NAME")]
    server: Option<String>,
    /// Name this scope in this one command's requests (see `axl scope list`)
    #[arg(long, value_name = "NAME")]
    scope: Option<String>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the coordination server (needs DATABASE_URL; see AXL_UI_AUTH for UI sign-in)
    Serve {
        /// Address to listen on; overrides AXL_BIND (default 127.0.0.1:7420)
        #[arg(long)]
        bind: Option<SocketAddr>,
        /// Sign UI requests in by this header (set by an auth proxy such as oauth2-proxy)
        /// instead of the admin secret; overrides AXL_TRUSTED_HEADER. Only safe when the
        /// proxy strips the header from client requests.
        #[arg(long, value_name = "NAME")]
        trusted_header: Option<String>,
        /// Which parts run: web (the API, MCP, UI and event streams), worker (background
        /// work, probes and metrics only) or all (both; the default). api is an alias of
        /// web. Overrides AXL_ROLE.
        #[arg(long, value_name = "ROLE")]
        role: Option<String>,
    },
    /// Stdio MCP bridge a harness spawns per session (reads AXL_TOKEN or ~/.axl/token,
    /// AXL_SERVER_URL, AXL_PROJECT)
    Bridge {
        /// The harness this session runs in, e.g. claude-code, codex, copilot, opencode, gemini, cursor, grok, kiro, devin, antigravity, qwen, goose, deepseek, openclaw
        #[arg(long)]
        harness: String,
    },
    /// Claude Code, Codex, Copilot CLI, Gemini CLI, Cursor, Grok Build, Kiro CLI, Devin CLI, Antigravity or OpenHands hook: reads hook JSON on stdin and prints hook JSON on stdout.
    /// Always exits 0 (fail-open); problems are one line on stderr. Codex, Copilot, Gemini, Cursor, Grok, Kiro, Devin, Antigravity and OpenHands commands
    /// add their matching `--harness` value. `rewake` exits 2 when it
    /// wakes an idle Claude Agent SDK session.
    Hook {
        /// session-start | user-prompt-submit | pre-tool-use | post-tool-use | stop | session-end |
        /// notification | pre-compact | subagent-start | subagent-stop | rewake (anything else
        /// is ignored)
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Start Claude Code on one of this machine's accounts: `--account <name>` sets
    /// CLAUDE_CONFIG_DIR to that account's dir (see `axl account`); every other argument
    /// goes to `claude`
    Claude {
        /// `--account <name>` and the arguments for Claude Code
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Several subscription accounts per harness on this machine: add (signs in with the
    /// harness's own login), list, remove, default
    Account(axle::cli::account::AccountArgs),
    /// Start Codex so Axle can wake it when the managed app-server daemon is not available:
    /// runs `codex app-server --listen ws://127.0.0.1:<port>` and `codex --remote <url>
    /// [args…]`. Only -c/--config flags also go to the app-server. Refused under Conductor
    /// and T3 Code. `--account <name>` runs it on that account's CODEX_HOME (see `axl account`)
    Codex {
        /// Arguments for the Codex TUI
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Start the GitHub Copilot CLI so Axle can wake it: runs `copilot --ui-server --port
    /// <free> [args…]` and exports AXL_COPILOT_SERVER (Copilot 1.0.100+; older versions start
    /// plain, with hooks only). The server is unauthenticated loopback while it runs
    Copilot {
        /// Arguments for the Copilot CLI
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Start OpenCode in an Axle-managed session so Axle can wake the chat (requires OpenCode 2.0.0+)
    Opencode {
        /// Arguments for the OpenCode TUI
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Start Gemini CLI with an initial Axle session setup prompt
    Gemini {
        /// Arguments for Gemini CLI
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Wait for this session's next wake and print it: the receiver an agent (or an
    /// asyncRewake hook) runs in harnesses Axle cannot wake from outside
    Watch(axle::cli::watch::WatchArgs),
    /// Run this repository's guardrail rules (.axle/rules.toml) on the branch's diff and its
    /// acceptance specs (.axle/specs); exits 1 when a rule blocks with no --reason or a spec fails
    #[command(args_conflicts_with_subcommands = true)]
    Check(axle::cli::check::CheckArgs),
    /// Prepare task worktrees: `axl worktree add <short id>` creates one with the ignored
    /// files .worktreeinclude selects copied and worktree.shared_dirs symlinked;
    /// `axl worktree cleanup preview|run` removes finished ones
    Worktree(axle::cli::worktree::WorktreeArgs),
    /// The git pre-commit and pre-push guards `axl install --git-guard` installs: warn when
    /// staged files are reserved by other live work in the project, or when another agent's
    /// follow-up is fixing this branch's PR. Always exits 0 (never blocks a commit or push)
    Guard {
        /// pre-commit or pre-push (anything else is ignored)
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// What Claude Code's statusline runs after `axl install --statusline`: prints your own
    /// statusline unchanged and passes the rate-limit windows and the context in use to Axle.
    /// `axl statusline -- <command>` runs <command> as your line instead of the one the
    /// install manifest recorded
    #[command(hide = true)]
    Statusline {
        /// `--` and the statusline command to run (optional)
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
    /// Connect this machine to an Axle server: with a one-time code, or by approving in the
    /// browser
    Login {
        /// Server URL (default: AXL_SERVER_URL, then ~/.axl/config.toml, then localhost)
        #[arg(value_name = "URL")]
        url: Option<String>,
        /// The server URL as a flag (same as the positional URL; kept for older scripts)
        #[arg(long = "url", value_name = "URL", conflicts_with = "url", hide = true)]
        url_flag: Option<String>,
        /// One-time code from the web UI (XXXXX-XXXXX)
        #[arg(long)]
        code: Option<String>,
        /// Print the approval URL instead of opening a browser
        #[arg(long)]
        no_browser: bool,
        /// Switch to a different server than the one this machine is connected to
        #[arg(long)]
        force: bool,
        /// Name this machine (the host part of its agents' labels) instead of asking
        #[arg(long, value_name = "NAME")]
        host: Option<String>,
        /// Ask nothing: take the suggested machine name
        #[arg(long)]
        yes: bool,
    },
    /// Set up this machine: connect to a server (or run one locally), then configure every
    /// detected harness (Claude Code, Codex, OpenCode)
    Install {
        /// Connect to this server, logging in first if this machine has no token for it
        #[arg(long, value_name = "URL", conflicts_with = "local")]
        server: Option<String>,
        /// One-time code from the web UI (XXXXX-XXXXX), used with --server
        #[arg(long, requires = "server")]
        code: Option<String>,
        /// Only configure this harness (repeatable)
        #[arg(long, value_enum, value_name = "NAME")]
        harness: Vec<axle::install::Harness>,
        /// Run the server on this machine as a background service
        #[arg(long)]
        local: bool,
        /// Print the planned changes as a diff and write nothing
        #[arg(long)]
        dry_run: bool,
        /// Ask nothing: without a configured server or --server, use local mode
        #[arg(long)]
        yes: bool,
        /// Switch to --server even if this machine is connected to another server
        #[arg(long, requires = "server")]
        force: bool,
        /// Port for the local service (implies --local)
        #[arg(long, value_name = "PORT", conflicts_with = "server")]
        port: Option<u16>,
        /// Name this machine (the host part of its agents' labels) instead of asking
        #[arg(long, value_name = "NAME")]
        host: Option<String>,
        /// Only install the git pre-commit and pre-push guards in the current repository (they
        /// warn when staged files are reserved by other live work, or when another agent's
        /// follow-up is fixing the branch's PR; they never block a commit or push)
        #[arg(
            long,
            conflicts_with_all = ["server", "code", "local", "port", "harness", "force", "host", "codex_launcher"]
        )]
        git_guard: bool,
        /// Only set up the Claude Code statusline reader (opt-in): Claude Code's statusline
        /// runs through `axl statusline`, which prints your own line unchanged and passes the
        /// 5-hour and weekly limits to Axle for autonomy
        #[arg(
            long,
            conflicts_with_all = ["server", "code", "local", "port", "harness", "force", "host", "git_guard", "codex_launcher"]
        )]
        statusline: bool,
        /// Turn on remote control for Codex's app-server daemon without asking
        /// (`codex app-server daemon enable-remote-control`), so Axle can wake idle Codex
        /// sessions. `axl uninstall` turns it off again
        #[arg(long)]
        codex_remote_control: bool,
        /// Add a `cx` shell function that starts Codex with Axle's opening prompt.
        #[arg(long)]
        codex_launcher: bool,
        /// Only re-apply this axl's config to the harnesses `axl install` already set up
        /// (as recorded in ~/.axl/install-manifest.json). Never logs in, never starts a local
        /// server, never asks; does nothing when nothing is installed. `axl upgrade` runs it
        #[arg(
            long,
            conflicts_with_all = [
                "server", "code", "local", "port", "harness", "force", "host", "git_guard",
                "statusline", "codex_remote_control", "codex_launcher",
            ]
        )]
        refresh: bool,
    },
    /// Undo `axl install`: remove what it added to each harness (optionally also the local
    /// service and this machine's token)
    Uninstall {
        /// Only undo this harness (repeatable)
        #[arg(long, value_enum, value_name = "NAME")]
        harness: Vec<axle::install::Harness>,
        /// Also stop and remove the local background service (the database is kept)
        #[arg(long)]
        service: bool,
        /// With --service: also delete the local database
        #[arg(long, requires = "service")]
        purge: bool,
        /// Revoke this machine's token on the server and forget it
        #[arg(long)]
        revoke: bool,
        /// Only remove the git pre-commit guards `axl install --git-guard` installed (a full
        /// uninstall removes them too)
        #[arg(long, conflicts_with_all = ["harness", "service", "purge", "revoke"])]
        git_guard: bool,
        /// Only put back the Claude Code statusline `axl install --statusline` wrapped (a
        /// full uninstall puts it back too)
        #[arg(long, conflicts_with_all = ["harness", "service", "purge", "revoke", "git_guard"])]
        statusline: bool,
        /// On a fleet node: do not wait for its active runs to finish before removing the
        /// node service (a full uninstall drains the node and waits by default)
        #[arg(long, conflicts_with_all = ["harness", "git_guard", "statusline"])]
        force: bool,
    },
    /// Forget this machine's token (optionally revoking it on the server)
    Logout {
        /// Also revoke the token on the server
        #[arg(long)]
        revoke: bool,
    },
    /// Run this machine as an Axle fleet node: enroll it, then take queued runs and work each
    /// with Claude Code or Codex
    Node {
        #[command(subcommand)]
        command: axle::cli::node::NodeCommand,
    },
    /// Review pull requests for Axle: claim local review jobs, run Codex or Claude on a clean
    /// checkout of each head, and post the findings as receipts
    Reviewer(axle::cli::reviewer::ReviewerArgs),
    /// Run the server in the background: a launchd agent (macOS) or systemd user unit (Linux)
    Service {
        #[command(subcommand)]
        command: ServiceCommand,
    },
    /// Show whether this machine is connected: server, token, local service, each harness
    Status,
    /// Check this machine can do agent work: git, harness CLIs and their sign-in, gh, free
    /// disk, the current repository's tools, the server and token, and harness CLI versions
    /// (exits 1 when a check fails; warnings do not)
    Doctor,
    /// Upgrade axl the way it was installed (Homebrew, the shell installer, cargo); asks
    /// before running anything
    Upgrade {
        /// Run the upgrade command without asking
        #[arg(long)]
        yes: bool,
        /// Do not run `axl install --refresh` with the new axl afterwards (also
        /// AXL_NO_INSTALL=1)
        #[arg(long)]
        no_install: bool,
    },
    /// Run database migrations (needs DATABASE_URL)
    Migrate,
    /// Write the man pages (`axl.1` and one per command) into a folder; the release runs it
    #[command(hide = true)]
    Man {
        /// The folder to write them into (created when missing)
        #[arg(long, value_name = "DIR")]
        out: std::path::PathBuf,
    },
    /// The database: back it up
    Db {
        #[command(subcommand)]
        command: DbCommand,
    },
    /// This machine's name: the host part of every agent label
    Host {
        #[command(subcommand)]
        command: HostCommand,
    },
    /// The servers this machine can talk to: list, add, switch
    Server {
        #[command(subcommand)]
        command: ServerCommand,
    },
    /// The scopes the server grants this machine's token: list, choose, bind a repository
    Scope {
        #[command(subcommand)]
        command: ScopeCommand,
    },
    /// Manage this folder's project
    Project {
        #[command(subcommand)]
        command: ProjectCommand,
    },
    /// Connect the server to GitHub as the owner: create a GitHub App, store a token, see
    /// which credential serves each repository
    Github {
        #[command(subcommand)]
        command: GithubCommand,
    },
    /// Subscribe the server to agent context sources (GitHub repos of skills and plugins) as
    /// the owner. Code a source runs waits for the owner's approval
    Sources {
        #[command(subcommand)]
        command: SourcesCommand,
        /// Print the server's answer as JSON
        #[arg(long, global = true)]
        json: bool,
        /// Print the owner-approval URL instead of opening a browser
        #[arg(long, global = true)]
        no_browser: bool,
    },
    /// Subscribe the server to extension registries (GitHub repos with an
    /// axle-registry.toml) as the owner. Adding one installs nothing
    Registry {
        #[command(subcommand)]
        command: RegistryCommand,
        /// Print the server's answer as JSON
        #[arg(long, global = true)]
        json: bool,
        /// Print the owner-approval URL instead of opening a browser
        #[arg(long, global = true)]
        no_browser: bool,
    },
    /// Inspect and retry durable background effects as the owner.
    Effects {
        #[command(subcommand)]
        command: EffectsCommand,
        /// Print the server's answer as JSON.
        #[arg(long, global = true)]
        json: bool,
        /// Print the owner-approval URL instead of opening a browser.
        #[arg(long, global = true)]
        no_browser: bool,
    },
    /// Manage agent bearer tokens (needs DATABASE_URL)
    Token {
        #[command(subcommand)]
        command: TokenCommand,
    },
    /// Tell Axle a version was released or deployed, so the tasks it ships move to Released
    /// or Deployed (signed webhook with AXL_DELIVERY_URL and AXL_DELIVERY_SECRET, else this
    /// machine's agent token)
    Report {
        #[command(subcommand)]
        command: ReportCommand,
    },
    /// The delivery engine's decision log, shadow comparisons and rule owners (this
    /// machine's agent token; set-rule needs AXL_ADMIN_SECRET)
    Engine {
        #[command(subcommand)]
        command: EngineCommand,
    },
    /// Inspect the retained decision history for a task or session
    Wake {
        #[command(subcommand)]
        command: WakeCommand,
    },
    /// Validate config files; bind and sync the workspace config repo as the owner
    Config {
        #[command(subcommand)]
        command: ConfigCommand,
    },
    /// Token usage maintenance (needs DATABASE_URL)
    Usage {
        #[command(subcommand)]
        command: UsageCommand,
    },
    /// The stats rollups behind the usage and metrics pages (needs DATABASE_URL)
    Stats {
        #[command(subcommand)]
        command: StatsCommand,
    },
    /// Move all Axle data to another server: this machine's local server to a server URL, a
    /// server URL to this machine's local service, or server to server. The source is kept.
    Move {
        /// Where the data is now: `local` (this machine's local server) or a server URL
        #[arg(long, value_name = "local|URL")]
        from: Option<String>,
        /// Where it goes: a server URL, or `local` (this machine's local service)
        #[arg(long, value_name = "URL|local")]
        to: Option<String>,
        /// Ask nothing: move, then point this machine at the target
        #[arg(long)]
        yes: bool,
        /// With --from local: stop the local service after the move (its database is kept)
        #[arg(long)]
        stop_source: bool,
        /// Print the owner-approval URL instead of opening a browser
        #[arg(long)]
        no_browser: bool,
        /// Merge into a target that already holds data: rows that are the same on both sides
        /// (a project's key, a token, an agent) are matched, the rest is added
        #[arg(long)]
        merge: bool,
        /// With --merge: show what the merge would do, and write nothing
        #[arg(long, requires = "merge")]
        dry_run: bool,
    },
}

#[derive(Subcommand)]
enum DbCommand {
    /// Write a consistent copy of the SQLite database to PATH: from DATABASE_URL when it is
    /// set, else downloaded from the current server as the owner (AXL_ADMIN_SECRET, or an
    /// approval in the browser). Never overwrites PATH
    Backup {
        /// Where to write the backup (must not exist)
        path: std::path::PathBuf,
        /// Print the owner-approval URL instead of opening a browser
        #[arg(long)]
        no_browser: bool,
    },
}

#[derive(Subcommand)]
enum EngineCommand {
    /// What the engine decided and did, newest first
    Activity {
        /// owner/name
        #[arg(long)]
        repo: Option<String>,
        #[arg(long)]
        pr: Option<i64>,
        #[arg(long)]
        rule: Option<String>,
        /// pending, done, failed or skipped
        #[arg(long)]
        outcome: Option<String>,
        #[arg(long)]
        limit: Option<u32>,
        /// The `more: --cursor` value the page before printed
        #[arg(long)]
        cursor: Option<String>,
    },
    /// What an embedder's recorded-only rules would have done
    Shadow {
        #[arg(long)]
        repo: Option<String>,
        #[arg(long)]
        rule: Option<String>,
        #[arg(long)]
        limit: Option<u32>,
        #[arg(long)]
        cursor: Option<String>,
    },
    /// Each rule and who acts for it (the owner's defaults, or a project's settings)
    Rules {
        /// A project key, e.g. github.com/acme/web
        #[arg(long)]
        project: Option<String>,
    },
    /// Set who acts for an embedder's rule: engine or shadow (needs AXL_ADMIN_SECRET)
    SetRule {
        rule: String,
        #[arg(value_parser = ["engine", "shadow"])]
        owner: String,
        /// Set it in this project's settings instead of the owner's defaults
        #[arg(long)]
        project: Option<String>,
    },
}

#[derive(Subcommand)]
enum WakeCommand {
    /// Explain recent wake decisions for a task or session
    Explain {
        #[arg(long, conflicts_with = "session")]
        task: Option<String>,
        #[arg(long)]
        session: Option<String>,
        #[arg(long, default_value_t = 50)]
        limit: u32,
    },
}

#[derive(Subcommand)]
enum ConfigCommand {
    /// Validate a local axle.toml or .axle/config.toml with this server
    Validate { path: Option<std::path::PathBuf> },
    /// Bind the workspace config repo (owner/repo holding axle.toml) and sync it once
    Bind {
        /// owner/repo
        repo: String,
        /// The branch to follow (default: the repository's default branch)
        #[arg(long)]
        branch: Option<String>,
        /// Apply gated keys and locks from its merges without owner approval
        #[arg(long)]
        trust_merges: bool,
        #[command(flatten)]
        owner: ConfigOwnerFlags,
    },
    /// The bound repo, the commit in force and the last sync's result
    Status {
        #[command(flatten)]
        owner: ConfigOwnerFlags,
    },
    /// Read the bound branch's head now
    Sync {
        #[command(flatten)]
        owner: ConfigOwnerFlags,
    },
}

#[derive(clap::Args)]
struct ConfigOwnerFlags {
    /// Print the server's answer as JSON
    #[arg(long)]
    json: bool,
    /// Print the owner-approval URL instead of opening a browser
    #[arg(long)]
    no_browser: bool,
}

#[derive(Subcommand)]
enum ReportCommand {
    /// A version was released: `axl report released v1.4.2 --task axl-4deae8e3`
    Released {
        /// The released version (A-Z a-z 0-9 . _ + / -, at most 128)
        version: String,
        /// A merge commit the release ships (7 to 40 hex); tasks merged as it move
        #[arg(long)]
        sha: Option<String>,
        /// The release page (https)
        #[arg(long)]
        url: Option<String>,
        /// A task the release ships (task id or axl- short id); repeat for more
        #[arg(long = "task")]
        tasks: Vec<String>,
        /// The project key (default: AXL_PROJECT, .axl, or the git origin)
        #[arg(long)]
        project: Option<String>,
        /// Exit 0 on any Axle error, with one stderr line (for scripts)
        #[arg(long)]
        soft: bool,
    },
    /// A version (or merge SHA) was deployed: `axl report deployed production v1.4.2`
    Deployed {
        /// The environment (A-Z a-z 0-9 . _ -, at most 64)
        environment: String,
        /// A released version, or a merge commit SHA (7 to 40 hex)
        version: String,
        /// The deploy run or page (https)
        #[arg(long)]
        url: Option<String>,
        /// The project key (default: AXL_PROJECT, .axl, or the git origin)
        #[arg(long)]
        project: Option<String>,
        /// Exit 0 on any Axle error, with one stderr line (for scripts)
        #[arg(long)]
        soft: bool,
    },
}

#[derive(Subcommand)]
enum UsageCommand {
    /// Recompute stored costs with the current price table (built-in, plus AXL_PRICES_FILE)
    Reprice {
        /// Only records at or after this time: YYYY-MM-DD (UTC) or RFC 3339
        #[arg(long)]
        since: Option<String>,
        /// Only records that have no price yet
        #[arg(long)]
        unpriced: bool,
    },
}

#[derive(Subcommand)]
enum StatsCommand {
    /// Recompute a rollup from the raw rows: every hour that received rows since --since, or
    /// all of it. Safe while the server runs (writers wait for it)
    Rebuild {
        /// The rollup to rebuild (default: every one). Known: usage, task_flow, ci_episodes
        #[arg(long)]
        domain: Option<String>,
        /// Only the hours holding rows received at or after this time: YYYY-MM-DD (UTC) or
        /// RFC 3339
        #[arg(long)]
        since: Option<String>,
    },
}

#[derive(Subcommand)]
enum HostCommand {
    /// Print this machine's name and where it comes from
    Show,
    /// Rename this machine: its agents move to the new name with their history (the owner
    /// approves in the browser, or set AXL_ADMIN_SECRET); restart the harnesses afterwards
    Rename {
        /// The new name: letters, digits and . _ : @ - (at most 64)
        name: String,
        /// Print the owner-approval URL instead of opening a browser
        #[arg(long)]
        no_browser: bool,
        /// Take the name back from a machine that was renamed away from it: its old agents
        /// stop answering to the name (their history stays). Refused while another machine
        /// still uses the name
        #[arg(long)]
        reclaim: bool,
    },
}

#[derive(Subcommand)]
enum ServerCommand {
    /// List the configured servers; `*` marks the one this command would use
    List,
    /// Add a named server (connect it with `axl --server <name> login`)
    Add {
        /// Letters, digits and . _ - (its token is ~/.axl/tokens/<name>)
        name: String,
        /// The server URL, http:// or https://
        url: String,
    },
    /// Make a server the current one, for later commands, bridges and hooks
    Use { name: String },
}

#[derive(Subcommand)]
enum ScopeCommand {
    /// List the scopes the server grants this machine's token; `*` marks the one in use
    List,
    /// Name this scope in the server's requests from now on
    Use { name: String },
    /// Bind the current repository to the server and this scope (in ~/.axl/projects.toml),
    /// so its sessions use them whatever the current server is
    Bind { name: String },
}

#[derive(Subcommand)]
enum ProjectCommand {
    /// Pin this folder to a project key: writes `.axl` in the git top level (else here)
    Pin {
        /// The project key, e.g. github.com/acme/web-app
        #[arg(required_unless_present = "show", conflicts_with = "show")]
        key: Option<String>,
        /// Print the key a session started here would use, and where it comes from
        #[arg(long)]
        show: bool,
    },
}

#[derive(Subcommand)]
enum ServiceCommand {
    /// Install the service and start it (also at login)
    Install {
        /// Port to listen on (default 7420, or the one saved by an earlier install)
        #[arg(long, conflicts_with_all = ["node", "reviewer"])]
        port: Option<u16>,
        /// The fleet node daemon's unit (`axl node run`) instead of the server's
        #[arg(long)]
        node: bool,
        /// The local review worker's unit (`axl reviewer`) instead of the server's
        #[arg(long, conflicts_with = "node")]
        reviewer: bool,
    },
    /// Stop and remove the service; the database is kept
    Uninstall {
        /// Also delete ~/.axl/axl.db
        #[arg(long, conflicts_with_all = ["node", "reviewer"])]
        purge: bool,
        /// The fleet node daemon's unit instead of the server's
        #[arg(long)]
        node: bool,
        /// The local review worker's unit (`axl reviewer`) instead of the server's
        #[arg(long, conflicts_with = "node")]
        reviewer: bool,
    },
    Start {
        /// The fleet node daemon's unit instead of the server's
        #[arg(long)]
        node: bool,
        /// The local review worker's unit (`axl reviewer`) instead of the server's
        #[arg(long, conflicts_with = "node")]
        reviewer: bool,
    },
    Stop {
        /// The fleet node daemon's unit instead of the server's
        #[arg(long)]
        node: bool,
        /// The local review worker's unit (`axl reviewer`) instead of the server's
        #[arg(long, conflicts_with = "node")]
        reviewer: bool,
    },
    Restart {
        /// The fleet node daemon's unit instead of the server's
        #[arg(long)]
        node: bool,
        /// The local review worker's unit (`axl reviewer`) instead of the server's
        #[arg(long, conflicts_with = "node")]
        reviewer: bool,
    },
    Status {
        /// The fleet node daemon's unit instead of the server's
        #[arg(long)]
        node: bool,
        /// The local review worker's unit (`axl reviewer`) instead of the server's
        #[arg(long, conflicts_with = "node")]
        reviewer: bool,
    },
    /// Print the end of ~/.axl/logs/axl.log (with --node, ~/.axl/logs/node.log; with
    /// --reviewer, ~/.axl/logs/reviewer.log)
    Logs {
        /// The fleet node daemon's log instead of the server's
        #[arg(long)]
        node: bool,
        /// The local review worker's unit (`axl reviewer`) instead of the server's
        #[arg(long, conflicts_with = "node")]
        reviewer: bool,
    },
}

#[derive(Subcommand)]
enum SourcesCommand {
    /// Subscribe to owner/repo[@ref][:path] at the ref's current commit (default: the default
    /// branch). Again on a subscribed repo: move it to the new ref and path, set its mode and
    /// widen where it applies
    #[command(group(clap::ArgGroup::new("scope").required(true).args(["all", "workspace", "project"])))]
    Add {
        /// owner/repo, optionally @branch, @tag or @sha, and :path to a subdirectory
        spec: String,
        /// auto: serve skills, ask before installing anything that runs code; serve: skills
        /// only; install: install the plugin once approved
        #[arg(long, default_value = "auto", value_parser = ["auto", "serve", "install"])]
        mode: String,
        /// For all my projects (the same as --workspace until workspaces have members)
        #[arg(long)]
        all: bool,
        /// For every project in this workspace
        #[arg(long)]
        workspace: bool,
        /// For this project (its key, e.g. github.com/acme/web); repeat for several
        #[arg(long, value_name = "KEY")]
        project: Vec<String>,
        /// On a subscribed repo: set where it applies to exactly these projects instead of
        /// widening it (narrowing to projects also turns auto-install off)
        #[arg(long)]
        replace: bool,
    },
    /// The sources, with config files' read-only ones: ref, commit, mode, policy and where each applies
    List,
    /// Read a source again: an auto source at its ref's head, a pin or review source at its
    /// commit (a review source says when a newer commit waits for review)
    Refresh { repo: String },
    /// Unsubscribe from owner/repo
    Remove { repo: String },
    /// Read owner/repo[@ref][:path] as a source would, and save nothing: the skills found and
    /// what was dropped, to check a layout after pushing it to a branch
    Validate { spec: String },
    /// Turn owner/repo, or with --skill one skill, off for one project. A source the
    /// workspace repo's axle.toml locks keeps serving
    Disable(SwitchArgs),
    /// Turn owner/repo, or with --skill one skill, back on for one project
    Enable(SwitchArgs),
}

#[derive(clap::Args)]
struct SwitchArgs {
    /// owner/repo of a subscribed source
    repo: String,
    /// Only this skill (its name), not the whole source
    #[arg(long, value_name = "NAME")]
    skill: Option<String>,
    /// The project's key (default: the project of the current directory)
    #[arg(long, value_name = "KEY")]
    project: Option<String>,
}

#[derive(Subcommand)]
enum RegistryCommand {
    /// Subscribe to owner/repo[@rev]: read axle-registry.toml at that commit, validate it
    /// and store its entries (untrusted until approved). Again on a subscribed registry:
    /// read it at the new revision and turn it back on
    Add {
        /// owner/repo, optionally @branch, @tag or @sha (default: the default branch)
        repo: String,
    },
    /// The subscribed registries, their commit and entries
    List,
    /// Read a registry again at the revision it was added at
    Refresh { repo: String },
    /// The registry's kill switch: it stays subscribed, nothing from it runs
    Disable { repo: String },
    /// Unsubscribe; its history stays
    Remove { repo: String },
    /// A new signing secret for the registry's remote fact and action calls, shown once;
    /// the old one stops working
    Secret { repo: String },
}

#[derive(Subcommand)]
enum EffectsCommand {
    /// List stuck and dead effects in this server scope
    List,
    /// Requeue a dead effect by its ID; its handler rechecks current state
    Retry { id: String },
}

#[derive(Subcommand)]
enum GithubCommand {
    /// The GitHub App Axle reads and writes as
    App {
        #[command(subcommand)]
        command: GithubAppCommand,
    },
    /// Per project repository: which credential reads and which writes, the permissions it
    /// lacks, its rate limit, webhook health and the last observe
    Status {
        /// Print the server's answer as JSON
        #[arg(long)]
        json: bool,
        /// Print the owner-approval URL instead of opening a browser
        #[arg(long)]
        no_browser: bool,
    },
    /// Store a fine-grained token: opens GitHub's token form pre-filled with what Axle needs,
    /// reads the token hidden (or from stdin), and has the server check it against every
    /// project repository and store it sealed
    Token {
        /// The write token (merges, review requests, retargets) instead of the read token
        #[arg(long)]
        merge: bool,
        /// With --merge: also ask for Workflows: write (PRs that change workflow files)
        #[arg(long, requires = "merge")]
        workflows: bool,
        /// The organization that owns the repositories (the form's resource owner)
        #[arg(long, value_name = "ORG")]
        org: Option<String>,
        /// Read the token from stdin instead of a hidden prompt (for scripts)
        #[arg(long)]
        token_stdin: bool,
        /// Check the token, then print it as an env line instead of storing it
        #[arg(long)]
        print: bool,
        /// Print the URLs instead of opening a browser
        #[arg(long)]
        no_browser: bool,
    },
    /// The repositories of the GitHub App's installations, as projects
    Repos {
        #[command(subcommand)]
        command: GithubReposCommand,
    },
    /// Revoke a stored GitHub credential by id (see `axl github status`)
    Revoke {
        id: uuid::Uuid,
        /// Print the owner-approval URL instead of opening a browser
        #[arg(long)]
        no_browser: bool,
    },
}

#[derive(Subcommand)]
enum GithubReposCommand {
    /// List every bound installation's repositories and record them as projects: new
    /// repositories become projects, an agent's project of the same repository is linked,
    /// and repositories no longer listed are marked no longer visible (never deleted).
    Sync {
        /// Only this installation (its id).
        #[arg(long, value_name = "ID")]
        installation: Option<String>,
        /// Print the server's JSON answer.
        #[arg(long)]
        json: bool,
        /// Print the approval page instead of opening a browser.
        #[arg(long)]
        no_browser: bool,
    },
}

#[derive(Subcommand)]
enum GithubAppCommand {
    /// Register a GitHub App from Axle's manifest: opens GitHub with the permissions,
    /// events and webhook URL filled in, stores the App's secrets on the server (or prints
    /// them), then opens the App's Install page
    Create {
        /// Create the App under this organization instead of your user
        #[arg(long, value_name = "ORG")]
        org: Option<String>,
        /// The App's name (unique on GitHub; default "Axle <org>" or "Axle bot")
        #[arg(long, value_name = "NAME")]
        name: Option<String>,
        /// Where GitHub delivers webhooks (default: the server's AXL_GITHUB_WEBHOOK_URL, else
        /// AXL_PUBLIC_URL, else this server's URL, plus /v1/forge/github/webhook)
        #[arg(long, value_name = "URL")]
        webhook_url: Option<String>,
        /// Also ask for Workflows: write (PRs that change workflow files)
        #[arg(long)]
        workflows: bool,
        /// Print the App ID, private key and webhook secret as env lines instead of storing
        /// them on the server
        #[arg(long)]
        print: bool,
        /// Print the URLs instead of opening a browser
        #[arg(long)]
        no_browser: bool,
        /// Create another App even though the server already has one (without it, create
        /// checks the existing App with `axl github app sync`)
        #[arg(long = "new")]
        new_app: bool,
    },
    /// Bring the server's GitHub App in line with Axle's manifest: pushes webhook URL and
    /// secret drift, then opens the App's Permissions & events page and each installation's
    /// page to accept, for what GitHub's API cannot change. Exits 3 while out of sync
    Sync {
        /// Change nothing and open nothing; exit 0 in sync, 3 on drift
        #[arg(long)]
        check: bool,
        /// The webhook URL to keep (default the server's AXL_GITHUB_WEBHOOK_URL, else
        /// AXL_PUBLIC_URL plus /v1/forge/github/webhook)
        #[arg(long, value_name = "URL")]
        webhook_url: Option<String>,
        /// Print the URLs instead of opening a browser
        #[arg(long)]
        no_browser: bool,
    },
}

#[derive(Subcommand)]
enum TokenCommand {
    /// Create a token and print it (shown only this once)
    Create {
        #[arg(long)]
        label: String,
    },
    /// List tokens: id, label, created, last used, revoked
    List,
    /// Revoke a token by id
    Revoke { id: TokenId },
    /// List the scopes a token is granted: id and name
    Scopes { id: TokenId },
    /// Grant a token a scope (by name or id), so it may act there
    Grant { id: TokenId, scope: String },
    /// Take a scope (by name or id) from a token; its last scope is refused
    Ungrant { id: TokenId, scope: String },
}

type CliResult = Result<(), Box<dyn std::error::Error>>;

/// The configured server URL (`AXL_SERVER_URL`, then `~/.axl/config.toml`, then localhost).
fn configured_server() -> Result<String, Box<dyn std::error::Error>> {
    let home = home_dir()?;
    // The command itself reports a broken config; the version check stays quiet about it.
    let (url, _warning) = axle::client::resolve_server_url_with_warning(
        std::env::var("AXL_SERVER_URL").ok().as_deref(),
        &axle::client::AxlDir::new(&home),
    );
    Ok(url)
}

fn main() -> ExitCode {
    let mut runtime = tokio::runtime::Builder::new_multi_thread();
    runtime.enable_all();
    // Only `axl serve` sizes its runtime; a bad value is left for `ServerConfig` to report.
    // The thin build execs `axl-server` for `serve`, which inherits the variable and applies it.
    #[cfg(feature = "server")]
    if let Ok(Some(n)) = axle::config::worker_threads_from_env()
        && matches!(
            Cli::try_parse().map(|c| c.command),
            Ok(Command::Serve { .. })
        )
    {
        runtime.worker_threads(n as usize);
    }
    runtime
        .build()
        .expect("build the tokio runtime")
        .block_on(run())
}

async fn run() -> ExitCode {
    // Hooks run inside the harness, where exit 2 blocks the user's prompt: bypass clap
    // (whose usage errors exit 2) and never exit non-zero.
    if std::env::args().nth(1).as_deref() == Some("hook") {
        std::panic::set_hook(Box::new(|_| {
            use std::io::Write;
            let _ = writeln!(std::io::stderr(), "axl hook: internal error");
        }));
        let event = std::env::args()
            .nth(2)
            .and_then(|a| <axle::hook::Event as clap::ValueEnum>::from_str(&a, true).ok());
        if event == Some(axle::hook::Event::Rewake) {
            // The asyncRewake waiter: exit 2 wakes the idle session, anything else is 0.
            std::process::exit(rewake_hook().await);
        }
        if let Some(event) = event {
            let rest: Vec<String> = std::env::args().skip(3).collect();
            hook(event, axle::hook::Harness::from_args(&rest)).await;
        }
        std::process::exit(0);
    }
    // The git guard runs inside `git commit`: like a hook, it never exits non-zero.
    if std::env::args().nth(1).as_deref() == Some("guard") {
        std::panic::set_hook(Box::new(|_| {
            use std::io::Write;
            let _ = writeln!(
                std::io::stderr(),
                "axl guard: internal error; warning only, git continues"
            );
        }));
        match std::env::args().nth(2).as_deref() {
            Some("pre-commit") => guard_run(false).await,
            Some("pre-push") => guard_run(true).await,
            _ => {}
        }
        std::process::exit(0);
    }
    // The statusline runs inside Claude Code's UI: print the user's own line whatever
    // happens to Axle's side, and exit with its status.
    if std::env::args().nth(1).as_deref() == Some("statusline") {
        std::process::exit(statusline());
    }
    // The top-level help lists the commands in sections (`axle::cli::help`).
    let matches = axle::cli::help::grouped(Cli::command()).get_matches();
    let cli = match Cli::from_arg_matches(&matches) {
        Ok(cli) => cli,
        Err(e) => e.exit(),
    };
    // A thin `axl` (no `server` feature) runs the server's commands in `axl-server`.
    #[cfg(not(feature = "server"))]
    if let Some(cmd) = server_command(&cli.command) {
        axle::cli::forward::exec_server(cmd);
    }
    if let Some(name) = &cli.server
        && let Ok(home) = home_dir()
        && let Some(e) = axle::cli::server::check_selected_server(&home, name)
    {
        eprintln!("axl: {e}");
        return ExitCode::FAILURE;
    }
    axle::client::select_for_process(axle::client::Selection {
        server: cli.server.map(|s| s.trim().to_string()),
        scope: cli.scope.map(|s| s.trim().to_string()),
    });
    let result = match cli.command {
        Command::Bridge { harness } => {
            axle::bridge::run(&harness, stop_signal()).await;
            // Exit now: a pending blocking read of stdin would otherwise hold up runtime
            // shutdown after a signal. The bridge fails open, so this is always success.
            std::process::exit(0);
        }
        Command::Claude { args } => return axle::cli::claude::run(args).await,
        Command::Account(args) => return axle::cli::account::run(args).await,
        Command::Codex { args } => {
            return axle::cli::codex::run(args, std::env::var_os("PATH")).await;
        }
        Command::Copilot { args } => {
            return axle::cli::copilot::run(args, std::env::var_os("PATH")).await;
        }
        Command::Opencode { args } => {
            return axle::cli::opencode::run(args, std::env::var_os("PATH")).await;
        }
        Command::Gemini { args } => {
            return axle::cli::gemini::run(args).await;
        }
        Command::Watch(args) => return axle::cli::watch::run(args).await,
        Command::Check(args) => return axle::cli::check::run(args).await,
        Command::Worktree(args) => return axle::cli::worktree::run(args).await,
        Command::Hook { .. } | Command::Guard { .. } | Command::Statusline { .. } => {
            unreachable!("handled before argument parsing")
        }
        #[cfg(feature = "server")]
        Command::Serve {
            bind,
            trusted_header,
            role,
        } => serve(bind, trusted_header, role).await,
        Command::Login {
            url,
            url_flag,
            code,
            no_browser,
            force,
            host,
            yes,
        } => {
            return login(axle::cli::LoginArgs {
                url: url.or(url_flag),
                code,
                no_browser,
                force,
                host,
                yes,
            })
            .await;
        }
        Command::Install {
            server,
            code,
            harness,
            local,
            dry_run,
            yes,
            force,
            port,
            host,
            git_guard,
            statusline,
            codex_remote_control,
            codex_launcher,
            refresh,
        } => {
            if refresh {
                return install_refresh(dry_run);
            }
            if git_guard {
                return install_git_guard(dry_run);
            }
            if statusline {
                return install_statusline(dry_run);
            }
            return install(axle::cli::InstallArgs {
                server,
                code,
                harness,
                local,
                dry_run,
                yes,
                force,
                port,
                host,
                codex_remote_control,
                codex_launcher,
            })
            .await;
        }
        Command::Uninstall {
            harness,
            service,
            purge,
            revoke,
            git_guard,
            statusline,
            force,
        } => {
            if git_guard {
                return uninstall_git_guard();
            }
            if statusline {
                return uninstall_statusline();
            }
            if harness.is_empty()
                && let Err(e) = uninstall_node(force).await
            {
                eprintln!("axl: {e}");
                return ExitCode::FAILURE;
            }
            return uninstall(axle::cli::UninstallArgs {
                harness,
                service,
                purge,
                revoke,
            })
            .await;
        }
        Command::Status => return status().await,
        Command::Doctor => return doctor(false).await,
        Command::Upgrade { yes, no_install } => return upgrade(yes, no_install).await,
        Command::Logout { revoke } => logout(revoke).await,
        Command::Service { command } => service(command),
        Command::Reviewer(args) => {
            let home = match home_dir() {
                Ok(h) => h,
                Err(e) => {
                    eprintln!("axl: {e}");
                    return ExitCode::FAILURE;
                }
            };
            let env = axle::cli::reviewer::ReviewerEnv::from_process(home);
            return ExitCode::from(axle::cli::reviewer::run(&args, &env).await);
        }
        Command::Node { command } => {
            let home = match home_dir() {
                Ok(h) => h,
                Err(e) => {
                    eprintln!("axl: {e}");
                    return ExitCode::FAILURE;
                }
            };
            let code = axle::cli::node::run(&home, command).await;
            return ExitCode::from(u8::try_from(code).unwrap_or(1));
        }
        #[cfg(feature = "server")]
        Command::Migrate => migrate().await,
        Command::Man { out } => man(&out),
        Command::Db { command } => db(command).await,
        #[cfg(feature = "server")]
        Command::Token { command } => token(command).await,
        Command::Github { command } => github(command).await,
        Command::Registry {
            command,
            json,
            no_browser,
        } => registry(command, json, no_browser).await,
        Command::Sources {
            command,
            json,
            no_browser,
        } => sources(command, json, no_browser).await,
        Command::Effects {
            command,
            json,
            no_browser,
        } => effects(command, json, no_browser).await,
        Command::Project { command } => project(command),
        Command::Server { command } => server_cmd(command),
        Command::Scope { command } => scope_cmd(command).await,
        Command::Host { command } => host(command).await,
        #[cfg(feature = "server")]
        Command::Usage { command } => usage(command).await,
        #[cfg(feature = "server")]
        Command::Stats { command } => stats(command).await,
        Command::Report { command } => return report_cmd(command).await,
        #[cfg(not(feature = "server"))]
        Command::Serve { .. }
        | Command::Migrate
        | Command::Token { .. }
        | Command::Usage { .. }
        | Command::Stats { .. } => unreachable!("forwarded to axl-server"),
        Command::Engine { command } => return engine_cmd(command).await,
        Command::Wake { command } => return wake_cmd(command).await,
        Command::Config { command } => return config_cmd(command).await,
        Command::Move {
            from,
            to,
            yes,
            stop_source,
            no_browser,
            merge,
            dry_run,
        } => {
            return move_data(axle::cli::move_cmd::MoveArgs {
                from,
                to,
                yes,
                stop_source,
                no_browser,
                merge,
                dry_run,
            })
            .await;
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            // `axl: <error>` on stderr, or the end of the flow a command selected.
            axle::cli::flow::current().fail(e);
            ExitCode::FAILURE
        }
    }
}

/// The command a thin `axl` forwards to `axl-server`, by name, if `command` is one.
#[cfg(not(feature = "server"))]
fn server_command(command: &Command) -> Option<&'static str> {
    match command {
        Command::Serve { .. } => Some("serve"),
        Command::Migrate => Some("migrate"),
        Command::Token { .. } => Some("token"),
        Command::Usage { .. } => Some("usage"),
        Command::Stats { .. } => Some("stats"),
        _ => None,
    }
}

/// Never fails: every problem is at most one stderr line, and stdout stays empty.
/// `axl guard pre-commit` (or `pre-push`, with `push`): the warning on stderr, under a hard
/// ceiling; always exit 0.
async fn guard_run(push: bool) {
    use std::io::Write;
    let tail = if push {
        axle::hook::guard::PUSH_TAIL
    } else {
        axle::hook::guard::TAIL
    };
    let work = async move {
        let cwd = std::env::current_dir().ok()?;
        let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
        let env = axle::bridge::project::Env::from_process();
        Some(if push {
            // The refs git is about to update; nothing from a terminal (a run by hand).
            // SAFETY: isatty has no preconditions.
            let refs = if unsafe { libc::isatty(0) } == 1 {
                String::new()
            } else {
                tokio::task::spawn_blocking(|| {
                    use std::io::Read;
                    let mut buf = String::new();
                    let _ = std::io::stdin().take(1 << 16).read_to_string(&mut buf);
                    buf
                })
                .await
                .unwrap_or_default()
            };
            // `axl guard pre-push <remote> <url>`, as git runs the hook.
            let url = std::env::args().nth(4);
            axle::hook::guard::pre_push(&cwd, home.as_deref(), &env, &refs, url.as_deref()).await
        } else {
            axle::hook::guard::pre_commit(&cwd, home.as_deref(), &env).await
        })
    };
    let lines =
        match tokio::time::timeout(axle::hook::guard::GUARD_CEILING, tokio::spawn(work)).await {
            Ok(Ok(Some(lines))) => lines,
            Ok(Ok(None)) => vec![format!("axl guard: no working directory; skipped ({tail})")],
            Ok(Err(_)) => Vec::new(), // the panic hook already wrote the one line
            Err(_) => vec![format!("axl guard: timed out; skipped ({tail})")],
        };
    let mut err = std::io::stderr().lock();
    for l in lines {
        let _ = writeln!(err, "{l}");
    }
}

async fn hook(event: axle::hook::Event, harness: axle::hook::Harness) {
    use std::io::{Read, Write};
    let work = async move {
        let read = tokio::task::spawn_blocking(|| {
            let mut buf = String::new();
            let _ = std::io::stdin().take(1 << 20).read_to_string(&mut buf);
            buf
        });
        // SessionStart must still print the rules, so it waits on stdin (for `source` and
        // `cwd`) only briefly; without them it is a fresh start.
        let stdin = if event == axle::hook::Event::SessionStart {
            tokio::time::timeout(axle::hook::START_STDIN, read)
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or_default()
        } else {
            read.await.unwrap_or_default()
        };
        let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
        let env = |k: &str| std::env::var(k).ok();
        axle::hook::run(event, harness, &stdin, home.as_deref(), &env).await
    };
    // Hard ceiling on total runtime, including a stdin that never closes: below the
    // harnesses' 5 s hook timeout, so the hook ends on its own terms.
    match tokio::time::timeout(axle::hook::ceiling(), tokio::spawn(work)).await {
        Ok(Ok(out)) => {
            if let Some(stdout) = out.stdout {
                let _ = writeln!(std::io::stdout(), "{stdout}");
            }
            if let Some(e) = out.stderr {
                let _ = writeln!(std::io::stderr(), "axl hook: {e}");
            }
        }
        Ok(Err(_)) => {} // the panic hook already wrote the one line
        Err(_) => {
            let _ = writeln!(std::io::stderr(), "axl hook: timed out");
        }
    }
}

/// `axl hook rewake`: Claude Code's `asyncRewake` Stop handler. It runs as long as it waits
/// (Claude Code allows it 86400 s), so it is not under the hook ceiling; only its stdin
/// read is bounded. Exit 2 with the wake on stderr, or 0 with nothing; a panic is 0.
async fn rewake_hook() -> i32 {
    use std::io::{Read, Write};
    let read = tokio::task::spawn_blocking(|| {
        let mut buf = String::new();
        let _ = std::io::stdin().take(1 << 20).read_to_string(&mut buf);
        buf
    });
    // Waits for the payload as long as SessionStart does.
    let stdin = tokio::time::timeout(axle::hook::START_STDIN, read)
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default();
    let work = async move {
        let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
        let env = |k: &str| std::env::var(k).ok();
        axle::hook::rewake::run(&stdin, home.as_deref(), &env).await
    };
    match tokio::spawn(work).await {
        Ok((code, text)) => {
            if let Some(text) = text {
                let _ = writeln!(std::io::stderr(), "{text}");
            }
            code
        }
        Err(_) => 0,
    }
}

#[cfg(feature = "server")]
async fn serve(
    bind: Option<SocketAddr>,
    trusted_header: Option<String>,
    role: Option<String>,
) -> CliResult {
    let header_flag = trusted_header.clone();
    let config = ServerConfig::from_env_with(Overrides {
        bind,
        trusted_header,
        role,
    })?;
    if axle::supervise::supervises(&config) {
        eprintln!(
            "axl: role: all, as a web and a worker process (AXL_SUPERVISE=off runs one process)"
        );
        // A bad price file stops here, before any child starts (and fails over and over).
        axle::usage::prices::PriceTable::load(config.prices_file.as_deref())?;
        return match axle::supervise::serve_all(&config, header_flag.as_deref(), stop_signal())
            .await?
        {
            axle::supervise::Outcome::Stopped => {
                eprintln!("axl: stopped");
                Ok(())
            }
            axle::supervise::Outcome::GaveUp { child, failures } => Err(format!(
                "the {child} process failed {failures} times within 5 minutes; stopping"
            )
            .into()),
        };
    }
    eprintln!("axl: role: {}", config.role);
    // A supervised child: its stdin is the supervisor's pipe (EOF: stop; the web child also
    // hears the worker's address on it). Read from the start, on a plain thread.
    let supervisor_gone = axle::supervise::supervisor_gone()?;
    eprintln!("axl: UI sign-in: {}", config.ui_auth.name());
    if config.ui_exposed_without_auth() {
        eprintln!(
            "axl: WARNING: the web UI has NO SIGN-IN and listens on {}. Anyone who can reach \
             it acts as the human. Only run this behind a VPN or an authenticating proxy; \
             the UI answers only these Host names: {} (add more with AXL_ALLOWED_HOSTS).",
            config.bind,
            config.allowed_hosts.join(", ")
        );
    }
    if let Some(days) = config.done_auto_ack_days {
        eprintln!(
            "axl: AXL_DONE_AUTO_ACK_DAYS is deprecated: set \"Auto-ack done after\" \
             (done.auto_ack_days) on the Settings page instead. Until then it is the built-in \
             default ({days} days)."
        );
        axle::settings::set_auto_ack_fallback(days);
    }
    let [provider, endpoint, model] = axle::settings::embeddings_fallback_from_env_vars();
    axle::settings::set_embeddings_fallback(provider, endpoint, model);
    let prices = axle::usage::prices::PriceTable::load(config.prices_file.as_deref())?;
    eprintln!(
        "axl: prices: {}, {} models{}",
        prices.version(),
        prices.len(),
        config
            .prices_file
            .as_ref()
            .map(|f| format!(" (+ {})", f.display()))
            .unwrap_or_default()
    );
    // Every check that needs no database (config, prices) has run, so a bad setting still
    // exits with its own error before the port is taken. Bound before the store opens:
    // while it migrates, `/healthz` answers 200 and `/readyz` 503, so a liveness probe
    // cannot kill a long migration (`http::starting`).
    let listener = tokio::net::TcpListener::bind(config.bind).await?;
    let (listener, starting) = axle::http::starting::serve_while_starting(listener)?;
    eprintln!(
        "axl: starting on http://{} (/healthz ok, /readyz 503 until the database is ready)",
        listener.local_addr()?
    );
    let defaulted = |v: Option<u32>| v.map_or("default".to_string(), |n| n.to_string());
    eprintln!(
        "axl: worker threads: {}; database pool: max {}, min {}, idle timeout {}",
        tokio::runtime::Handle::current().metrics().num_workers(),
        defaulted(config.db_pool_size),
        defaulted(config.db_min_connections),
        config
            .db_idle_timeout_secs
            .map_or("default".to_string(), |s| format!("{s}s")),
    );
    let storage = axle::store::open_storage_with_options(
        &config.backend,
        axle::store::DatabasePoolOptions {
            max_connections: config.db_pool_size,
            min_connections: config.db_min_connections,
            idle_timeout_secs: config.db_idle_timeout_secs,
            sqlite_busy_timeout_secs: config.sqlite_busy_timeout_secs,
        },
    )
    .await?;
    // Only a process that serves backups sweeps their leftovers: a worker restarting beside a
    // web process must not delete a backup in flight.
    let swept = if config.role.serves_web() {
        axle::http::backup::sweep_stale(&config.backend)
    } else {
        0
    };
    if swept > 0 {
        eprintln!("axl: removed {swept} unfinished backup file(s) next to the database");
    }
    if let axle::store::Isolation::Bypassed { role } = storage.isolation().await? {
        eprintln!(
            "axl: warning: the PostgreSQL role {role} bypasses row-level security (a superuser, BYPASSRLS, or \
             a table owner without forced security); it is served because the database holds \
             one scope, but a second scope is refused. Connect DATABASE_URL as a NOSUPERUSER \
             NOBYPASSRLS role and migrate with AXL_MIGRATE_DATABASE_URL (docs/configuration.md)"
        );
    }
    let metrics_bind = config.metrics_bind;
    let server = axle::embed::ServerBuilder::for_only_scope(config, storage.as_ref())
        .await?
        .with_prices(prices)
        .build()?;
    let metrics = match metrics_bind {
        Some(addr) => Some(tokio::net::TcpListener::bind(addr).await?),
        None => None,
    };
    let (serving, served) = tokio::sync::oneshot::channel();
    let server = server.notify_serving(serving);
    tokio::spawn(async move {
        // Unsent when `serve` fails first: dropping `starting` then aborts it.
        if served.await.is_ok()
            && let Err(e) = starting.stop().await
        {
            eprintln!("axl: stopping the startup listener: {e}");
        }
    });
    eprintln!("axl: listening on http://{}", listener.local_addr()?);
    let server = match metrics {
        Some(metrics) => {
            eprintln!(
                "axl: metrics: http://{}/metrics (no sign-in; keep it off the public ingress)",
                metrics.local_addr()?
            );
            server.with_metrics_listener(metrics)
        }
        None => {
            eprintln!("axl: metrics: off (no AXL_METRICS_BIND)");
            server
        }
    };
    server
        .serve(listener, async {
            tokio::select! {
                () = stop_signal() => {}
                () = supervisor_gone => {
                    eprintln!("axl: the supervisor is gone; shutting down");
                }
            }
        })
        .await?;
    eprintln!("axl: stopped");
    Ok(())
}

/// Resolves on SIGINT (Ctrl-C) or, on Unix, SIGTERM (what Kubernetes sends).
async fn stop_signal() {
    let interrupt = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sig) => {
                sig.recv().await;
            }
            Err(e) => {
                eprintln!("axl: cannot listen for SIGTERM: {e}");
                std::future::pending::<()>().await;
            }
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        () = interrupt => {}
        () = terminate => {}
    }
    eprintln!("axl: shutting down");
}

fn home_dir() -> Result<std::path::PathBuf, Box<dyn std::error::Error>> {
    std::env::var_os("HOME")
        .map(std::path::PathBuf::from)
        .filter(|h| !h.as_os_str().is_empty())
        .ok_or_else(|| "HOME is not set".into())
}

fn server_cmd(command: ServerCommand) -> CliResult {
    let home = home_dir()?;
    let out = &mut std::io::stdout();
    match command {
        ServerCommand::List => {
            axle::cli::server::list_to(&home, out, axle::cli::ui::stdout_is_tty())?
        }
        ServerCommand::Add { name, url } => axle::cli::server::add(&home, &name, &url, out)?,
        ServerCommand::Use { name } => axle::cli::server::use_server(&home, &name, out)?,
    }
    Ok(())
}

async fn scope_cmd(command: ScopeCommand) -> CliResult {
    let home = home_dir()?;
    let env = axle::cli::server::ClientEnv::from_process();
    let out = &mut std::io::stdout();
    match command {
        ScopeCommand::List => {
            let table = axle::cli::ui::stdout_is_tty();
            axle::cli::server::scope_list_to(&home, &env, out, table).await?
        }
        ScopeCommand::Use { name } => axle::cli::server::scope_use(&home, &env, &name, out).await?,
        ScopeCommand::Bind { name } => {
            let cwd = std::env::current_dir()?;
            axle::cli::server::scope_bind(&home, &env, &cwd, &name, out).await?
        }
    }
    Ok(())
}

async fn login(args: axle::cli::LoginArgs) -> ExitCode {
    use std::io::IsTerminal;
    let flow = axle::cli::flow::select(axle::cli::flow::process_flow_kind(args.yes));
    flow.intro("axl login");
    let run = async {
        let interactive = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
        let prompt: Option<&dyn axle::cli::install::Prompt> =
            interactive.then(axle::cli::prompt::interactive_prompt);
        axle::cli::login::login_with_prompt(
            &home_dir()?,
            args,
            &mut std::io::stdout(),
            axle::cli::LoginHooks::default(),
            prompt,
        )
        .await?;
        Ok::<_, Box<dyn std::error::Error>>(())
    };
    match run.await {
        Ok(()) => {
            flow.outro("Logged in. Next: axl install configures this machine's harnesses");
            ExitCode::SUCCESS
        }
        Err(e) => {
            flow.fail(e);
            ExitCode::FAILURE
        }
    }
}

async fn db(command: DbCommand) -> CliResult {
    let home = home_dir()?;
    match command {
        DbCommand::Backup { path, no_browser } => {
            let flow = axle::cli::flow::select(axle::cli::flow::process_flow_kind(false));
            flow.intro("axl db backup");
            let mut stdout = std::io::stdout();
            let mut env = axle::cli::host::HostEnv {
                home,
                out: &mut stdout,
                err: &mut std::io::stderr(),
                hooks: &axle::cli::host::SystemHostHooks,
            };
            axle::cli::db::backup(
                &mut env,
                axle::cli::db::BackupArgs {
                    path,
                    database_url: std::env::var("DATABASE_URL").ok(),
                    server_url: std::env::var("AXL_SERVER_URL").ok(),
                    no_browser,
                },
            )
            .await?;
            flow.outro("Backup done");
            Ok(())
        }
    }
}

async fn registry(command: RegistryCommand, json: bool, no_browser: bool) -> CliResult {
    use axle::cli::github::{GithubEnv, SystemGithubHooks};
    use axle::cli::registry::RegistryCommand as Cmd;
    let home = home_dir()?;
    let mut stdout = std::io::stdout();
    let mut stderr = std::io::stderr();
    let mut env = GithubEnv {
        home,
        server_url: std::env::var("AXL_SERVER_URL").ok(),
        out: &mut stdout,
        err: &mut stderr,
        hooks: &SystemGithubHooks,
    };
    let command = match command {
        RegistryCommand::Add { repo } => Cmd::Add(repo),
        RegistryCommand::List => Cmd::List,
        RegistryCommand::Refresh { repo } => Cmd::Refresh(repo),
        RegistryCommand::Disable { repo } => Cmd::Disable(repo),
        RegistryCommand::Remove { repo } => Cmd::Remove(repo),
        RegistryCommand::Secret { repo } => Cmd::Secret(repo),
    };
    axle::cli::registry::run(&mut env, command, json, no_browser).await?;
    Ok(())
}

async fn sources(command: SourcesCommand, json: bool, no_browser: bool) -> CliResult {
    use axle::cli::github::{GithubEnv, SystemGithubHooks};
    use axle::cli::sources::SourcesCommand as Cmd;
    let home = home_dir()?;
    let mut stdout = std::io::stdout();
    let mut stderr = std::io::stderr();
    let mut env = GithubEnv {
        home,
        server_url: std::env::var("AXL_SERVER_URL").ok(),
        out: &mut stdout,
        err: &mut stderr,
        hooks: &SystemGithubHooks,
    };
    let command = match command {
        SourcesCommand::Add {
            spec,
            mode,
            project,
            replace,
            ..
        } => Cmd::Add {
            spec,
            mode,
            projects: project,
            replace,
        },
        SourcesCommand::List => Cmd::List,
        SourcesCommand::Refresh { repo } => Cmd::Refresh(repo),
        SourcesCommand::Remove { repo } => Cmd::Remove(repo),
        SourcesCommand::Validate { spec } => Cmd::Validate(spec),
        SourcesCommand::Disable(a) => switch(a, true)?,
        SourcesCommand::Enable(a) => switch(a, false)?,
    };
    axle::cli::sources::run(&mut env, command, json, no_browser).await?;
    Ok(())
}

/// `axl sources disable|enable`, with the current directory's project when --project is unset.
fn switch(
    a: SwitchArgs,
    off: bool,
) -> Result<axle::cli::sources::SourcesCommand, Box<dyn std::error::Error>> {
    let project = match a.project {
        Some(p) => p,
        None => axle::bridge::project::resolve_project(
            &std::env::current_dir()?,
            &axle::bridge::project::Env::from_process(),
            &axle::client::host_from_process(),
        )
        .ok_or("cannot tell the project here; pass --project <key>")?,
    };
    Ok(axle::cli::sources::SourcesCommand::Switch {
        repo: a.repo,
        skill: a.skill,
        project,
        off,
    })
}

async fn effects(command: EffectsCommand, json: bool, no_browser: bool) -> CliResult {
    use axle::cli::effects::EffectsCommand as Cmd;
    let mut stdout = std::io::stdout();
    let mut stderr = std::io::stderr();
    let mut env = axle::cli::host::HostEnv {
        home: home_dir()?,
        out: &mut stdout,
        err: &mut stderr,
        hooks: &axle::cli::host::SystemHostHooks,
    };
    let command = match command {
        EffectsCommand::List => Cmd::List,
        EffectsCommand::Retry { id } => Cmd::Retry(id),
    };
    let server_url = std::env::var("AXL_SERVER_URL").ok();
    axle::cli::effects::run(&mut env, command, json, no_browser, server_url.as_deref()).await?;
    Ok(())
}

async fn github(command: GithubCommand) -> CliResult {
    use axle::cli::github::{GithubEnv, StatusArgs, SystemGithubHooks};
    let home = home_dir()?;
    let mut stdout = std::io::stdout();
    let mut stderr = std::io::stderr();
    let mut env = GithubEnv {
        home,
        server_url: std::env::var("AXL_SERVER_URL").ok(),
        out: &mut stdout,
        err: &mut stderr,
        hooks: &SystemGithubHooks,
    };
    match command {
        GithubCommand::App {
            command:
                GithubAppCommand::Create {
                    org,
                    name,
                    webhook_url,
                    workflows,
                    print,
                    no_browser,
                    new_app,
                },
        } => {
            let flow = axle::cli::flow::select(axle::cli::flow::process_flow_kind(false));
            flow.intro("axl github app create");
            let got = axle::cli::github::app_create(
                &mut env,
                axle::cli::github::AppCreateArgs {
                    org,
                    name,
                    webhook_url,
                    workflows,
                    print,
                    no_browser,
                    new_app,
                },
            )
            .await?;
            flow.outro("Done");
            if got.synced.is_some_and(|s| !s.in_sync()) {
                std::process::exit(i32::from(axle::cli::github::DRIFT_EXIT));
            }
        }
        GithubCommand::App {
            command:
                GithubAppCommand::Sync {
                    check,
                    webhook_url,
                    no_browser,
                },
        } => {
            let flow = axle::cli::flow::select(axle::cli::flow::process_flow_kind(check));
            flow.intro("axl github app sync");
            let got = axle::cli::github::app_sync(
                &mut env,
                axle::cli::github::AppSyncArgs {
                    no_browser,
                    check,
                    webhook_url,
                },
            )
            .await?;
            if got.in_sync() {
                flow.outro("In sync");
            } else {
                flow.outro("Out of sync");
                std::process::exit(i32::from(axle::cli::github::DRIFT_EXIT));
            }
        }
        GithubCommand::Repos {
            command:
                GithubReposCommand::Sync {
                    installation,
                    json,
                    no_browser,
                },
        } => {
            let flow = axle::cli::flow::select(axle::cli::flow::process_flow_kind(json));
            flow.intro("axl github repos sync");
            let got = axle::cli::github::repos_sync(
                &mut env,
                axle::cli::github::ReposSyncArgs {
                    installation,
                    json,
                    no_browser,
                },
            )
            .await?;
            flow.outro(if got.complete() {
                "Projects in sync"
            } else {
                "Some listings incomplete"
            });
        }
        GithubCommand::Status { json, no_browser } => {
            axle::cli::github::status(
                &mut env,
                StatusArgs {
                    json,
                    no_browser,
                    table: !json && axle::cli::ui::stdout_is_tty(),
                    color: !json && axle::cli::ui::stdout_color(),
                },
            )
            .await?;
        }
        GithubCommand::Token {
            merge,
            workflows,
            org,
            token_stdin,
            print,
            no_browser,
        } => {
            let flow = axle::cli::flow::select(axle::cli::flow::process_flow_kind(token_stdin));
            flow.intro("axl github token");
            axle::cli::github::token(
                &mut env,
                axle::cli::github::TokenArgs {
                    merge,
                    workflows,
                    org,
                    token_stdin,
                    print,
                    no_browser,
                },
            )
            .await?;
            flow.outro("Done");
        }
        GithubCommand::Revoke { id, no_browser } => {
            axle::cli::github::revoke(&mut env, id, no_browser).await?;
        }
    }
    Ok(())
}

async fn host(command: HostCommand) -> CliResult {
    let home = home_dir()?;
    match command {
        HostCommand::Show => {
            let dir = axle::client::AxlDir::new(&home);
            let env_host = std::env::var("AXL_HOST").ok();
            let (name, source) = axle::client::resolve_host(env_host.as_deref(), Some(&dir));
            println!("{name} ({})", source.describe());
            Ok(())
        }
        HostCommand::Rename {
            name,
            no_browser,
            reclaim,
        } => {
            let mut stdout = std::io::stdout();
            let mut env = axle::cli::host::HostEnv {
                home,
                out: &mut stdout,
                err: &mut std::io::stderr(),
                hooks: &axle::cli::host::SystemHostHooks,
            };
            axle::cli::host::rename(
                &mut env,
                axle::cli::host::RenameArgs {
                    name,
                    no_browser,
                    reclaim,
                },
            )
            .await?;
            Ok(())
        }
    }
}

/// `axl install --git-guard`: the pre-commit guard for the current repository only.
fn install_git_guard(dry_run: bool) -> ExitCode {
    let run = || -> Result<(), Box<dyn std::error::Error>> {
        let home = home_dir()?;
        let exe = std::env::current_exe()?;
        let axl = axle::install::axl_path(&exe, std::env::var_os("PATH").as_deref());
        axle::cli::git_guard::install_git_guard(
            &home,
            &std::env::current_dir()?,
            &axl,
            dry_run,
            time::OffsetDateTime::now_utc(),
            &mut std::io::stdout(),
        )?;
        Ok(())
    };
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("axl: {e}");
            ExitCode::FAILURE
        }
    }
}

/// `axl statusline [-- <command...>]`: reads stdin, writes the limits and context files
/// (fail-open), runs the given command, else the user's own statusline from the install
/// manifest, and passes its output through.
fn statusline() -> i32 {
    use std::io::{Read, Write};
    let mut stdin = Vec::new();
    let _ = std::io::stdin().read_to_end(&mut stdin);
    let given = statusline_command(std::env::args().skip(2));
    let home = home_dir().ok();
    let original = given.or_else(|| {
        home.as_deref().and_then(|h| {
            axle::install::Manifest::load(&axle::client::AxlDir::new(h))
                .ok()
                .and_then(|m| axle::statusline::original_command(&m))
        })
    });
    // Without a home there is no Axle side to write: still the user's line.
    let pid = home.as_deref().and_then(axle::statusline::harness_pid);
    let home = home.unwrap_or_else(|| std::path::PathBuf::from("/nonexistent"));
    let out = axle::statusline::run(
        &stdin,
        original.as_deref(),
        &home,
        pid,
        &axle::accounts::Running::from_env(axle::accounts::Harness::Claude),
        time::OffsetDateTime::now_utc(),
    );
    let mut stdout = std::io::stdout();
    let _ = stdout.write_all(&out.stdout);
    let _ = stdout.flush();
    out.code
}

/// The command after `axl statusline`: the words after `--` (or all of them without one),
/// joined by spaces for `sh -c`; `None` when there are none.
fn statusline_command(args: impl Iterator<Item = String>) -> Option<String> {
    let args: Vec<String> = args.collect();
    let words = match args.iter().position(|a| a == "--") {
        Some(i) => &args[i + 1..],
        None => &args[..],
    };
    let cmd = words.join(" ");
    // Never itself: that would run forever.
    (!cmd.trim().is_empty() && !axle::install::statusline::is_axl_statusline(&cmd)).then_some(cmd)
}

/// `axl install --statusline`: the opt-in Claude Code statusline reader.
fn install_statusline(dry_run: bool) -> ExitCode {
    let run = || -> Result<(), Box<dyn std::error::Error>> {
        let home = home_dir()?;
        let exe = std::env::current_exe()?;
        let axl = axle::install::axl_path(&exe, std::env::var_os("PATH").as_deref());
        axle::cli::statusline::install_statusline(
            &home,
            &axl,
            dry_run,
            time::OffsetDateTime::now_utc(),
            &mut std::io::stdout(),
        )?;
        Ok(())
    };
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("axl: {e}");
            ExitCode::FAILURE
        }
    }
}

/// `axl uninstall --statusline`: puts the user's own statusline back.
fn uninstall_statusline() -> ExitCode {
    let run = || -> Result<(), Box<dyn std::error::Error>> {
        axle::cli::statusline::uninstall_statusline(
            &home_dir()?,
            time::OffsetDateTime::now_utc(),
            &mut std::io::stdout(),
        )?;
        Ok(())
    };
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("axl: {e}");
            ExitCode::FAILURE
        }
    }
}

/// `axl uninstall --git-guard`: removes every recorded guard and nothing else.
fn uninstall_git_guard() -> ExitCode {
    let run = || -> Result<(), Box<dyn std::error::Error>> {
        axle::cli::git_guard::uninstall_git_guards(
            &home_dir()?,
            time::OffsetDateTime::now_utc(),
            &mut std::io::stdout(),
        )?;
        Ok(())
    };
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("axl: {e}");
            ExitCode::FAILURE
        }
    }
}

async fn install(args: axle::cli::InstallArgs) -> ExitCode {
    let kind = axle::cli::flow::process_flow_kind(args.yes);
    let dry_run = args.dry_run;
    let code = install_with_flow(args, kind).await;
    if !dry_run {
        // Print only: a failed check never fails the install.
        println!();
        let _ = doctor(true).await;
    }
    code
}

/// `axl install` in the flow `kind` (`axl move` passes its own when it repoints).
async fn install_with_flow(
    args: axle::cli::InstallArgs,
    kind: axle::cli::flow::FlowKind,
) -> ExitCode {
    use std::io::IsTerminal;
    let flow = axle::cli::flow::select(kind);
    let run = async {
        let home = home_dir()?;
        let service_home = home.clone();
        let service =
            move || axle::daemon::platform(&service_home, Box::new(axle::daemon::SystemRunner));
        let mut stdout = std::io::stdout();
        let mut env = axle::cli::InstallEnv {
            home,
            path_env: std::env::var_os("PATH"),
            current_exe: std::env::current_exe()?,
            // Both ends: with stdout redirected the question would be invisible.
            interactive: std::io::stdin().is_terminal() && std::io::stdout().is_terminal(),
            prompt: axle::cli::prompt::interactive_prompt(),
            out: &mut stdout,
            service: &service,
            reviewer_service: None,
            login_hooks: axle::cli::LoginHooks::default(),
            now: time::OffsetDateTime::now_utc(),
        };
        let report = axle::cli::install(&mut env, args).await?;
        Ok::<_, Box<dyn std::error::Error>>(report.exit_code())
    };
    match run.await {
        Ok(code) => code,
        Err(e) => {
            flow.fail(axle::cli::install::redact(&e.to_string()));
            ExitCode::FAILURE
        }
    }
}

fn install_refresh(dry_run: bool) -> ExitCode {
    let run = || {
        let home = home_dir()?;
        let service =
            || -> Result<Box<dyn axle::daemon::ServiceControl>, axle::daemon::NoServiceManager> {
                unreachable!("install --refresh never touches the service")
            };
        let mut stdout = std::io::stdout();
        let mut env = axle::cli::InstallEnv {
            home,
            path_env: std::env::var_os("PATH"),
            current_exe: std::env::current_exe()?,
            interactive: false,
            prompt: &axle::cli::TerminalPrompt,
            out: &mut stdout,
            service: &service,
            reviewer_service: None,
            login_hooks: axle::cli::LoginHooks::default(),
            now: time::OffsetDateTime::now_utc(),
        };
        let report = axle::cli::install::refresh(&mut env, dry_run)?;
        Ok::<_, Box<dyn std::error::Error>>(report.exit_code())
    };
    match run() {
        Ok(code) => code,
        Err(e) => {
            eprintln!("axl: {}", axle::cli::install::redact(&e.to_string()));
            ExitCode::FAILURE
        }
    }
}

async fn move_data(args: axle::cli::move_cmd::MoveArgs) -> ExitCode {
    use std::io::IsTerminal;
    let kind = axle::cli::flow::process_flow_kind(args.yes);
    let flow = axle::cli::flow::select(kind);
    flow.intro("axl move");
    let run = async {
        let home = home_dir()?;
        let exe = std::env::current_exe()?;
        let hooks = axle::cli::move_cmd::SystemMoveHooks {
            home: home.clone(),
            axl: axle::install::axl_path(&exe, std::env::var_os("PATH").as_deref()),
        };
        let mut stdout = std::io::stdout();
        let mut env = axle::cli::move_cmd::MoveEnv {
            home,
            interactive: std::io::stdin().is_terminal() && std::io::stdout().is_terminal(),
            prompt: axle::cli::prompt::interactive_prompt(),
            out: &mut stdout,
            hooks: &hooks,
        };
        let report = axle::cli::move_cmd::run_move(&mut env, args).await?;
        Ok::<_, Box<dyn std::error::Error>>(report)
    };
    let report = match run.await {
        Ok(report) => report,
        Err(e) => {
            flow.fail(axle::cli::install::redact(&e.to_string()));
            return ExitCode::FAILURE;
        }
    };
    // Step 4: what `axl install --server <url> --force` does. The config already names the
    // target and this machine's token moved with the data, so install finds it accepted and
    // only (re)configures the harnesses.
    match report.repoint {
        Some(url) => {
            if flow.styled() {
                flow.outro(format!("Moved. Pointing this machine at {url}"));
            } else {
                println!("Pointing this machine at {url}");
            }
            install_with_flow(
                axle::cli::InstallArgs {
                    server: Some(url),
                    code: None,
                    harness: Vec::new(),
                    local: false,
                    dry_run: false,
                    yes: true,
                    force: true,
                    port: None,
                    host: None,
                    codex_remote_control: false,
                    codex_launcher: false,
                },
                kind,
            )
            .await
        }
        None => {
            flow.outro(if report.dry_run {
                "Dry run: neither server changed"
            } else {
                "Moved"
            });
            ExitCode::SUCCESS
        }
    }
}

/// `axl doctor`; `print_only` (after `axl install`) always exits 0.
async fn doctor(print_only: bool) -> ExitCode {
    let run = async {
        let home = home_dir()?;
        let service_home = home.clone();
        let service =
            move || axle::daemon::platform(&service_home, Box::new(axle::daemon::SystemRunner));
        let mut stdout = std::io::stdout();
        let mut env = axle::cli::InstallEnv {
            home,
            path_env: std::env::var_os("PATH"),
            current_exe: std::env::current_exe()?,
            interactive: false,
            prompt: &axle::cli::TerminalPrompt,
            out: &mut stdout,
            service: &service,
            reviewer_service: None,
            login_hooks: axle::cli::LoginHooks::default(),
            now: time::OffsetDateTime::now_utc(),
        };
        let cwd = std::env::current_dir()?;
        let report = axle::cli::doctor::run(&mut env, &cwd, axle::cli::ui::stdout_color()).await;
        Ok::<_, Box<dyn std::error::Error>>(report.exit_code())
    };
    match run.await {
        Ok(_) if print_only => ExitCode::SUCCESS,
        Ok(code) => code,
        Err(e) => {
            eprintln!("axl: {}", axle::cli::install::redact(&e.to_string()));
            if print_only {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
    }
}

async fn status() -> ExitCode {
    let run = async {
        let home = home_dir()?;
        let service_home = home.clone();
        let service =
            move || axle::daemon::platform(&service_home, Box::new(axle::daemon::SystemRunner));
        let mut stdout = std::io::stdout();
        let mut env = axle::cli::InstallEnv {
            home,
            path_env: std::env::var_os("PATH"),
            current_exe: std::env::current_exe()?,
            interactive: false,
            prompt: &axle::cli::TerminalPrompt,
            out: &mut stdout,
            service: &service,
            reviewer_service: None,
            login_hooks: axle::cli::LoginHooks::default(),
            now: time::OffsetDateTime::now_utc(),
        };
        let report = axle::cli::status::run(
            &mut env,
            axle::cli::ui::stdout_color(),
            axle::cli::ui::stdout_width(),
        )
        .await;
        Ok::<_, Box<dyn std::error::Error>>(report.exit_code())
    };
    match run.await {
        Ok(code) => code,
        Err(e) => {
            eprintln!("axl: {}", axle::cli::install::redact(&e.to_string()));
            ExitCode::FAILURE
        }
    }
}

async fn upgrade(yes: bool, no_install: bool) -> ExitCode {
    use axle::cli::upgrade::{
        SystemCommandRunner, UpgradeArgs, UpgradeEnv, UpgradeOutcome, detect, server_versions,
    };
    use std::io::IsTerminal;
    let flow = axle::cli::flow::select(axle::cli::flow::process_flow_kind(yes));
    let run = async {
        let home = home_dir()?;
        let exe = std::env::current_exe()?;
        let exe = exe.canonicalize().unwrap_or(exe);
        let method = detect(&exe, &home, &|k| std::env::var(k).ok());
        // Where the upgraded axl will be: a Cellar path maps to `<prefix>/bin/axl` (brew
        // deletes the old Cellar directory); the installer and cargo replace the file in place.
        let new_axl = axle::install::axl_path(&exe, std::env::var_os("PATH").as_deref());
        let no_install =
            no_install || axle::cli::upgrade::no_install_env(&|k| std::env::var(k).ok());
        let url = configured_server()?;
        let server = server_versions(&url).await.map(|v| (url, v));
        let service_home = home.clone();
        let service =
            move || axle::daemon::platform(&service_home, Box::new(axle::daemon::SystemRunner));
        let mut stdout = std::io::stdout();
        let mut env = UpgradeEnv {
            method,
            interactive: std::io::stdin().is_terminal() && std::io::stdout().is_terminal(),
            prompt: axle::cli::prompt::interactive_prompt(),
            out: &mut stdout,
            runner: &SystemCommandRunner,
            service: &service,
            server,
        };
        Ok::<_, Box<dyn std::error::Error>>(axle::cli::upgrade::upgrade(
            &mut env,
            UpgradeArgs {
                yes,
                no_install,
                new_axl,
            },
        )?)
    };
    match run.await {
        Ok(UpgradeOutcome::Failed) => ExitCode::FAILURE,
        Ok(_) => ExitCode::SUCCESS,
        Err(e) => {
            flow.fail(e);
            ExitCode::FAILURE
        }
    }
}

async fn uninstall(args: axle::cli::UninstallArgs) -> ExitCode {
    let flow = axle::cli::flow::select(axle::cli::flow::process_flow_kind(false));
    let run = async {
        let home = home_dir()?;
        let service_home = home.clone();
        let service =
            move || axle::daemon::platform(&service_home, Box::new(axle::daemon::SystemRunner));
        let reviewer_home = home.clone();
        let reviewer_service = move || {
            axle::daemon::platform_unit(
                std::env::consts::OS,
                &reviewer_home,
                Box::new(axle::daemon::SystemRunner),
                axle::daemon::UnitKind::Reviewer,
            )
        };
        let mut stdout = std::io::stdout();
        let mut env = axle::cli::InstallEnv {
            home,
            path_env: std::env::var_os("PATH"),
            current_exe: std::env::current_exe()?,
            interactive: false,
            prompt: &axle::cli::TerminalPrompt,
            out: &mut stdout,
            service: &service,
            reviewer_service: Some(&reviewer_service),
            login_hooks: axle::cli::LoginHooks::default(),
            now: time::OffsetDateTime::now_utc(),
        };
        axle::cli::uninstall(&mut env, args).await?;
        Ok::<_, Box<dyn std::error::Error>>(())
    };
    match run.await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            flow.fail(axle::cli::install::redact(&e.to_string()));
            ExitCode::FAILURE
        }
    }
}

/// A full `axl uninstall` on a fleet node: drain it, wait for its runs (unless `force`), and
/// remove the node unit and the Codex fleet profile.
async fn uninstall_node(force: bool) -> Result<(), Box<dyn std::error::Error>> {
    let home = home_dir()?;
    let ctl = axle::daemon::platform_unit(
        std::env::consts::OS,
        &home,
        Box::new(axle::daemon::SystemRunner),
        axle::daemon::UnitKind::Node,
    )
    .ok();
    axle::node::uninstall(&home, ctl.as_deref(), force, &mut std::io::stdout()).await?;
    Ok(())
}

async fn logout(revoke: bool) -> CliResult {
    axle::cli::logout(&home_dir()?, revoke, &mut std::io::stdout()).await?;
    Ok(())
}

fn service(command: ServiceCommand) -> CliResult {
    use axle::cli::ServiceAction;
    let unit = |node: bool, reviewer: bool| {
        if node {
            axle::daemon::UnitKind::Node
        } else if reviewer {
            axle::daemon::UnitKind::Reviewer
        } else {
            axle::daemon::UnitKind::Server
        }
    };
    let (kind, action) = match command {
        ServiceCommand::Install {
            port,
            node,
            reviewer,
        } => (unit(node, reviewer), ServiceAction::Install { port }),
        ServiceCommand::Uninstall {
            purge,
            node,
            reviewer,
        } => (unit(node, reviewer), ServiceAction::Uninstall { purge }),
        ServiceCommand::Start { node, reviewer } => (unit(node, reviewer), ServiceAction::Start),
        ServiceCommand::Stop { node, reviewer } => (unit(node, reviewer), ServiceAction::Stop),
        ServiceCommand::Restart { node, reviewer } => {
            (unit(node, reviewer), ServiceAction::Restart)
        }
        ServiceCommand::Status { node, reviewer } => (unit(node, reviewer), ServiceAction::Status),
        ServiceCommand::Logs { node, reviewer } => (unit(node, reviewer), ServiceAction::Logs),
    };
    let exe = std::env::current_exe()?;
    let axl = axle::install::axl_path(&exe, std::env::var_os("PATH").as_deref());
    axle::cli::service(
        &home_dir()?,
        &axl,
        std::env::consts::OS,
        Box::new(axle::daemon::SystemRunner),
        kind,
        action,
        &mut std::io::stdout(),
    )
}

fn project(command: ProjectCommand) -> CliResult {
    use axle::bridge::project::{Env, describe, pin};
    let ProjectCommand::Pin { key, show } = command;
    let cwd = std::env::current_dir()?;
    if show {
        let host = axle::client::host_from_process();
        println!("{}", describe(&cwd, &Env::from_process(), &host));
        return Ok(());
    }
    let key = key.unwrap_or_default();
    let file = pin(&cwd, &key)?;
    println!("pinned {} to {}", file.display(), key.trim());
    Ok(())
}

#[cfg(feature = "server")]
async fn migrate() -> CliResult {
    axle::store::run_migrations(&backend_from_env()?).await?;
    eprintln!("axl: migrations applied");
    Ok(())
}

async fn engine_cmd(command: EngineCommand) -> ExitCode {
    use axle::cli::engine::{EngineArgs, EngineEnv};
    let args = match command {
        EngineCommand::Activity {
            repo,
            pr,
            rule,
            outcome,
            limit,
            cursor,
        } => EngineArgs::Activity {
            repo,
            pr,
            rule,
            outcome,
            limit,
            cursor,
        },
        EngineCommand::Shadow {
            repo,
            rule,
            limit,
            cursor,
        } => EngineArgs::Shadow {
            repo,
            rule,
            limit,
            cursor,
        },
        EngineCommand::Rules { project } => EngineArgs::Rules { project },
        EngineCommand::SetRule {
            rule,
            owner,
            project,
        } => EngineArgs::SetRule {
            rule,
            owner,
            project,
        },
    };
    let env = EngineEnv {
        home: home_dir().unwrap_or_else(|_| std::path::PathBuf::from(".")),
        server_url: std::env::var("AXL_SERVER_URL").ok(),
        token: std::env::var("AXL_TOKEN").ok(),
        admin_secret: std::env::var("AXL_ADMIN_SECRET").ok(),
    };
    let code =
        axle::cli::engine::run(args, &env, &mut std::io::stdout(), &mut std::io::stderr()).await;
    ExitCode::from(code)
}

async fn wake_cmd(command: WakeCommand) -> ExitCode {
    use axle::cli::wake::{WakeArgs, WakeEnv};
    let args = match command {
        WakeCommand::Explain {
            task,
            session,
            limit,
        } => WakeArgs::Explain {
            task,
            session,
            limit,
        },
    };
    let env = WakeEnv {
        home: home_dir().unwrap_or_else(|_| std::path::PathBuf::from(".")),
        server_url: std::env::var("AXL_SERVER_URL").ok(),
        token: std::env::var("AXL_TOKEN").ok(),
    };
    let code =
        axle::cli::wake::run(args, &env, &mut std::io::stdout(), &mut std::io::stderr()).await;
    ExitCode::from(code)
}

async fn config_cmd(command: ConfigCommand) -> ExitCode {
    use axle::cli::config::OwnerCommand;
    let (owner, flags) = match command {
        ConfigCommand::Validate { path } => return config_validate(path).await,
        ConfigCommand::Bind {
            repo,
            branch,
            trust_merges,
            owner,
        } => (
            OwnerCommand::Bind {
                repo,
                branch,
                trust_merges,
            },
            owner,
        ),
        ConfigCommand::Status { owner } => (OwnerCommand::Status, owner),
        ConfigCommand::Sync { owner } => (OwnerCommand::Sync, owner),
    };
    let result: CliResult = async {
        use axle::cli::github::{GithubEnv, SystemGithubHooks};
        let mut stdout = std::io::stdout();
        let mut stderr = std::io::stderr();
        let mut env = GithubEnv {
            home: home_dir()?,
            server_url: std::env::var("AXL_SERVER_URL").ok(),
            out: &mut stdout,
            err: &mut stderr,
            hooks: &SystemGithubHooks,
        };
        axle::cli::config::run(&mut env, owner, flags.json, flags.no_browser).await?;
        Ok(())
    }
    .await;
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("axl: {e}");
            ExitCode::FAILURE
        }
    }
}

async fn config_validate(path: Option<std::path::PathBuf>) -> ExitCode {
    let env = axle::cli::config::ConfigEnv {
        vars: axle::bridge::project::Env::from_process(),
        cwd: std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from(".")),
        home: home_dir().unwrap_or_else(|_| std::path::PathBuf::from(".")),
        host: axle::client::host_from_process(),
    };
    let result = axle::cli::config::validate(path, &env).await;
    match result {
        Ok(line) => {
            println!("{line}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("axl: {error}");
            ExitCode::FAILURE
        }
    }
}

async fn report_cmd(command: ReportCommand) -> ExitCode {
    use axle::cli::report::{ReportArgs, ReportEnv};
    let args = match command {
        ReportCommand::Released {
            version,
            sha,
            url,
            tasks,
            project,
            soft,
        } => ReportArgs::Released {
            version,
            sha,
            url,
            tasks,
            project,
            soft,
        },
        ReportCommand::Deployed {
            environment,
            version,
            url,
            project,
            soft,
        } => ReportArgs::Deployed {
            environment,
            version,
            url,
            project,
            soft,
        },
    };
    let env = ReportEnv {
        vars: axle::bridge::project::Env::from_process(),
        cwd: std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from(".")),
        home: home_dir().unwrap_or_else(|_| std::path::PathBuf::from(".")),
        host: axle::client::host_from_process(),
        now: time::OffsetDateTime::now_utc(),
    };
    let code =
        axle::cli::report::report(args, &env, &mut std::io::stdout(), &mut std::io::stderr()).await;
    ExitCode::from(code)
}

#[cfg(feature = "server")]
async fn usage(command: UsageCommand) -> CliResult {
    let UsageCommand::Reprice { since, unpriced } = command;
    let since = since
        .as_deref()
        .map(axle::service::usage::parse_since)
        .transpose()?;
    let prices_file = std::env::var("AXL_PRICES_FILE")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from);
    let prices = axle::usage::prices::PriceTable::load(prices_file.as_deref())?;
    let store: Arc<dyn Store> = open_store(&backend_from_env()?).await?;
    let svc =
        axle::service::usage::UsageService::new(store, Arc::new(SystemClock), Arc::new(prices));
    let done = svc.reprice(since, unpriced).await?;
    eprintln!(
        "axl: repriced {} records ({} without a price)",
        done.updated, done.unpriced
    );
    Ok(())
}

#[cfg(feature = "server")]
async fn stats(command: StatsCommand) -> CliResult {
    use axle::store::rollup::RollupDomain;
    let StatsCommand::Rebuild { domain, since } = command;
    let domains: Vec<RollupDomain> = match domain.as_deref() {
        Some(d) => vec![d.parse::<RollupDomain>()?],
        None => RollupDomain::ALL.to_vec(),
    };
    let since = since
        .as_deref()
        .map(axle::service::usage::parse_since)
        .transpose()?;
    let store: Arc<dyn Store> = open_store(&backend_from_env()?).await?;
    for d in domains {
        let done = store.rebuild_rollup(d, since, SystemClock.now()).await?;
        match done.buckets {
            Some(n) => eprintln!(
                "axl: rebuilt {n} hour(s) of the {} rollup ({} rows)",
                d.as_str(),
                done.rows
            ),
            None => eprintln!(
                "axl: rebuilt the {} rollup ({} rows)",
                d.as_str(),
                done.rows
            ),
        }
    }
    Ok(())
}

#[cfg(feature = "server")]
async fn token(command: TokenCommand) -> CliResult {
    let backend = backend_from_env()?;
    let store: Arc<dyn Store> = open_store(&backend).await?;
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let auth = AuthService::new(store, clock);
    match command {
        TokenCommand::Create { label } => {
            let (id, plaintext) = auth.create(&label).await?;
            eprintln!("axl: created token {id} ({label}); it is shown only once");
            // Only the token on stdout, so `$(axl token create --label x)` captures it.
            println!("{plaintext}");
        }
        TokenCommand::List => {
            let stamp = |t: Option<time::OffsetDateTime>| {
                t.and_then(|t| t.format(&Rfc3339).ok())
                    .unwrap_or_else(|| "-".into())
            };
            // Tab-separated for scripts; a table only on a terminal.
            let mut grid = axle::cli::ui::stdout_is_tty()
                .then(|| axle::cli::ui::table(&["ID", "Label", "Created", "Last used", "Revoked"]));
            for t in auth.list().await? {
                let row = [
                    t.id.to_string(),
                    t.label,
                    stamp(Some(t.created_at)),
                    stamp(t.last_used_at),
                    stamp(t.revoked_at),
                ];
                match grid.as_mut() {
                    Some(grid) => {
                        grid.add_row(row);
                    }
                    None => println!("{}", row.join("\t")),
                }
            }
            if let Some(grid) = grid {
                println!("{grid}");
            }
        }
        TokenCommand::Revoke { id } => {
            auth.revoke(id).await?;
            eprintln!("axl: revoked token {id}");
        }
        TokenCommand::Scopes { id } => {
            let mut grid =
                axle::cli::ui::stdout_is_tty().then(|| axle::cli::ui::table(&["Scope ID", "Name"]));
            for s in auth.scopes(id).await? {
                match grid.as_mut() {
                    Some(grid) => {
                        grid.add_row([s.id.to_string(), s.name]);
                    }
                    None => println!("{}\t{}", s.id, s.name),
                }
            }
            if let Some(grid) = grid {
                println!("{grid}");
            }
        }
        TokenCommand::Grant { id, scope } => {
            let scope = scope_named(&backend, &scope).await?;
            if auth.grant(id, scope.id).await? {
                eprintln!("axl: granted token {id} the scope {}", scope.name);
            } else {
                eprintln!("axl: token {id} already has the scope {}", scope.name);
            }
        }
        TokenCommand::Ungrant { id, scope } => {
            let scope = scope_named(&backend, &scope).await?;
            if auth.ungrant(id, scope.id).await? {
                eprintln!("axl: took the scope {} from token {id}", scope.name);
            } else {
                eprintln!("axl: token {id} does not have the scope {}", scope.name);
            }
        }
    }
    Ok(())
}

/// The scope `name_or_id` names on `backend`, or an error listing the scopes there are.
#[cfg(feature = "server")]
async fn scope_named(
    backend: &axle::config::Backend,
    name_or_id: &str,
) -> Result<axle::domain::ScopeInfo, Box<dyn std::error::Error>> {
    let storage = axle::store::open_storage(backend).await?;
    if let Some(s) = storage.scope_by_name(name_or_id).await? {
        return Ok(s);
    }
    let all = storage.list_scopes(None, 1000).await?;
    if let Some(s) = all.iter().find(|s| s.id.to_string() == name_or_id) {
        return Ok(s.clone());
    }
    let names: Vec<&str> = all.iter().map(|s| s.name.as_str()).collect();
    Err(format!(
        "no scope {name_or_id:?} on this server; it has: {}",
        names.join(", ")
    )
    .into())
}

/// `axl man --out DIR`: writes the man pages and lists them.
fn man(out: &std::path::Path) -> CliResult {
    let cmd = axle::cli::help::grouped(Cli::command());
    let written = axle::cli::help::write_man(&cmd, out).map_err(|e| e.to_string())?;
    println!("wrote {} man pages to {}", written.len(), out.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_visible_command_sits_in_exactly_one_help_section() {
        use axle::cli::help::{SECTIONS, visible_commands};
        let cmd = Cli::command();
        let listed: Vec<&str> = SECTIONS
            .iter()
            .flat_map(|s| s.commands.iter().copied())
            .collect();
        for name in visible_commands(&cmd) {
            let n = listed.iter().filter(|c| **c == name).count();
            assert_eq!(n, 1, "`{name}` is in {n} sections");
        }
        // The table names no command axl does not have.
        for name in &listed {
            assert!(
                cmd.find_subcommand(name).is_some(),
                "unknown command `{name}`"
            );
        }
    }

    #[test]
    fn the_top_level_help_is_grouped() {
        let mut cmd = axle::cli::help::grouped(Cli::command());
        let help = cmd.render_help().to_string();
        let at = |s: &str| {
            help.find(s)
                .unwrap_or_else(|| panic!("{s} missing:\n{help}"))
        };
        assert!(at("Usage:") < at("Get started:"));
        assert!(at("Get started:") < at("Projects & work:"));
        assert!(at("Projects & work:") < at("GitHub & delivery:"));
        assert!(at("GitHub & delivery:") < at("Run a server:"));
        assert!(at("Run a server:") < at("Agent plumbing (used by harnesses):"));
        assert!(at("Agent plumbing (used by harnesses):") < at("Options:"));
        // clap's own command list is gone; each command shows its own `about`.
        assert!(!help.contains("Commands:"), "{help}");
        let install = Cli::command()
            .find_subcommand("install")
            .unwrap()
            .get_about()
            .unwrap()
            .to_string();
        assert!(help.contains(install.lines().next().unwrap()), "{help}");
        assert!(help.contains(
            "  bridge, hook, watch, guard, statusline, claude, codex, copilot, opencode, gemini"
        ));
        assert!(!help.contains("  man "), "the man command stays hidden");
        assert!(help.contains("--server <NAME>"));
        // Per-command help is clap's, unchanged.
        let mut github = cmd.find_subcommand_mut("github").unwrap().clone();
        assert!(github.render_help().to_string().contains("Commands:"));
    }

    fn login_url(argv: &[&str]) -> Option<String> {
        match Cli::try_parse_from(argv).unwrap().command {
            Command::Login { url, url_flag, .. } => url.or(url_flag),
            _ => panic!("not a login command"),
        }
    }

    /// The exact command the web UI's "Connect a machine" panel shows.
    #[test]
    fn ui_login_command_parses() {
        let url = "https://axle.example.com";
        let code = "ABCDE-FGHJK";
        let shown = axle::shared::labels::login_command(url, code);
        let argv: Vec<&str> = shown.split(' ').collect();
        match Cli::try_parse_from(&argv).unwrap().command {
            Command::Install {
                server: u,
                code: c,
                force,
                local,
                ..
            } => {
                assert_eq!(u.as_deref(), Some(url));
                assert_eq!(c.as_deref(), Some(code));
                assert!(!force && !local);
            }
            _ => panic!("not an install command"),
        }
    }

    #[test]
    fn github_commands_parse() {
        match Cli::try_parse_from(["axl", "github", "app", "create", "--org", "acme", "--print"])
            .unwrap()
            .command
        {
            Command::Github {
                command:
                    GithubCommand::App {
                        command: GithubAppCommand::Create { org, print, .. },
                    },
            } => {
                assert_eq!(org.as_deref(), Some("acme"));
                assert!(print);
            }
            _ => panic!("not app create"),
        }
        match Cli::try_parse_from(["axl", "github", "token", "--merge", "--token-stdin"])
            .unwrap()
            .command
        {
            Command::Github {
                command:
                    GithubCommand::Token {
                        merge, token_stdin, ..
                    },
            } => assert!(merge && token_stdin),
            _ => panic!("not token"),
        }
        assert!(Cli::try_parse_from(["axl", "github", "token", "--workflows"]).is_err());
        assert!(matches!(
            Cli::try_parse_from(["axl", "github", "status", "--json"])
                .unwrap()
                .command,
            Command::Github {
                command: GithubCommand::Status { json: true, .. }
            }
        ));
    }

    #[test]
    fn login_url_flag_still_works_and_conflicts_with_positional() {
        assert_eq!(
            login_url(&["axl", "login", "--url", "http://h:7420"]).as_deref(),
            Some("http://h:7420")
        );
        assert_eq!(login_url(&["axl", "login"]), None);
        assert!(Cli::try_parse_from(["axl", "login", "http://a", "--url", "http://b"]).is_err());
    }
}
