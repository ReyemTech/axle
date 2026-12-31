//! Auto-merge's risk tiers: which changed paths make a pull request high or low risk
//! (`delivery.auto_merge_tiers`). Pure: the setting in, a verdict out.
//!
//! A path matching a `high` glob is high, even when a `low` glob matches it too; a path
//! matching neither takes `default`. A renamed file is checked with both its new and its old
//! path, so moving a file out of a high-risk directory is high risk too. A pull request is
//! high risk when any path is, when its file list is cut short, or when it lists no files.

use globset::{GlobBuilder, GlobMatcher};
use serde::Serialize;
use serde_json::Value;

use super::model::ChangedFile;

/// A pull request's (or one path's) risk tier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Tier {
    High,
    Low,
}

impl Tier {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::High => "high",
            Self::Low => "low",
        }
    }
}

/// One glob of a tier list, compiled. A glob without wildcards also covers everything
/// beneath it, like a git pathspec (and like task paths): `deploy` reads as `deploy/**` too.
#[derive(Debug, Clone)]
pub(crate) struct TierGlob {
    glob: String,
    matcher: Option<GlobMatcher>,
}

impl TierGlob {
    pub(crate) fn new(glob: &str) -> Self {
        let matcher = GlobBuilder::new(glob)
            .literal_separator(true)
            .build()
            .ok()
            .map(|g| g.compile_matcher());
        Self {
            glob: glob.to_string(),
            matcher,
        }
    }

    pub(crate) fn is_match(&self, path: &str) -> bool {
        if !self.glob.contains(['*', '?', '[', '{']) {
            return path == self.glob
                || path
                    .strip_prefix(self.glob.as_str())
                    .is_some_and(|rest| rest.starts_with('/'));
        }
        self.matcher.as_ref().is_some_and(|m| m.is_match(path))
    }
}

/// `delivery.auto_merge_tiers`, compiled.
#[derive(Debug, Clone)]
pub struct RiskTiers {
    high: Vec<TierGlob>,
    low: Vec<TierGlob>,
    default: Tier,
    /// Why every path is high risk regardless of the globs (a preset that does not exist).
    broken: Option<String>,
}

impl RiskTiers {
    /// The tiers from `high` and `low` globs (already normalised, as the setting stores
    /// them) and the tier of a path matching neither.
    pub fn new<S: AsRef<str>>(high: &[S], low: &[S], default: Tier) -> Self {
        let compile = |gs: &[S]| gs.iter().map(|g| TierGlob::new(g.as_ref())).collect();
        Self {
            high: compile(high),
            low: compile(low),
            default,
            broken: None,
        }
    }

    /// The tier of a path matching neither list.
    pub fn default_tier(&self) -> Tier {
        self.default
    }

    /// The tiers from the setting's value. A value the registry does not accept (never the
    /// case for an effective setting) makes every path high risk.
    pub fn from_setting(v: &Value) -> Self {
        let Some(spec) = crate::settings::spec("delivery.auto_merge_tiers") else {
            return Self::all_high();
        };
        let Ok(v) = spec.validate(v) else {
            return Self::all_high();
        };
        let list = |name: &str| -> Vec<String> {
            v[name]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|g| g.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default()
        };
        let default = match v["default"].as_str() {
            Some("low") => Tier::Low,
            _ => Tier::High,
        };
        Self::new(&list("high"), &list("low"), default)
    }

    fn all_high() -> Self {
        Self::new::<&str>(&[], &[], Tier::High)
    }

    /// Tiers that make every pull request high risk, for `why`.
    pub fn all_high_because(why: String) -> Self {
        Self {
            broken: Some(why),
            ..Self::all_high()
        }
    }

    /// The `high` globs, as written.
    pub fn high_globs(&self) -> impl Iterator<Item = &str> {
        self.high.iter().map(|g| g.glob.as_str())
    }

