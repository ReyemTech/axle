//! What install changed, so uninstall can undo exactly that. Lives at `~/.axl/install-manifest.json`.

use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::Harness;
use super::fsutil::write_atomic;
use crate::client::AxlDir;
use crate::version::VERSION;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EntryKind {
    Added,
    Replaced,
    Adopted,
    Block,
    Link,
    CreatedFile,
    /// A harness setting changed through the harness's own CLI (Codex remote control),
    /// undone the same way.
    Setting,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ManifestEntry {
    pub harness: Harness,
    pub file: PathBuf,
    pub kind: EntryKind,
    pub key: String,
    pub original: Option<serde_json::Value>,
}

/// A git pre-commit hook `axl install --git-guard` put its block into.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitGuardEntry {
    /// The hook file, absolute.
    pub hook: PathBuf,
    /// The guard created the file (so uninstall deletes it once the block is gone); otherwise
    /// it chained into an existing hook and uninstall only takes the block out.
    pub created: bool,
}

/// The Claude Code statusline `axl install --statusline` wraps. It belongs to no harness
/// entry, so uninstalling the harness's hooks never drops the record of the user's own line.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StatuslineEntry {
    /// `~/.claude/settings.json`, absolute.
    pub file: PathBuf,
    /// The `statusLine` value before install (`None`: there was none). `axl statusline` runs
    /// its command; uninstall puts it back.
    pub original: Option<serde_json::Value>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Manifest {
    pub version: u32,
    /// The axl version that last wrote this file (`save` stamps it). Absent in manifests
    /// written before it existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installed_by: Option<String>,
    /// The `axl` the harness configs run, as install wrote it. Only that file refreshes them
    /// after an upgrade (`hook::upgrade`). Absent in manifests written before it existed.
    /// One machine, one axl: every recorded harness names this path, so an install from
    /// another axl, even with `--harness`, repoints them all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub axl: Option<PathBuf>,
    pub entries: Vec<ManifestEntry>,
    /// Git guards, one per hook file. Absent in manifests written before step 3.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub git_guards: Vec<GitGuardEntry>,
    /// The statusline reader. Absent in manifests written before it existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub statusline: Option<StatuslineEntry>,
}

impl Default for Manifest {
    fn default() -> Self {
        Self {
            version: 1,
            installed_by: None,
            axl: None,
            entries: Vec::new(),
            git_guards: Vec::new(),
            statusline: None,
        }
    }
}

impl Manifest {
    /// A missing manifest is an empty one. An unreadable, corrupt or newer-version
    /// manifest is an error naming the file: replacing it would lose the record of what
    /// install changed, so callers must stop rather than save over it.
    pub fn load(dir: &AxlDir) -> io::Result<Manifest> {
        let path = dir.manifest_path();
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Manifest::default()),
            Err(e) => {
                return Err(io::Error::new(
                    e.kind(),
                    format!("cannot read {}: {e}", path.display()),
                ));
            }
        };
        let bad = |why: String| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "{} is {why}; fix or move it aside (it records what `axl install` changed), then re-run",
                    path.display()
                ),
            )
        };
        let m: Manifest =
            serde_json::from_str(&text).map_err(|e| bad(format!("not a valid manifest ({e})")))?;
        if m.version != 1 {
            return Err(bad(format!(
                "manifest version {}, which this axl does not understand (it supports 1); upgrade axl",
                m.version
            )));
        }
        Ok(m)
    }

    /// Writes the manifest, stamped with this axl's version as `installed_by`.
    pub fn save(&self, dir: &AxlDir) -> io::Result<()> {
        dir.ensure()?;
        let stamped = Manifest {
            version: self.version,
            installed_by: Some(VERSION.to_string()),
            axl: self.axl.clone(),
            entries: self.entries.clone(),
            git_guards: self.git_guards.clone(),
            statusline: self.statusline.clone(),
        };
        let text = serde_json::to_string_pretty(&stamped).map_err(io::Error::other)?;
        write_atomic(&dir.manifest_path(), text.as_bytes(), 0o600)
    }

    /// Records an entry unless one with the same `(harness, file, key)` exists. The first
    /// record wins: it holds the pre-install `original`, which a re-run must not overwrite
    /// with already-edited state.
    pub fn record(&mut self, e: ManifestEntry) {
        let dup = self
            .entries
            .iter()
            .any(|x| x.harness == e.harness && x.file == e.file && x.key == e.key);
        if !dup {
            self.entries.push(e);
        }
    }
}

impl Manifest {
    /// The harnesses with at least one recorded entry, in `Harness::ALL` order.
    pub fn harnesses(&self) -> Vec<Harness> {
        Harness::ALL
            .into_iter()
            .filter(|h| self.entries.iter().any(|e| e.harness == *h))
            .collect()
    }

    /// True when the file on disk was written by another axl version (or before the stamp),
    /// or records another `axl` than `axl`.
    pub fn stale_stamp(&self, axl: &Path) -> bool {
        self.installed_by.as_deref() != Some(VERSION) || self.axl.as_deref() != Some(axl)
    }

    /// Drops every entry recorded for `harness`; returns how many there were.
    pub fn remove_harness(&mut self, harness: Harness) -> usize {
        let before = self.entries.len();
        self.entries.retain(|e| e.harness != harness);
        before - self.entries.len()
    }

    /// Records a git guard unless its hook is already recorded (the first record holds
    /// whether the guard created the file).
    pub fn record_git_guard(&mut self, e: GitGuardEntry) {
        if !self.git_guards.iter().any(|g| g.hook == e.hook) {
            self.git_guards.push(e);
        }
    }

    /// Saves the manifest, or deletes the file once nothing is left to record.
    pub fn persist(&self, dir: &AxlDir) -> io::Result<()> {
        if !self.entries.is_empty() || !self.git_guards.is_empty() || self.statusline.is_some() {
            return self.save(dir);
        }
        match std::fs::remove_file(dir.manifest_path()) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn axl_path_round_trips_and_old_manifests_load() {
        let home = std::env::temp_dir().join(format!("axl-manifest-{}", uuid::Uuid::now_v7()));
        let dir = AxlDir::new(&home);
        // Written before `axl` existed: loads with none.
        dir.ensure().unwrap();
        std::fs::write(dir.manifest_path(), r#"{"version":1,"entries":[]}"#).unwrap();
        assert_eq!(Manifest::load(&dir).unwrap().axl, None);
        let axl = Path::new("/opt/homebrew/bin/axl");
        let m = Manifest {
            axl: Some(axl.into()),
            ..Manifest::default()
        };
        m.save(&dir).unwrap();
        let back = Manifest::load(&dir).unwrap();
        assert_eq!(back.axl.as_deref(), Some(axl));
        assert!(!back.stale_stamp(axl));
        assert!(back.stale_stamp(Path::new("/tmp/other/axl")));
        let _ = std::fs::remove_dir_all(&home);
    }
}
