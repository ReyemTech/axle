//! `axl uninstall`: undo what `axl install` recorded in the manifest, and optionally
//! revoke this machine's token and remove the local service.

use std::io::{self, Write};
use std::path::Path;

use time::OffsetDateTime;

use super::flow::{Flow, Level};
use super::install::{InstallEnv, display_name, redact};
use super::login::logout;
use crate::client::{AxlDir, ClientError};
use crate::daemon::purge_db;
use crate::install::{
    Harness, Manifest, Plan, antigravity, apply, claude_code, codex, copilot, cursor, deepseek,
    devin, gemini, goose, grok, hermes, kiro, openclaw, opencode, openhands, qwen,
};

pub struct UninstallArgs {
    /// Empty means every harness.
    pub harness: Vec<Harness>,
    /// Also stop and remove the local background service.
    pub service: bool,
    /// With `service`: also delete the local database.
    pub purge: bool,
    /// Revoke this machine's token on the server and forget it.
    pub revoke: bool,
}

fn usage(msg: impl Into<String>) -> ClientError {
    ClientError::Usage(msg.into())
}

/// Removes what install recorded, one harness at a time, saving the manifest after each so
/// a failure part-way leaves it matching the disk. Problems in one step do not stop the
/// later ones (a failed revoke should not leave the service running); the first is
/// returned at the end.
pub async fn uninstall(env: &mut InstallEnv<'_>, args: UninstallArgs) -> Result<(), ClientError> {
    if args.purge && !args.service {
        return Err(usage(
            "--purge deletes the local database and only applies with --service",
        ));
    }
    let dir = AxlDir::new(&env.home);
    // Never save over a manifest that could not be read: it is the only record.
    let mut manifest = Manifest::load(&dir).map_err(|e| usage(e.to_string()))?;

    let mut problems: Vec<String> = Vec::new();
    let f = super::flow::current();
    f.intro(format!("axl uninstall {}", crate::version::VERSION));

    for h in Harness::ALL {
        if !args.harness.is_empty() && !args.harness.contains(&h) {
            continue;
        }
        match uninstall_harness(env, &dir, &mut manifest, h) {
            Ok(line) => f.say(env.out, Level::Success, redact(&line)),
            Err(msg) => {
                let msg = format!("{}: {msg}", display_name(h));
                let plain = format!("{}\n", redact(&format!("needs manual step: {msg}")));
                f.note(env.out, "Needs a manual step", &redact(&msg), &plain);
                problems.push(msg);
            }
        }
    }

    // Git guards belong to no harness: a full uninstall removes them too.
    if args.harness.is_empty()
        && !manifest.git_guards.is_empty()
        && let Err(e) = relay(f, env.out, |out| {
            super::git_guard::uninstall_git_guards(&env.home, env.now, out)
        })
    {
        problems.push(e.to_string());
    }

    // The statusline reader belongs to no harness either: a full uninstall puts the user's
    // own statusline back.
    if args.harness.is_empty()
        && manifest.statusline.is_some()
        && let Err(e) = relay(f, env.out, |out| {
            super::statusline::uninstall_statusline(&env.home, env.now, out)
        })
    {
        problems.push(e.to_string());
    }

    // Before the service goes: a local server must still be up to revoke its own token.
    let revoked = if args.revoke {
        let mut buf = Vec::new();
        let out: &mut dyn Write = if f.styled() { &mut buf } else { env.out };
        let r = logout(&env.home, true, out).await;
        relay_text(f, &buf);
        Some(r)
    } else {
        None
    };
    if let Some(Err(e)) = revoked {
        problems.push(format!("could not revoke this machine's token: {e}"));
    }

    // The reviewer worker's unit (`axl service install --reviewer`) is in no manifest.
    if (args.harness.is_empty() || args.service)
        && let Err(e) = remove_reviewer(env)
    {
        problems.push(e);
    }

    if args.service
        && let Err(e) = remove_service(env, &dir, args.purge)
    {
        problems.push(e);
    }

    match problems.into_iter().next() {
        None => {
            f.outro("Uninstalled");
            Ok(())
        }
        Some(first) => Err(usage(redact(&first))),
    }
}

/// Runs a step that prints plain lines: to `out` on the plain flow, as one info line on the
/// styled one (so nothing lands on stdout under the flow).
fn relay<T>(f: Flow, out: &mut dyn Write, step: impl FnOnce(&mut dyn Write) -> T) -> T {
    if !f.styled() {
        return step(out);
    }
    let mut buf = Vec::new();
    let r = step(&mut buf);
    relay_text(f, &buf);
    r
}

fn relay_text(f: Flow, buf: &[u8]) {
    let text = String::from_utf8_lossy(buf);
    let text = text.trim_end();
    if !text.is_empty() {
        f.extra(Level::Info, redact(text));
    }
}

