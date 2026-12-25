//! `axl node …`: enroll this machine as a fleet node, run the node daemon, see and drain it
//! (`crate::node`). `exec-run`, `exec-recipe` and `git-credential` are the daemon's own children.

use std::path::Path;

/// `axl node`.
#[derive(Debug, Clone, clap::Subcommand)]
pub enum NodeCommand {
    /// Enroll this machine as a fleet node with a one-time code from the Fleet page; writes
    /// ~/.axl/node.toml and ~/.axl/node-token (0600)
    Enroll {
        /// The node code shown under Connect a node
        #[arg(long)]
        code: String,
        /// The node's name (default: this machine's host name)
        #[arg(long)]
        name: Option<String>,
        /// The Axle server's URL (default: AXL_SERVER_URL, else this machine's current server)
        #[arg(long, value_name = "URL")]
        server: Option<String>,
    },
    /// Run the node daemon in the foreground (what `axl service install --node` runs): take
    /// queued runs and start Claude Code or Codex on each
    Run,
    /// Show the node's settings and what the daemon last reported
    Status,
    /// Take no new runs; running ones finish
    Drain,
    /// Take runs again after `axl node drain`
    Undrain,
    /// Run one claimed run (the daemon's child; the claim arrives on stdin)
    #[command(hide = true)]
    ExecRun {
        #[arg(long)]
        run: uuid::Uuid,
    },
    /// Run one claimed run with this node's recipe: create, start, destroy (the daemon's
    /// child; the claim arrives on stdin)
    #[command(hide = true)]
    ExecRecipe {
        #[arg(long)]
        run: uuid::Uuid,
    },
    /// The git credential helper of a fleet run (`get`), or `--print-token` for its gh shim
    #[command(hide = true)]
    GitCredential {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
}

/// Runs `command`; the process exit code.
pub async fn run(home: &Path, command: NodeCommand) -> i32 {
    let mut out = std::io::stdout();
    let done = |r: Result<(), String>| match r {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("axl: {e}");
            1
        }
    };
    match command {
        NodeCommand::Enroll { code, name, server } => {
            let server = match server
                .or_else(|| std::env::var("AXL_SERVER_URL").ok())
                .filter(|s| !s.trim().is_empty())
                .or_else(|| {
                    let dir = crate::client::AxlDir::new(home);
                    let (target, _) = crate::client::target_or_default(&dir, None);
                    (!target.url.is_empty()).then_some(target.url)
                }) {
                Some(s) => s,
                None => return done(Err("name the server with --server URL".into())),
            };
            done(crate::node::enroll(home, &code, name.as_deref(), &server, &mut out).await)
        }
        NodeCommand::Run => crate::node::run(home).await,
        NodeCommand::Status => done(crate::node::status(home, &mut out)),
        NodeCommand::Drain => done(crate::node::drain(home, true, &mut out).await),
        NodeCommand::Undrain => done(crate::node::drain(home, false, &mut out).await),
        NodeCommand::ExecRun { run } => crate::node::exec::exec_run(home, run).await,
        NodeCommand::ExecRecipe { run } => crate::node::recipe::exec_recipe(home, run).await,
        NodeCommand::GitCredential { args } => {
            crate::node::git_credential::run(
                &args,
                &|k| std::env::var(k).ok(),
                &mut std::io::stdin(),
                &mut out,
                &mut std::io::stderr(),
            )
            .await
        }
    }
}
