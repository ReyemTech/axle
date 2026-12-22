//! Auto-merge risk-tier presets: the built-in ones (the TOML files beside this module,
//! shipped in the binary) and the owner's own (`delivery.auto_merge_presets`), and how a
//! `delivery.auto_merge_tiers` value that names some resolves.
//!
//! A tiers value may name presets (`"presets": ["laravel", "react", "custom:mine"]`). Each
//! one is a layer, and the value's own `high`, `low` and `default` are the last layer. The
//! layers merge into one set of tiers: the union of the `high` globs and of the `low` globs
//! (a high glob still beats a low one), and a `high` default when any layer says `high`. A
//! project's own lines can only add; loosening a preset means forking it. A name that does
//! not resolve makes every path high risk, with the reason in words.

use std::sync::LazyLock;

use serde::Deserialize;
use serde_json::Value;

use super::risk_tiers::Tier;

/// The prefix of a custom preset's name in a tiers value's `presets`.
pub const CUSTOM_PREFIX: &str = "custom:";

/// A marker that suggests a preset fits a repository: a file matching the glob `file` (from
/// the repository root), holding `contains` when set. Any one marker is enough. The server
/// has no repository tree; an agent reads these and checks its own checkout.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Detect {
    pub file: String,
    #[serde(default)]
    pub contains: Option<String>,
}

/// One preset: a layer of tiers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Preset {
    /// The name a tiers value's `presets` uses: `rust`, or `custom:mine`.
    pub key: String,
    pub name: String,
    pub description: String,
    pub high: Vec<String>,
    pub low: Vec<String>,
    pub default: Tier,
    pub detect: Vec<Detect>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PresetFile {
    name: String,
    description: String,
    default: String,
    high: Vec<String>,
    low: Vec<String>,
    #[serde(default)]
    detect: Vec<Detect>,
}

/// The built-in presets' files, by key, in the order the editor lists them.
const FILES: &[(&str, &str)] = &[
    ("rust", include_str!("tier_presets/rust.toml")),
    ("node", include_str!("tier_presets/node.toml")),
    ("react", include_str!("tier_presets/react.toml")),
    ("nextjs", include_str!("tier_presets/nextjs.toml")),
    ("laravel", include_str!("tier_presets/laravel.toml")),
    ("helm", include_str!("tier_presets/helm.toml")),
    ("terraform", include_str!("tier_presets/terraform.toml")),
    ("docs", include_str!("tier_presets/docs.toml")),
];

fn tier(s: &str) -> Tier {
    if s == "low" { Tier::Low } else { Tier::High }
}

static BUILTIN: LazyLock<Vec<Preset>> = LazyLock::new(|| {
    FILES
        .iter()
        .map(|(key, text)| {
            // The files ship in the binary; `builtin_files_parse` keeps them valid.
            let f: PresetFile = toml::from_str(text)
                .unwrap_or_else(|e| panic!("built-in preset {key} is not valid: {e}"));
            Preset {
                key: (*key).to_string(),
                name: f.name,
                description: f.description,
                high: f.high,
                low: f.low,
                default: tier(&f.default),
                detect: f.detect,
            }
        })
        .collect()
});

/// The built-in presets.
pub fn builtin() -> &'static [Preset] {
    &BUILTIN
}

