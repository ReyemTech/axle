//! Fake executables (`codex`, `curl`, shims) for tests that spawn them.
//!
//! Writing a script and then running it from a multi-threaded test binary races on Linux:
//! while this thread holds the file open for writing, a sibling test thread can fork (any
//! `Command::spawn`), and its child keeps a copy of that write descriptor until it execs.
//! Running the script in that window fails with `ETXTBSY` ("Text file busy"), so the fake
//! silently never runs.
//!
//! So the script is never open for writing in this process. Each distinct body is written
//! once per process, by a `/bin/sh` child (the only process that ever opens it for writing,
//! and it has exited before the path is handed out), into a per-process directory. Tests
//! then reach it through a symlink in their own directory, and creating a symlink opens
//! nothing. Inside the script, `$0` is the symlink, so `$(dirname "$0")` is the test's own
//! directory: per-test state belongs there, not in the body.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

struct Scripts {
    dir: PathBuf,
    by_body: HashMap<String, PathBuf>,
}

static SCRIPTS: LazyLock<Mutex<Scripts>> = LazyLock::new(|| {
    let target_tmpdir = std::env::var_os("CARGO_TARGET_TMPDIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let dir = target_tmpdir
        .join(format!("axl-fake-bin-{}", std::process::id()));
    // A leftover from an earlier process with the same pid.
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    Mutex::new(Scripts {
        dir,
        by_body: HashMap::new(),
    })
});

/// The shared executable script with this exact `body` (shebang included), written on first
/// use and closed before this returns.
pub fn fake_script(body: &str) -> PathBuf {
    let mut scripts = SCRIPTS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(path) = scripts.by_body.get(body) {
        return path.clone();
    }
    let path = scripts
        .dir
        .join(format!("script-{}", scripts.by_body.len()));
    let status = std::process::Command::new("/bin/sh")
        .args([
            "-c",
            "printf '%s' \"$1\" > \"$2\" && chmod 755 \"$2\"",
            "sh",
            body,
        ])
        .arg(&path)
        .status()
        .unwrap();
    assert!(status.success(), "writing {} failed", path.display());
    scripts.by_body.insert(body.to_string(), path.clone());
    path
}

/// Puts an executable `dir/name` running `body` (as a symlink to [`fake_script`]),
/// replacing any earlier one, and returns its path. Creates `dir` if needed.
pub fn fake_bin(dir: &Path, name: &str, body: &str) -> PathBuf {
    let script = fake_script(body);
    std::fs::create_dir_all(dir).unwrap();
    let link = dir.join(name);
    let _ = std::fs::remove_file(&link);
    std::os::unix::fs::symlink(&script, &link).unwrap();
    link
}
