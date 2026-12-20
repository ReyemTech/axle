//! `scripts/release/brew-post-install.sh`, which release.yml runs on the dist-generated
//! Homebrew formula: it adds `post_install` (`axl install --refresh`, never failing the
//! install) and `caveats`, once, and the result is still valid Ruby.

use std::path::{Path, PathBuf};
use std::process::Command;

const SCRIPT: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/scripts/release/brew-post-install.sh"
);
const FIXTURE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/homebrew/axle.rb"
);

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let p = std::env::temp_dir().join(format!("axl-brew-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Runs the script on `formula`: success, and stdout plus stderr.
fn inject(formula: &Path) -> (bool, String) {
    let out = Command::new("sh")
        .arg(SCRIPT)
        .arg(formula)
        .output()
        .unwrap();
    (
        out.status.success(),
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
    )
}

/// `ruby -c` on `file` when Ruby is installed (`None`: skipped).
fn ruby_syntax_ok(file: &Path) -> Option<bool> {
    let out = Command::new("ruby").arg("-c").arg(file).output().ok()?;
    Some(out.status.success())
}

fn copy_fixture(dir: &TempDir) -> PathBuf {
    let f = dir.0.join("axle.rb");
    std::fs::copy(FIXTURE, &f).unwrap();
    f
}

#[test]
fn adds_post_install_and_caveats_once() {
    let dir = TempDir::new();
    let f = copy_fixture(&dir);
    let (ok, out) = inject(&f);
    assert!(ok, "{out}");
    let text = std::fs::read_to_string(&f).unwrap();
    assert_eq!(text.matches("def post_install").count(), 1, "{text}");
    assert_eq!(text.matches("def caveats").count(), 1, "{text}");
    assert!(
        text.contains(
            "system bin/\"axl\", \"install\", \"--refresh\"\n  rescue StandardError => e"
        ),
        "a failed refresh never fails the install: {text}"
    );
    assert!(text.contains("run `axl install` to set up a new"), "{text}");
    assert!(text.contains("restart harness sessions."), "{text}");
    // dist's `bin-aliases` (Cargo.toml): the formula links `axl-server` to the full `axl`.
    assert!(text.contains("\"axl-server\""), "{text}");
    assert!(text.contains("    install_binary_aliases!\n"), "{text}");
    // Inside the class: the original body is intact and the file still ends with `end`.
    // The install step installs the man pages, first thing, once.
    let man = "  def install\n    man1.install Dir[\"man/*.1\"]\n";
    assert_eq!(text.matches("man1.install").count(), 1, "{text}");
    assert!(text.contains(man), "{text}");
    let original = std::fs::read_to_string(FIXTURE).unwrap();
    let body = original.trim_end().strip_suffix("end").unwrap();
    let unmanned = text.replacen(man, "  def install\n", 1);
    assert!(
        unmanned.starts_with(body),
        "the formula body is otherwise unchanged"
    );
    assert!(text.trim_end().ends_with("  end\nend"), "{text}");
    if let Some(valid) = ruby_syntax_ok(&f) {
        assert!(valid, "ruby -c failed:\n{text}");
    } else {
        eprintln!("skipped ruby -c: ruby not installed");
    }

    // Again: unchanged.
    let (ok, out) = inject(&f);
    assert!(ok, "{out}");
    assert!(out.contains("already has"), "{out}");
    assert_eq!(std::fs::read_to_string(&f).unwrap(), text);
}

#[test]
fn an_existing_post_install_or_caveats_is_left_alone() {
    let dir = TempDir::new();
    let f = copy_fixture(&dir);
    let original = std::fs::read_to_string(&f).unwrap();
    let with_caveats = original.replacen(
        "  def install\n",
        "  def caveats\n    \"dist's own\"\n  end\n\n  def install\n",
        1,
    );
    std::fs::write(&f, &with_caveats).unwrap();
    let (ok, out) = inject(&f);
    assert!(ok, "never fails the release: {out}");
    assert!(out.contains("warning"), "{out}");
    assert_eq!(std::fs::read_to_string(&f).unwrap(), with_caveats);
}

#[test]
fn a_missing_or_broken_formula_is_an_error() {
    let dir = TempDir::new();
    let (ok, out) = inject(&dir.0.join("nope.rb"));
    assert!(!ok, "{out}");
    let f = dir.0.join("broken.rb");
    std::fs::write(&f, "class Axle < Formula\n").unwrap();
    let (ok, out) = inject(&f);
    assert!(!ok, "{out}");
    assert_eq!(
        std::fs::read_to_string(&f).unwrap(),
        "class Axle < Formula\n"
    );
}

#[test]
fn the_script_passes_shellcheck() {
    if Command::new("shellcheck")
        .arg("--version")
        .output()
        .is_err()
    {
        eprintln!("skipped: shellcheck not installed");
        return;
    }
    let out = Command::new("shellcheck")
        .args(["-s", "sh", SCRIPT])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
}