/// The tiers every layer merges into.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    pub high: Vec<String>,
    pub low: Vec<String>,
    pub default: Tier,
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array()
        .map(|a| {
            a.iter()
                .filter_map(|g| g.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// The preset `key` names, if it exists: a built-in, or `custom:<name>` from `custom`
/// (`delivery.auto_merge_presets`, as the registry stores it).
pub fn find(key: &str, custom: &Value) -> Option<Preset> {
    if let Some(name) = key
        .strip_prefix(CUSTOM_PREFIX)
        .or_else(|| key.strip_prefix("local."))
    {
        let p = if key.starts_with("local.") {
            custom.get(key)?
        } else {
            custom.get(name)?
        };
        let detect = if key.starts_with("local.") {
            p.get("detect")
                .cloned()
                .and_then(|value| serde_json::from_value(value).ok())
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        return Some(Preset {
            key: key.to_string(),
            name: name.to_string(),
            description: p["description"].as_str().unwrap_or_default().to_string(),
            high: strings(&p["high"]),
            low: strings(&p["low"]),
            default: tier(p["default"].as_str().unwrap_or("high")),
            detect,
        });
    }
    builtin().iter().find(|p| p.key == key).cloned()
}

/// `tiers` (a `delivery.auto_merge_tiers` value, as the registry stores it) with the presets
/// it names merged in, or why it cannot be (a name that does not resolve).
pub fn resolve(tiers: &Value, custom: &Value) -> Result<Resolved, String> {
    let mut out = Resolved {
        high: vec![],
        low: vec![],
        default: Tier::Low,
    };
    let mut add = |high: Vec<String>, low: Vec<String>, default: Tier| {
        for (list, globs) in [(&mut out.high, high), (&mut out.low, low)] {
            for g in globs {
                if !list.contains(&g) {
                    list.push(g);
                }
            }
        }
        if default == Tier::High {
            out.default = Tier::High;
        }
    };
    for key in strings(&tiers["presets"]) {
        let p = find(&key, custom).ok_or_else(|| {
            format!(
                "the auto-merge risk tiers name the preset \"{key}\", which does not exist, so \
                 every path is high risk"
            )
        })?;
        add(p.high, p.low, p.default);
    }
    add(
        strings(&tiers["high"]),
        strings(&tiers["low"]),
        tier(tiers["default"].as_str().unwrap_or("high")),
    );
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::delivery::engine::model::ChangedFile;
    use crate::delivery::engine::risk_tiers::{RiskTiers, classify};
    use serde_json::json;

    fn tier_of(key: &str, path: &str) -> Tier {
        let p = find(key, &json!({})).unwrap();
        let t = RiskTiers::new(&p.high, &p.low, p.default);
        let file = ChangedFile {
            path: path.into(),
            additions: 1,
            deletions: 0,
            change: "modified".into(),
            previous_path: None,
        };
        classify(&t, &[file], true).tier
    }

    #[test]
    fn local_preset_takes_precedence_over_same_named_owner_preset() {
        let presets = json!({
            "same": {"description":"owner", "default":"low", "high":[], "low":["owner/**"]},
            "local.same": {
                "description":"repo", "default":"high", "high":["repo/**"], "low":[],
                "detect":[{"file":"Cargo.toml", "contains":"[workspace]"}]
            }
        });
        let local = find("local.same", &presets).unwrap();
        assert_eq!(local.name, "same");
        assert_eq!(local.high, ["repo/**"]);
        assert_eq!(local.default, Tier::High);
        assert_eq!(
            local.detect,
            [Detect {
                file: "Cargo.toml".into(),
                contains: Some("[workspace]".into()),
            }]
        );
        assert!(find("local.same", &json!({"same": presets["same"]})).is_none());
    }

    #[test]
    fn builtin_files_parse() {
        let keys: Vec<&str> = builtin().iter().map(|p| p.key.as_str()).collect();
        assert_eq!(
            keys,
            [
                "rust",
                "node",
                "react",
                "nextjs",
                "laravel",
                "helm",
                "terraform",
                "docs"
            ]
        );
        for p in builtin() {
            assert!(!p.name.is_empty() && !p.description.is_empty(), "{}", p.key);
            assert!(!p.detect.is_empty(), "{} has no detect rule", p.key);
            // Every built-in is high by default: only what a preset lists can be low.
            assert_eq!(p.default, Tier::High, "{}", p.key);
            // Each glob is stored as the setting would store it, so a fork round-trips.
            for g in p.high.iter().chain(&p.low) {
                assert_eq!(
                    crate::store::normalize_glob(g).as_deref(),
                    Ok(g.as_str()),
                    "{}: {g}",
                    p.key
                );
            }
            let (_, high) = crate::settings::check(
                crate::settings::SettingScope::User,
                "delivery.auto_merge_tiers",
                &json!({"high": p.high, "low": p.low, "default": "high"}),
            )
            .unwrap();
            assert_eq!(
                high["high"].as_array().unwrap().len(),
                p.high.len(),
                "{}",
                p.key
            );
        }
    }

    /// Golden tables: each preset's verdict on the paths that matter most. A low here
    /// means auto-merge may merge it, so add a row with every glob change.
    #[test]
    fn golden_tiers() {
        use Tier::{High, Low};
        let table: &[(&str, &[(&str, Tier)])] = &[
            (
                "rust",
                &[
                    ("Cargo.toml", High),
                    ("crates/x/Cargo.toml", High),
                    ("Cargo.lock", High),
                    ("build.rs", High),
                    ("rust-toolchain.toml", High),
                    ("migrations/0001_init.sql", High),
                    ("crates/db/migrations/1.sql", High),
                    ("src/auth/token.rs", High),
                    (".github/workflows/ci.yml", High),
                    (".github/PULL_REQUEST_TEMPLATE.md", High),
                    ("Dockerfile", High),
                    (".env.example", High),
                    ("src/main.rs", High),
                    ("docs/guide.md", Low),
                    ("docs/conf.py", High),
                    ("README.md", Low),
                    ("tests/store.rs", Low),
                    ("crates/x/tests/a.rs", Low),
                    ("benches/b.rs", Low),
                    ("tests/fixtures/.env", High),
                    ("examples/x/Cargo.lock", High),
                ],
            ),
            (
                "node",
                &[
                    ("package.json", High),
                    ("packages/a/package.json", High),
                    ("pnpm-lock.yaml", High),
                    ("prisma/schema.prisma", High),
                    ("src/auth/session.ts", High),
                    (".env", High),
                    ("src/index.ts", High),
                    ("src/a.test.ts", Low),
                    ("src/__tests__/a.ts", Low),
                    ("docs/api.md", Low),
                    ("tests/fixture/package-lock.json", High),
                    ("test/.npmrc", High),
                ],
            ),
            (
                "react",
                &[
                    ("package.json", High),
                    ("vite.config.ts", High),
                    ("src/auth/login.tsx", High),
                    ("src/App.tsx", High),
                    ("src/Button.stories.tsx", Low),
                    ("src/Button.test.tsx", Low),
                    ("src/locales/de.json", Low),
                    ("src/i18n/config.ts", High),
                    ("src/locales/index.js", High),
                    ("public/logo.png", Low),
                    ("src/locales/package.json", High),
                ],
            ),
            (
                "nextjs",
                &[
                    ("next.config.mjs", High),
                    ("middleware.ts", High),
                    ("app/api/users/route.ts", High),
                    ("pages/api/login.ts", High),
                    ("app/page.tsx", High),
                    ("public/hero.webp", Low),
                    ("components/Card.stories.tsx", Low),
                    ("src/middleware.ts", High),
                    ("public/.env", High),
                ],
            ),
            (
                "laravel",
                &[
                    ("database/migrations/2024_01_01_create_users.php", High),
                    ("config/auth.php", High),
                    ("routes/web.php", High),
                    ("app/Http/Middleware/Auth.php", High),
                    ("app/Http/Controllers/Auth/LoginController.php", High),
                    ("composer.lock", High),
                    ("public/index.php", High),
                    ("app/Models/User.php", High),
                    ("tests/Feature/LoginTest.php", Low),
                    ("lang/de.json", Low),
                    ("lang/de/messages.php", High),
                    ("tests/fixtures/composer.lock", High),
                ],
            ),
            (
                "helm",
                &[
                    ("charts/app/Chart.yaml", High),
                    ("charts/app/values.yaml", High),
                    ("charts/app/values-prod.yaml", High),
                    ("charts/app/templates/deployment.yaml", High),
                    ("k8s/service.yaml", High),
                    ("tests/k8s/deployment.yaml", High),
                    ("charts/app/README.md", Low),
                    ("docs/ops.md", Low),
                ],
            ),
            (
                "terraform",
                &[
                    ("main.tf", High),
                    ("modules/vpc/main.tf", High),
                    ("prod.tfvars", High),
                    (".terraform.lock.hcl", High),
                    ("scripts/apply.sh", High),
                    ("modules/vpc/README.md", Low),
                ],
            ),
            (
                "docs",
                &[
                    ("mkdocs.yml", High),
                    ("website/docusaurus.config.js", High),
                    ("docs/conf.py", High),
                    ("package.json", High),
                    (".github/workflows/deploy.yml", High),
                    ("netlify.toml", High),
                    ("scripts/build.sh", High),
                    ("docs/intro.md", Low),
                    ("blog/2026-01-01-hello.md", Low),
                    ("blog/2026-01-01-hello.mdx", High),
                    ("img/logo.png", Low),
                    ("docs/netlify.toml", High),
                    ("docs/hooks.py", High),
                    ("docs/overrides/main.html", High),
                    ("docs/img/a.png", Low),
                    ("docs/vercel.json", High),
                    ("docs/package-lock.json", High),
                    ("blog/CNAME", High),
                ],
            ),
        ];
        assert_eq!(table.len(), builtin().len());
        for (key, rows) in table {
            for (path, want) in *rows {
                assert_eq!(tier_of(key, path), *want, "{key}: {path}");
            }
        }
    }

    #[test]
    fn layers_merge_strictest_first() {
        let custom = json!({"mine": {
            "description": "", "high": ["secrets/**"], "low": ["docs/**", "site/**"],
            "default": "low"
        }});
        // Only a custom preset and own lines, both low by default: low.
        let r = resolve(
            &json!({"presets": ["custom:mine"], "high": ["db/**"], "low": ["docs/**"],
                    "default": "low"}),
            &custom,
        )
        .unwrap();
        assert_eq!(r.high, ["secrets/**", "db/**"]);
        assert_eq!(r.low, ["docs/**", "site/**"]);
        assert_eq!(r.default, Tier::Low);
        // A built-in (high by default) joins: the default turns high, globs are a union.
        let r = resolve(
            &json!({"presets": ["custom:mine", "terraform"], "high": [], "low": [],
                    "default": "low"}),
            &custom,
        )
        .unwrap();
        assert_eq!(r.default, Tier::High);
        assert!(r.high.contains(&"secrets/**".to_string()));
        assert!(r.high.contains(&"**/*.tf".to_string()));
        // A high glob of one layer beats a low glob of another.
        let t = RiskTiers::new(&r.high, &r.low, r.default);
        let f = |p: &str| ChangedFile {
            path: p.into(),
            additions: 1,
            deletions: 0,
            change: "modified".into(),
            previous_path: None,
        };
        assert_eq!(classify(&t, &[f("site/x.md")], true).tier, Tier::Low);
        assert_eq!(classify(&t, &[f("docs/main.tf")], true).tier, Tier::High);
        // Own lines alone resolve to themselves.
        let own = json!({"high": ["a/**"], "low": ["b/**"], "default": "low"});
        let r = resolve(&own, &json!({})).unwrap();
        assert_eq!(
            (r.high, r.low, r.default),
            (
                vec!["a/**".to_string()],
                vec!["b/**".to_string()],
                Tier::Low
            )
        );
    }

    #[test]
    fn an_unknown_name_makes_everything_high() {
        let v = json!({"presets": ["rust", "cobol"], "high": [], "low": ["**"], "default": "low"});
        let why = resolve(&v, &json!({})).unwrap_err();
        assert!(why.contains("\"cobol\""), "{why}");
        let v = json!({"presets": ["custom:gone"], "high": [], "low": [], "default": "low"});
        assert!(resolve(&v, &json!({})).unwrap_err().contains("custom:gone"));
        // Through the settings: every path is high, and the verdict says why.
        let user = [crate::settings::StoredSetting {
            key: "delivery.auto_merge_tiers".into(),
            value: v,
            updated_at: time::OffsetDateTime::UNIX_EPOCH,
            updated_by: "human".into(),
        }];
        let t = crate::settings::Effective::resolve(&user, None).auto_merge_tiers();
        let file = ChangedFile {
            path: "docs/a.md".into(),
            additions: 1,
            deletions: 0,
            change: "modified".into(),
            previous_path: None,
        };
        let verdict = classify(&t, &[file], true);
        assert_eq!(verdict.tier, Tier::High);
        assert!(verdict.reason.unwrap().contains("custom:gone"));
    }
}
