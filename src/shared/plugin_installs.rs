//! The installed-plugin report the SessionStart hook sends to `POST /v1/plugin-installs`
//! (`hook::plugins`, `service::plugin_installs`).
use serde::{Deserialize, Serialize};

/// At most this many installed plugins are read from one report.
pub const MAX_REPORTED: usize = 500;
/// One installed plugin as the hook reads it from the harness's plugin files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstalledPlugin {
    /// `name@marketplace`.
    pub plugin: String,
    /// The marketplace's GitHub `owner/repo`, when it is a GitHub marketplace.
    #[serde(default)]
    pub marketplace_repo: Option<String>,
    /// `user`, `project` or `local`; a `project` or `local` entry is only sent for the
    /// session's own folder.
    pub scope: String,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub git_commit_sha: Option<String>,
    /// The marketplace's `autoUpdate` switch: the harness updates it on its own.
    #[serde(default)]
    pub auto_update: Option<bool>,
    /// The npm package an OpenCode plugin entry names (without its version); `None` for
    /// Claude Code and Codex installs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package: Option<String>,
}

/// A GitHub `owner/repo`: each part ASCII letters, digits, `-`, `_` and `.`, not starting
/// with `-` or `.`. Nothing else ever reaches a command line.
pub fn valid_repo(repo: &str) -> bool {
    let mut parts = repo.split('/');
    let ok = |p: Option<&str>| p.is_some_and(|p| valid_name(p) && p.len() <= 100);
    ok(parts.next()) && ok(parts.next()) && parts.next().is_none()
}

/// A plugin name: 1–64 ASCII letters, digits, `-`, `_` and `.`, not starting with `-` or `.`.
pub fn valid_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && !name.starts_with(['-', '.'])
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// A full 40-hex commit SHA.
pub fn valid_commit(commit: &str) -> bool {
    commit.len() == 40 && commit.bytes().all(|b| b.is_ascii_hexdigit())
}

/// An npm package name: `name` or `@scope/name`, each part 1–100 lowercase ASCII letters,
/// digits, `-`, `_` and `.`, not starting with `-`, `_` or `.`.
pub fn valid_package(package: &str) -> bool {
    let part = |p: &str| {
        (1..=100).contains(&p.len())
            && !p.starts_with(['-', '_', '.'])
            && p.bytes().all(|b| {
                b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_' | b'.')
            })
    };
    match package.strip_prefix('@') {
        Some(scoped) => scoped
            .split_once('/')
            .is_some_and(|(scope, name)| part(scope) && part(name)),
        None => part(package),
    }
}

/// An exact package version: a complete semantic version, `MAJOR.MINOR.PATCH` with an
/// optional `-prerelease` and `+build` in the strict semver grammar, at most 64 bytes. npm
/// reads partials (`1`, `1.2`) and `x`, `X` or `*` as ranges, so they are refused.
pub fn valid_version(version: &str) -> bool {
    let ident =
        |p: &str| !p.is_empty() && p.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
    let number = |p: &str| {
        !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) && (p == "0" || !p.starts_with('0'))
    };
    let (rest, build) = match version.split_once('+') {
        Some((r, b)) => (r, Some(b)),
        None => (version, None),
    };
    let (core, pre) = match rest.split_once('-') {
        Some((c, p)) => (c, Some(p)),
        None => (rest, None),
    };
    let parts: Vec<&str> = core.split('.').collect();
    version.len() <= 64
        && parts.len() == 3
        && parts.iter().all(|p| number(p))
        && pre.is_none_or(|p| {
            p.split('.')
                .all(|i| ident(i) && (!i.bytes().all(|b| b.is_ascii_digit()) || number(i)))
        })
        && build.is_none_or(|b| b.split('.').all(ident))
}

/// An npm package spec (`pkg`, `pkg@1.2.3`, `@scope/pkg@1.2.3`) as its package and version;
/// `None` for anything else (a path, a URL, a git spec).
pub fn split_package(spec: &str) -> Option<(&str, Option<&str>)> {
    // Byte slicing below needs ASCII; a package name is ASCII anyway.
    if !spec.is_ascii() {
        return None;
    }
    let (package, version) = match spec[1.min(spec.len())..].rfind('@') {
        Some(i) => (&spec[..i + 1], Some(&spec[i + 2..])),
        None => (spec, None),
    };
    valid_package(package).then_some((package, version))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn package_specs_split_into_package_and_version() {
        assert_eq!(split_package("pkg"), Some(("pkg", None)));
        assert_eq!(split_package("pkg@1.2.3"), Some(("pkg", Some("1.2.3"))));
        assert_eq!(split_package("@s/pkg"), Some(("@s/pkg", None)));
        assert_eq!(
            split_package("@s/pkg@1.0.0-beta"),
            Some(("@s/pkg", Some("1.0.0-beta")))
        );
        for bad in [
            "",
            "@",
            "./x",
            "file:../x",
            "git+https://x/y",
            "Pkg",
            "a b",
            "@s",
            "x;id",
            "é",
            "ñx@1.0.0",
        ] {
            assert_eq!(split_package(bad), None, "{bad:?}");
        }
        for good in [
            "1.2.3",
            "0.1.0-rc.1+b2",
            "10.0.0-alpha-1",
            "1.0.0+20130313.sha-5",
        ] {
            assert!(valid_version(good), "{good:?}");
        }
        for bad in [
            "",
            "^1.2",
            "latest",
            "1.2 x",
            "1;id",
            "1",
            "1.2",
            "1.x",
            "1.2.x",
            "1.2.X",
            "1.2.*",
            "*",
            "x",
            "01.2.3",
            "1.02.3",
            "1.2.3-",
            "1.2.3-01",
            "1.2.3-a..b",
            "1.2.3+",
            "1.2.3.4",
            "1.2.3 || 2.0.0",
            ">=1.2.3",
        ] {
            assert!(!valid_version(bad), "{bad:?}");
        }
    }
}
