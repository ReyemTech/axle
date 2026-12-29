//! `axl worktree add` end to end: the binary in a temp git repository with a
//! `.worktreeinclude` and a `[worktree]` table in `.axle/config.toml`.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const AXL: &str = env!("CARGO_BIN_EXE_axl");

struct Dir(PathBuf);

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Git and axl without the user's or the system's git config.
fn isolated<'a>(cmd: &'a mut Command, dir: &Path) -> &'a mut Command {
    cmd.current_dir(dir)
        .env("HOME", dir)
        .env_remove("AXL_TOKEN")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.com")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.com")
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = isolated(&mut Command::new("git"), dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn axl(dir: &Path, args: &[&str]) -> Output {
    isolated(&mut Command::new(AXL), dir)
        .arg("worktree")
        .arg("add")
        .args(args)
        .output()
        .unwrap()
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn write(path: &Path, body: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, body).unwrap();
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap()
}

/// A temp dir holding `repo/` (on `main`, one commit) and room beside it. The repo
/// ignores `.env`, `*.log`, `local.txt`, `node_modules`; `.worktreeinclude` names `.env`,
/// `tracked.txt` and `notes.txt`, the config adds `local.txt` and shares `node_modules`.
fn setup() -> (Dir, PathBuf) {
    let tmp = std::env::temp_dir().join(format!("axl-wt-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&tmp).unwrap();
    let tmp = Dir(tmp.canonicalize().unwrap());
    let repo = tmp.0.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    write(
        &repo.join(".gitignore"),
        ".env\n*.log\nlocal.txt\nnode_modules\n.worktrees\n",
    );
    write(
        &repo.join(".worktreeinclude"),
        "# copied\n.env\ntracked.txt\nnotes.txt\n",
    );
    write(
        &repo.join(".axle/config.toml"),
        "version = 1\n\n[worktree]\ninclude = [\"local.txt\"]\nshared_dirs = [\"node_modules\"]\n",
    );
    write(&repo.join("tracked.txt"), "committed\n");
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "one"]);
    // Local state: ignored files, a modified tracked file, an untracked one.
    write(&repo.join(".env"), "SECRET=hunter2\n");
    write(&repo.join("local.txt"), "local\n");
    write(&repo.join("debug.log"), "not included\n");
    write(&repo.join("tracked.txt"), "modified locally\n");
    write(&repo.join("notes.txt"), "untracked, not ignored\n");
    write(&repo.join("node_modules/pkg/index.js"), "x\n");
    (tmp, repo)
}

fn worktree_count(repo: &Path) -> usize {
    git(repo, &["worktree", "list", "--porcelain"])
        .lines()
        .filter(|l| l.starts_with("worktree "))
        .count()
}

#[test]
fn worktree_add_default_path_copies_included_ignored_files_and_links_shared_dirs() {
    let (_tmp, repo) = setup();
    let out = axl(&repo, &["axl-1234abcd"]);
    assert!(out.status.success(), "{}", text(&out));
    let wt = repo.join(".worktrees/axl-1234abcd");
    assert_eq!(git(&wt, &["branch", "--show-current"]), "axl-1234abcd");
    assert_eq!(read(&wt.join(".env")), "SECRET=hunter2\n");
    assert_eq!(read(&wt.join("local.txt")), "local\n");
    // Not included, tracked, or not ignored: never copied.
    assert!(!wt.join("debug.log").exists());
    assert_eq!(read(&wt.join("tracked.txt")), "committed\n");
    assert!(!wt.join("notes.txt").exists());
    let link = wt.join("node_modules");
    assert!(
        std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(
        std::fs::read_link(&link).unwrap(),
        repo.join("node_modules")
    );
    // File contents stay out of the output.
    assert!(!text(&out).contains("hunter2"), "{}", text(&out));
    // Private metadata marks it managed and lists what was made.
    let git_dir = git(&wt, &["rev-parse", "--absolute-git-dir"]);
    let meta: serde_json::Value =
        serde_json::from_str(&read(&Path::new(&git_dir).join("axle-worktree.json"))).unwrap();
    assert_eq!(meta["managed"], true);
    assert_eq!(meta["short_id"], "axl-1234abcd");
    assert_eq!(meta["copied"], serde_json::json!([".env", "local.txt"]));
    assert_eq!(meta["linked"], serde_json::json!(["node_modules"]));
    // The source is untouched.
    assert_eq!(read(&repo.join("tracked.txt")), "modified locally\n");
    assert_eq!(read(&repo.join(".env")), "SECRET=hunter2\n");
}

#[test]
fn worktree_add_overrides_path_branch_and_base() {
    let (tmp, repo) = setup();
    let first = git(&repo, &["rev-parse", "HEAD"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "two"]);
    let out = axl(
        &repo,
        &[
            "axl-1234abcd",
            "--path",
            "../elsewhere/wt",
            "--branch",
            "feat/axl-1234abcd-x",
            "--base",
            &first,
        ],
    );
    assert!(out.status.success(), "{}", text(&out));
    let wt = tmp.0.join("elsewhere/wt");
    assert_eq!(
        git(&wt, &["branch", "--show-current"]),
        "feat/axl-1234abcd-x"
    );
    assert_eq!(git(&wt, &["rev-parse", "HEAD"]), first);
    assert_eq!(read(&wt.join(".env")), "SECRET=hunter2\n");
    assert!(!repo.join(".worktrees").exists());
}

#[test]
fn worktree_add_refuses_traversal_and_git_paths() {
    let cases = [
        ("include = [\"../outside\"]", None),
        ("include = [\".git/config\"]", None),
        ("shared_dirs = [\"../outside\"]", None),
        ("shared_dirs = [\"/etc\"]", None),
        ("shared_dirs = [\".git\"]", None),
        ("", Some("../outside\n")),
        ("", Some("sub/.git/HEAD\n")),
    ];
    for (table, include) in cases {
        let (_tmp, repo) = setup();
        write(
            &repo.join(".axle/config.toml"),
            &format!("version = 1\n[worktree]\n{table}\n"),
        );
        if let Some(body) = include {
            write(&repo.join(".worktreeinclude"), body);
        }
        let out = axl(&repo, &["axl-1234abcd"]);
        assert!(!out.status.success(), "{table} {include:?}: {}", text(&out));
        assert!(text(&out).contains("nothing created"), "{}", text(&out));
        assert!(!repo.join(".worktrees").exists());
        assert_eq!(worktree_count(&repo), 1);
        assert_eq!(git(&repo, &["branch", "--list", "axl-1234abcd"]), "");
    }
}

#[test]
fn worktree_add_refuses_symlink_escape() {
    // An included ignored file that is a symlink out of the repository.
    let (tmp, repo) = setup();
    write(&tmp.0.join("outside/secret.txt"), "outside\n");
    std::fs::remove_file(repo.join(".env")).unwrap();
    std::os::unix::fs::symlink(tmp.0.join("outside/secret.txt"), repo.join(".env")).unwrap();
    let out = axl(&repo, &["axl-1234abcd"]);
    assert!(!out.status.success(), "{}", text(&out));
    assert!(!repo.join(".worktrees").exists());
    assert!(
        std::fs::symlink_metadata(repo.join(".env"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(read(&tmp.0.join("outside/secret.txt")), "outside\n");

    // A shared dir that is a symlink out of the repository.
    let (tmp, repo) = setup();
    std::fs::create_dir_all(tmp.0.join("outside")).unwrap();
    std::fs::remove_dir_all(repo.join("node_modules")).unwrap();
    std::os::unix::fs::symlink(tmp.0.join("outside"), repo.join("node_modules")).unwrap();
    let out = axl(&repo, &["axl-1234abcd"]);
    assert!(!out.status.success(), "{}", text(&out));
    assert!(!repo.join(".worktrees").exists());
    assert_eq!(worktree_count(&repo), 1);
}

#[test]
fn worktree_add_refuses_symlinked_parent_from_the_base_branch() {
    // The base branch tracks `cache` as a symlink to a directory outside the repository;
    // linking the nested shared dir `cache/new/pkg` must not create `new` out there.
    let (tmp, repo) = setup();
    let outside = tmp.0.join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    write(
        &repo.join(".axle/config.toml"),
        "version = 1\n\n[worktree]\nshared_dirs = [\"cache/new/pkg\"]\n",
    );
    write(
        &repo.join(".gitignore"),
        ".env\n*.log\nlocal.txt\nnode_modules\n.worktrees\ncache\n",
    );
    git(&repo, &["add", ".axle/config.toml", ".gitignore"]);
    git(&repo, &["commit", "-qm", "share cache"]);
    git(&repo, &["checkout", "-q", "-b", "other"]);
    std::os::unix::fs::symlink(&outside, repo.join("cache")).unwrap();
    git(&repo, &["add", "-f", "cache"]);
    git(&repo, &["commit", "-qm", "track cache link"]);
    git(&repo, &["checkout", "-q", "main"]);
    write(&repo.join("cache/new/pkg/index.js"), "x\n");
    let out = axl(&repo, &["axl-1234abcd", "--base", "other"]);
    assert_eq!(
        std::fs::read_dir(&outside).unwrap().count(),
        0,
        "{}",
        text(&out)
    );
    assert!(!out.status.success(), "{}", text(&out));
    assert!(text(&out).contains("link cache/new/pkg"), "{}", text(&out));
    assert!(text(&out).contains("refusing"), "{}", text(&out));
}

#[test]
fn worktree_add_refuses_collision_and_never_overwrites() {
    // The destination already exists.
    let (_tmp, repo) = setup();
    write(&repo.join(".worktrees/axl-1234abcd/keep.txt"), "mine\n");
    let out = axl(&repo, &["axl-1234abcd"]);
    assert!(!out.status.success(), "{}", text(&out));
    assert!(text(&out).contains("already exists"), "{}", text(&out));
    assert_eq!(
        read(&repo.join(".worktrees/axl-1234abcd/keep.txt")),
        "mine\n"
    );
    assert_eq!(worktree_count(&repo), 1);

    // The base branch tracks `.env`: the copy is skipped, the checked-out file kept, the
    // worktree left in place and the failure reported.
    let (_tmp, repo) = setup();
    git(&repo, &["checkout", "-q", "-b", "other"]);
    std::fs::rename(repo.join(".env"), repo.join(".env.local")).unwrap();
    write(&repo.join(".env"), "TRACKED\n");
    git(&repo, &["add", "-f", ".env"]);
    git(&repo, &["commit", "-qm", "track env"]);
    git(&repo, &["checkout", "-q", "main"]);
    std::fs::rename(repo.join(".env.local"), repo.join(".env")).unwrap();
    let out = axl(&repo, &["axl-1234abcd", "--base", "other"]);
    assert!(!out.status.success(), "{}", text(&out));
    assert!(text(&out).contains("copy .env"), "{}", text(&out));
    assert!(text(&out).contains("nothing was removed"), "{}", text(&out));
    let wt = repo.join(".worktrees/axl-1234abcd");
    assert_eq!(read(&wt.join(".env")), "TRACKED\n");
    assert_eq!(read(&wt.join("local.txt")), "local\n");
    assert_eq!(worktree_count(&repo), 2);
    assert_eq!(read(&repo.join(".env")), "SECRET=hunter2\n");
}

#[test]
fn worktree_add_config_table_is_checked_by_the_server_parser() {
    use axle::settings::{ConfigFile, parse_config};
    let ok = "version = 1\n[worktree]\ninclude = [\".env\"]\nshared_dirs = [\"target\"]\n\
              [worktree.cleanup]\nidle_days = 14\n";
    let parsed = parse_config(ConfigFile::Repo, ok).unwrap();
    assert!(parsed.settings.is_empty(), "never a setting");
    let bad = "version = 1\n[worktree]\nshared_dirs = [\"../x\"]\nother = 1\n";
    assert!(parse_config(ConfigFile::Repo, bad).is_err());
    let config =
        axle::cli::worktree::parse_table(&"cleanup = {}".parse::<toml::Table>().unwrap().into())
            .unwrap();
    assert_eq!(
        config.cleanup.idle_days, None,
        "idle cleanup off by default"
    );
}