    /// The `low` globs, as written.
    pub fn low_globs(&self) -> impl Iterator<Item = &str> {
        self.low.iter().map(|g| g.glob.as_str())
    }

    /// Why every path is high risk regardless of the globs, when it is.
    pub fn broken(&self) -> Option<&str> {
        self.broken.as_deref()
    }

    /// The tier of one path and the glob that decided it (`None`: the default).
    fn tier_of(&self, path: &str) -> (Tier, Option<&str>) {
        if let Some(g) = self.high.iter().find(|g| g.is_match(path)) {
            return (Tier::High, Some(&g.glob));
        }
        if let Some(g) = self.low.iter().find(|g| g.is_match(path)) {
            return (Tier::Low, Some(&g.glob));
        }
        (self.default, None)
    }
}

/// How one path was tiered.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TierMatch {
    pub path: String,
    /// The glob that matched; `None` when the path matched no glob and took the default.
    pub glob: Option<String>,
    pub tier: Tier,
}

/// A pull request's risk tier and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TierVerdict {
    pub tier: Tier,
    /// Every path checked (a rename's old path too), in file order.
    pub matched: Vec<TierMatch>,
    /// Why the pull request is high risk regardless of its paths, when it is.
    pub reason: Option<String>,
}

/// The risk tier of a pull request changing `files`. `files_complete` is whether `files` is
/// the whole list; a cut list is high risk, since an unlisted file could be anything.
pub fn classify(tiers: &RiskTiers, files: &[ChangedFile], files_complete: bool) -> TierVerdict {
    let mut matched = Vec::new();
    for f in files {
        for path in std::iter::once(&f.path).chain(f.previous_path.as_ref()) {
            let (tier, glob) = tiers.tier_of(path);
            matched.push(TierMatch {
                path: path.clone(),
                glob: glob.map(str::to_string),
                tier,
            });
        }
    }
    let reason = if let Some(why) = &tiers.broken {
        Some(why.clone())
    } else if !files_complete {
        Some("the changed-file list is incomplete, so unlisted files could be high risk".into())
    } else if files.is_empty() {
        Some("no changed files are listed".into())
    } else {
        None
    };
    let tier = if reason.is_some() || matched.iter().any(|m| m.tier == Tier::High) {
        Tier::High
    } else {
        Tier::Low
    };
    TierVerdict {
        tier,
        matched,
        reason,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn file(path: &str) -> ChangedFile {
        ChangedFile {
            path: path.into(),
            additions: 1,
            deletions: 0,
            change: "modified".into(),
            previous_path: None,
        }
    }

    fn renamed(from: &str, to: &str) -> ChangedFile {
        ChangedFile {
            change: "renamed".into(),
            previous_path: Some(from.into()),
            ..file(to)
        }
    }

    fn defaults() -> RiskTiers {
        crate::settings::Effective::defaults().auto_merge_tiers()
    }

    #[test]
    fn high_wins_over_low() {
        let t = RiskTiers::new(&["src/store/**"], &["src/**"], Tier::High);
        let v = classify(&t, &[file("src/store/tasks.rs")], true);
        assert_eq!(v.tier, Tier::High);
        assert_eq!(
            v.matched,
            vec![TierMatch {
                path: "src/store/tasks.rs".into(),
                glob: Some("src/store/**".into()),
                tier: Tier::High,
            }]
        );
        let v = classify(&t, &[file("src/ui/board.rs")], true);
        assert_eq!(v.tier, Tier::Low);
        assert_eq!(v.matched[0].glob.as_deref(), Some("src/**"));
        // One high path makes the whole pull request high.
        let v = classify(&t, &[file("src/ui/board.rs"), file("src/store/x.rs")], true);
        assert_eq!(v.tier, Tier::High);
    }

    #[test]
    fn unmatched_paths_take_the_default() {
        let high = RiskTiers::new(&["migrations/**"], &["docs/**"], Tier::High);
        let low = RiskTiers::new(&["migrations/**"], &["docs/**"], Tier::Low);
        let files = [file("docs/a.md"), file("README.md")];
        let v = classify(&high, &files, true);
        assert_eq!(v.tier, Tier::High);
        assert_eq!(v.matched[1].glob, None);
        assert_eq!(v.matched[1].tier, Tier::High);
        assert_eq!(classify(&low, &files, true).tier, Tier::Low);
        assert_eq!(
            classify(&low, &[file("migrations/x.sql")], true).tier,
            Tier::High
        );
    }

    #[test]
    fn renames_count_both_paths() {
        let t = RiskTiers::new(&["src/store/**"], &[], Tier::Low);
        let into = classify(&t, &[renamed("src/ui/x.rs", "src/store/x.rs")], true);
        assert_eq!(into.tier, Tier::High);
        let out = classify(&t, &[renamed("src/store/x.rs", "src/ui/x.rs")], true);
        assert_eq!(out.tier, Tier::High);
        assert_eq!(out.matched.len(), 2);
        assert_eq!(out.matched[1].path, "src/store/x.rs");
        assert_eq!(out.matched[1].tier, Tier::High);
        let neither = classify(&t, &[renamed("src/ui/a.rs", "src/ui/b.rs")], true);
        assert_eq!(neither.tier, Tier::Low);
    }

    #[test]
    fn an_incomplete_or_empty_list_is_high() {
        let t = RiskTiers::new::<&str>(&[], &[], Tier::Low);
        let v = classify(&t, &[file("README.md")], false);
        assert_eq!(v.tier, Tier::High);
        assert!(v.reason.unwrap().contains("incomplete"));
        let v = classify(&t, &[], true);
        assert_eq!(v.tier, Tier::High);
        assert!(v.matched.is_empty());
        assert!(v.reason.is_some());
        let v = classify(&t, &[file("README.md")], true);
        assert_eq!((v.tier, v.reason), (Tier::Low, None));
    }

    #[test]
    fn default_tiers_guard_the_risky_paths() {
        let t = defaults();
        for high in [
            "migrations/sqlite/0001_init.sql",
            "src/store/tasks.rs",
            "src/delivery/github/credentials.rs",
            "src/auth/token.rs",
            "src/authz/policy.rs",
            ".github/workflows/ci.yml",
            "Cargo.toml",
            "Cargo.lock",
            "Dockerfile",
            "Dockerfile.dev",
            "deploy/helm/values.yaml",
        ] {
            let v = classify(&t, &[file(high)], true);
            assert!(v.matched[0].glob.is_some(), "{high}");
            assert_eq!(v.tier, Tier::High, "{high}");
        }
        // Not covered by a glob: the default, high.
        let v = classify(&t, &[file("src/ui/board.rs")], true);
        assert_eq!((v.tier, v.matched[0].glob.clone()), (Tier::High, None));
        // `*` does not cross `/`: a nested Cargo.toml is not the root one.
        assert_eq!(
            classify(&t, &[file("crates/x/Cargo.toml")], true).matched[0].glob,
            None
        );
    }

    #[test]
    fn from_setting_reads_the_value() {
        let t = RiskTiers::from_setting(&json!({
            "high": ["src/store"], "low": ["docs/**", "src/**"], "default": "low"
        }));
        // A literal directory covers what is beneath it.
        assert_eq!(
            classify(&t, &[file("src/store/a.rs")], true).tier,
            Tier::High
        );
        assert_eq!(classify(&t, &[file("src/storex.rs")], true).tier, Tier::Low);
        assert_eq!(classify(&t, &[file("Makefile")], true).tier, Tier::Low);
        // A value the registry refuses makes everything high.
        let bad = RiskTiers::from_setting(&json!({"high": "x"}));
        assert_eq!(classify(&bad, &[file("docs/a.md")], true).tier, Tier::High);
    }
}
