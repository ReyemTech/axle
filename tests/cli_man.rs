//! `axl --help` in sections, and the man pages `axl man` writes: one per visible command and
//! nested command, each with NAME and SYNOPSIS, and the committed copies in `man/` (which the
//! release archives ship) current.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

const AXL: &str = env!("CARGO_BIN_EXE_axl");

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn pages(dir: &Path) -> BTreeMap<String, String> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "1"))
        .map(|p| {
            (
                p.file_name().unwrap().to_string_lossy().into_owned(),
                std::fs::read_to_string(&p).unwrap(),
            )
        })
        .collect()
}

fn generated() -> (TempDir, BTreeMap<String, String>) {
    let dir = TempDir(std::env::temp_dir().join(format!("axl-man-{}", uuid::Uuid::now_v7())));
    let out = Command::new(AXL)
        .args(["man", "--out"])
        .arg(&dir.0)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let p = pages(&dir.0);
    (dir, p)
}

#[test]
fn the_top_level_help_matches_its_snapshot() {
    let out = Command::new(AXL).arg("--help").output().unwrap();
    assert!(out.status.success());
    let help = String::from_utf8(out.stdout).unwrap();
    let want = include_str!("fixtures/cli/help.txt");
    assert_eq!(
        help, want,
        "the top-level help changed; if that is intended, write tests/fixtures/cli/help.txt \
         again (`axl --help > tests/fixtures/cli/help.txt`)"
    );
    // Per-command help is clap's own, with its command list.
    let out = Command::new(AXL)
        .args(["github", "--help"])
        .output()
        .unwrap();
    let github = String::from_utf8(out.stdout).unwrap();
    assert!(github.contains("Commands:"), "{github}");
    assert!(!github.contains("Get started:"), "{github}");
}

#[test]
fn one_man_page_per_visible_command_each_with_name_and_synopsis() {
    let (_dir, pages) = generated();
    assert!(pages.contains_key("axl.1"));
    // Every visible top-level command and some nested ones have a page; hidden ones do not.
    for name in [
        "axl-install.1",
        "axl-login.1",
        "axl-github.1",
        "axl-github-repos.1",
        "axl-github-repos-sync.1",
        "axl-service.1",
        "axl-bridge.1",
        "axl-gemini.1",
    ] {
        assert!(
            pages.contains_key(name),
            "{name} missing: {:?}",
            pages.keys()
        );
    }
    for hidden in [
        "axl-man.1",
        "axl-statusline.1",
        "axl-help.1",
        "axl-github-help.1",
    ] {
        assert!(!pages.contains_key(hidden), "{hidden}");
    }
    let version = env!("CARGO_PKG_VERSION");
    for (name, text) in &pages {
        // No page carries the version, so a release's bump never makes `man/` stale.
        let th = text.lines().find(|l| l.starts_with(".TH ")).unwrap();
        assert!(th.trim_end().ends_with(" axl"), "{name}: {th}");
        assert!(
            !text.contains(version),
            "{name} carries the version {version}"
        );
        assert!(text.contains(".SH NAME"), "{name}");
        assert!(text.contains(".SH SYNOPSIS"), "{name}");
    }
    // The top page lists the commands in the help's sections.
    let top = &pages["axl.1"];
    for heading in [
        "Get started",
        "Projects & work",
        "GitHub & delivery",
        "Run a server",
    ] {
        assert!(top.contains(&format!(".SS \"{heading}\"")), "{heading}");
    }
    // Each entry links a page that exists; a hidden command (no page) is named as typed.
    assert!(top.contains("\\fBaxl\\-install\\fR(1)"), "{top}");
    assert!(top.contains("\\fBaxl statusline\\fR\n"), "{top}");
    for link in top
        .split("\\fB")
        .skip(1)
        .filter_map(|l| l.split_once("\\fR(1)").map(|(n, _)| n))
    {
        let page = format!("{}.1", link.replace("\\-", "-"));
        assert!(
            pages.contains_key(&page),
            "axl.1 links {page}, which does not exist"
        );
    }
    // An optional subcommand with its own arguments has a separate usage line.
    let check = &pages["axl-check.1"];
    let synopsis = check.split(".SH SYNOPSIS\n").nth(1).unwrap();
    assert!(
        !synopsis.lines().next().unwrap().contains("command"),
        "{check}"
    );
    assert!(
        synopsis.contains("\n.br\n\\fBaxl check\\fR <\\fIcommand\\fR>"),
        "{check}"
    );
    let init = &pages["axl-check-init.1"];
    assert!(init.contains("axl check init"), "{init}");
    // A nested page names the command as typed and links its own subcommands.
    let github = &pages["axl-github.1"];
    assert!(github.contains("\\fBaxl github\\fR"), "{github}");
    assert!(
        github.contains("\\fBaxl\\-github\\-repos\\fR(1)"),
        "{github}"
    );
}

#[test]
fn the_committed_man_pages_are_current() {
    let (_dir, fresh) = generated();
    let committed = pages(&Path::new(env!("CARGO_MANIFEST_DIR")).join("man"));
    let names = |m: &BTreeMap<String, String>| m.keys().cloned().collect::<Vec<_>>();
    assert_eq!(
        names(&committed),
        names(&fresh),
        "man/ is stale: run `cargo run -- man --out man` (and delete pages of removed commands)"
    );
    for (name, text) in &fresh {
        assert_eq!(
            &committed[name], text,
            "man/{name} is stale: run `cargo run -- man --out man`"
        );
    }
}