/// Plans, applies and un-records one harness. `Ok` is the summary line; `Err` the reason
/// nothing (or not everything) was removed, with the manifest entries left in place.
fn uninstall_harness(
    env: &InstallEnv<'_>,
    dir: &AxlDir,
    manifest: &mut Manifest,
    h: Harness,
) -> Result<String, String> {
    let plan = match h {
        Harness::ClaudeCode => claude_code::plan_uninstall(&env.home, manifest),
        Harness::Codex => codex::plan_uninstall(&env.home, manifest),
        Harness::Copilot => copilot::plan_uninstall(&env.home, manifest),
        Harness::Opencode => opencode::plan_uninstall(&env.home, manifest),
        Harness::Qwen => qwen::plan_uninstall(&env.home, manifest),
        Harness::Goose => goose::plan_uninstall(&env.home, manifest),
        Harness::Deepseek => deepseek::plan_uninstall(&env.home, manifest),
        Harness::Gemini => gemini::plan_uninstall(&env.home, manifest),
        Harness::Cursor => cursor::plan_uninstall(&env.home, manifest),
        Harness::Grok => grok::plan_uninstall(&env.home, manifest),
        Harness::Kiro => kiro::plan_uninstall(&env.home, manifest),
        Harness::Devin => devin::plan_uninstall(&env.home, manifest),
        Harness::Openclaw => openclaw::plan_uninstall(&env.home, manifest),
        Harness::Openhands => openhands::plan_uninstall(&env.home, manifest),
        Harness::Antigravity => antigravity::plan_uninstall(&env.home, manifest),
        Harness::Hermes => hermes::plan_uninstall(&env.home, manifest),
    }
    .map_err(|e| e.to_string())?;

    let changed = plan.edits.iter().any(|e| e.before != e.after)
        || plan.links.iter().any(|l| l.target != l.before);
    apply_removal(&plan, dir, env.now).map_err(|e| {
        format!(
            "failed: {e}. The manifest still lists what is left; fix the problem and re-run \
             ({})",
            dir.manifest_path().display()
        )
    })?;
    if h == Harness::ClaudeCode {
        prune_empty_dirs(&dir.integrations_dir().join("claude-code"));
        let _ = std::fs::remove_dir(dir.integrations_dir());
        for l in &plan.links {
            if let Some(parent) = l.path.parent() {
                // Only succeeds on an empty directory.
                let _ = std::fs::remove_dir(parent);
            }
        }
    }

    if h == Harness::Openhands {
        // The emptied plugin folders; a folder still holding the user's own files stays.
        for e in &plan.edits {
            if e.after.is_none()
                && let Some(root) = openhands::plugin_root_of(&e.path)
            {
                prune_empty_dirs(&root);
            }
        }
    }

    if h == Harness::Codex {
        let bin = crate::bridge::adapters::codex::find_codex(
            env.path_env.as_deref().and_then(|p| p.to_str()),
        );
        codex::undo_remote_control(&bin, manifest)?;
    }

    if manifest.remove_harness(h) > 0 {
        manifest.persist(dir).map_err(|e| {
            format!(
                "removed, but could not update {}: {e}",
                dir.manifest_path().display()
            )
        })?;
    }
    let mut line = format!(
        "{}: {}",
        display_name(h),
        if changed {
            "removed"
        } else {
            "nothing to remove"
        }
    );
    for n in &plan.notes {
        line.push_str(&format!("\n  note: {n}"));
    }
    Ok(line)
}

/// Applies a plan. Files Axle wrote under `~/.axl/integrations` are deleted outright
/// (they are Axle's own, and a backup of them would only keep the directory alive);
/// everything else goes through `apply`, which backs up before changing (an OpenHands
/// plugin file only when it was changed, and outside the plugin folder).
fn apply_removal(plan: &Plan, dir: &AxlDir, now: OffsetDateTime) -> io::Result<()> {
    let integrations = dir.integrations_dir();
    let (own, rest): (Vec<_>, Vec<_>) = plan
        .edits
        .iter()
        .cloned()
        .partition(|e| e.after.is_none() && e.path.starts_with(&integrations));
    apply(
        &Plan {
            edits: rest,
            links: plan.links.clone(),
            notes: Vec::new(),
        },
        now,
    )?;
    for e in own {
        match std::fs::remove_file(&e.path) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

/// Removes `path` and every directory below it that is empty (never a symlink, never a
/// directory holding a file).
fn prune_empty_dirs(path: &Path) {
    let Ok(entries) = std::fs::read_dir(path) else {
        return;
    };
    for e in entries.flatten() {
        if e.file_type().is_ok_and(|t| t.is_dir()) {
            prune_empty_dirs(&e.path());
        }
    }
    let _ = std::fs::remove_dir(path);
}

/// Stops and removes the reviewer worker's unit, when there is one.
fn remove_reviewer(env: &mut InstallEnv<'_>) -> Result<(), String> {
    // No service manager: no unit can exist.
    let Some(Ok(unit)) = env.reviewer_service.map(|factory| factory()) else {
        return Ok(());
    };
    if matches!(unit.status(), Ok(crate::daemon::ServiceState::NotInstalled)) {
        return Ok(());
    }
    unit.uninstall()
        .map_err(|e| format!("could not remove the reviewer worker: {e}"))?;
    super::flow::current().say(env.out, Level::Success, "Reviewer worker: removed");
    Ok(())
}

fn remove_service(env: &mut InstallEnv<'_>, dir: &AxlDir, purge: bool) -> Result<(), String> {
    let f = super::flow::current();
    let service = (env.service)().map_err(|e| e.to_string())?;
    let spinner = f.spinner("Removing the background service");
    match service.uninstall() {
        Ok(()) => spinner.stop("Background service: removed"),
        Err(e) => {
            spinner.error("Background service: not removed");
            return Err(format!("could not remove the service: {e}"));
        }
    }
    if !f.styled() {
        let _ = writeln!(env.out, "Service removed");
    }
    if purge {
        purge_db(dir).map_err(|e| format!("could not delete the database: {e}"))?;
        f.say(env.out, Level::Success, "Database deleted");
    } else {
        f.say(
            env.out,
            Level::Info,
            format!(
                "Database kept at {} (--purge deletes it)",
                dir.db_path().display()
            ),
        );
    }
    Ok(())
}
