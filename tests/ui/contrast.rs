//! The palette's contrast (DESIGN.md Colors): the colour tokens of `static/app.css` in the
//! light theme, the system dark theme and the owner's dark theme meet WCAG AA, the two dark
//! blocks agree, and Signal Orange stays in the logo and the active tab (The Orange Is Brand
//! Rule).

use std::collections::BTreeMap;

const CSS: &str = include_str!("../../static/app.css");

/// The `--name: value` declarations of the block that starts with `head`.
fn block(head: &str) -> BTreeMap<String, String> {
    let start = CSS
        .find(head)
        .unwrap_or_else(|| panic!("no `{head}` block in app.css"))
        + head.len();
    let body = &CSS[start..];
    let body = &body[..body.find('}').unwrap()];
    body.split(';')
        .filter_map(|decl| {
            let decl = decl.trim();
            // Skip a leading comment.
            let decl = decl.rsplit_once("*/").map_or(decl, |(_, d)| d).trim();
            let (name, value) = decl.strip_prefix("--")?.split_once(':')?;
            Some((name.trim().to_string(), value.trim().to_lowercase()))
        })
        .collect()
}

fn light() -> BTreeMap<String, String> {
    block(":root {")
}

fn system_dark() -> BTreeMap<String, String> {
    block(":root:not([data-theme=\"light\"]) {")
}

fn owner_dark() -> BTreeMap<String, String> {
    block(":root[data-theme=\"dark\"] {")
}

/// The three themes by name.
pub(super) fn themes() -> [(&'static str, BTreeMap<String, String>); 3] {
    [
        ("light", light()),
        ("system dark", system_dark()),
        ("data-theme dark", owner_dark()),
    ]
}

fn rgb(hex: &str) -> [f64; 3] {
    let hex = hex.strip_prefix('#').unwrap_or_else(|| panic!("{hex}"));
    assert_eq!(hex.len(), 6, "{hex}: expected #rrggbb");
    std::array::from_fn(|i| {
        f64::from(u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap()) / 255.0
    })
}

/// The CIE76 colour difference (deltaE*ab) between two `#rrggbb` colours: their
/// distance in CIE L*a*b* under D65.
pub(super) fn delta_e(a: &str, b: &str) -> f64 {
    let lab = |hex: &str| {
        let [r, g, b] = rgb(hex).map(|v| {
            if v <= 0.04045 {
                v / 12.92
            } else {
                ((v + 0.055) / 1.055).powf(2.4)
            }
        });
        let x = (0.4124 * r + 0.3576 * g + 0.1805 * b) / 0.95047;
        let y = 0.2126 * r + 0.7152 * g + 0.0722 * b;
        let z = (0.0193 * r + 0.1192 * g + 0.9505 * b) / 1.08883;
        let f = |t: f64| {
            if t > 216.0 / 24389.0 {
                t.cbrt()
            } else {
                (24389.0 / 27.0 * t + 16.0) / 116.0
            }
        };
        let (fx, fy, fz) = (f(x), f(y), f(z));
        [116.0 * fy - 16.0, 500.0 * (fx - fy), 200.0 * (fy - fz)]
    };
    let (p, q) = (lab(a), lab(b));
    p.iter()
        .zip(q)
        .map(|(m, n)| (m - n).powi(2))
        .sum::<f64>()
        .sqrt()
}

/// WCAG 2 relative luminance.
fn luminance(hex: &str) -> f64 {
    let [r, g, b] = rgb(hex).map(|v| {
        if v <= 0.03928 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    });
    0.2126 * r + 0.7152 * g + 0.0722 * b
}

fn ratio(a: &str, b: &str) -> f64 {
    let (x, y) = (luminance(a), luminance(b));
    (x.max(y) + 0.05) / (x.min(y) + 0.05)
}

pub(super) fn token<'a>(theme: &'a BTreeMap<String, String>, name: &str, which: &str) -> &'a str {
    theme
        .get(name)
        .unwrap_or_else(|| panic!("{which}: no --{name}"))
}

fn assert_pairs(fgs: &[&str], bgs: &[&str], min: f64) {
    for (which, theme) in themes() {
        for fg in fgs {
            for bg in bgs {
                let r = ratio(token(&theme, fg, which), token(&theme, bg, which));
                assert!(
                    r >= min,
                    "{which}: --{fg} on --{bg} is {r:.2}:1, needs {min}:1"
                );
            }
        }
    }
}

#[test]
fn delta_e_is_cie76() {
    assert_eq!(delta_e("#ffffff", "#ffffff"), 0.0);
    // White to black is L* 100 to 0.
    assert!((delta_e("#ffffff", "#000000") - 100.0).abs() < 0.01);
}

#[test]
fn the_rgb_parser_and_ratio_match_wcag() {
    assert!((ratio("#000000", "#ffffff") - 21.0).abs() < 1e-9);
    assert!((ratio("#777777", "#ffffff") - 4.48).abs() < 0.01);
    assert_eq!(ratio("#10243b", "#10243b"), 1.0);
}

#[test]
fn text_meets_aa_on_every_ground() {
    // Body text, meta text, links and the text-safe signal twins: 4.5:1 on the ground, the
    // card and the band, and on the field and hover surfaces.
    assert_pairs(
        &[
            "text",
            "muted",
            "accent",
            "brand-accent-text",
            "ok",
            "warn",
            "danger",
        ],
        &["bg", "card", "band", "surface", "surface-2"],
        4.5,
    );
    // The top bar's own text.
    assert_pairs(&["bar-text", "bar-muted"], &["bar", "bar-field"], 4.5);
}

#[test]
fn ui_parts_meet_three_to_one() {
    // Control borders and the focus ring (WCAG 1.4.11).
    assert_pairs(&["rule-strong"], &["card", "surface"], 3.0);
    assert_pairs(&["focus"], &["bg", "card", "band"], 3.0);
    // The active tab's orange underline on the navy top bar.
    assert_pairs(&["brand-orange"], &["bar"], 3.0);
}

#[test]
fn the_focus_ring_is_blue_not_orange() {
    // Signal Orange fails 3:1 on the light ground, so focus keeps its own blue.
    for (which, theme) in themes() {
        let focus = token(&theme, "focus", which);
        let orange = token(&theme, "brand-orange", which);
        assert_ne!(focus, orange, "{which}");
        let [r, _, b] = rgb(focus);
        assert!(b > r, "{which}: --focus {focus} is not blue");
    }
    let light = light();
    assert!(
        ratio(
            token(&light, "brand-orange", "light"),
            token(&light, "bg", "light")
        ) < 3.0
    );
}

#[test]
fn links_use_the_accent_text_twin() {
    for (which, theme) in themes() {
        assert_eq!(
            token(&theme, "accent", which),
            token(&theme, "brand-accent-text", which),
            "{which}"
        );
    }
}

#[test]
fn the_two_dark_blocks_agree() {
    // `prefers-color-scheme: dark` and `data-theme="dark"` carry the same tokens.
    let system = system_dark();
    let owner = owner_dark();
    assert!(system.len() > 30, "{system:?}");
    assert_eq!(system, owner);
    // And every colour role exists in both themes.
    let light: Vec<_> = light()
        .into_iter()
        .filter(|(_, v)| v.starts_with('#'))
        .map(|(k, _)| k)
        .collect();
    let dark: Vec<_> = system.into_keys().collect();
    assert_eq!(light, dark);
}

#[test]
fn signal_orange_is_the_logo_and_the_active_tab_only() {
    // The Orange Is Brand Rule: orange never reports state.
    let uses: Vec<&str> = CSS
        .lines()
        .filter(|l| l.contains("var(--brand-orange)"))
        .map(str::trim)
        .collect();
    assert_eq!(uses.len(), 3, "{uses:#?}");
    for line in uses {
        assert!(
            line.starts_with(".logo-accent")
                || line.starts_with(".tabs a[aria-current=\"page\"]")
                || line.starts_with(".tabs .more > summary[data-current]"),
            "orange outside the logo and the active tab: {line}"
        );
    }
}

#[test]
fn manrope_is_for_headings_only() {
    assert!(CSS.contains("font-family: \"Manrope\";"));
    assert!(CSS.contains("font-display: swap;"));
    assert!(CSS.contains("url(\"fonts/manrope-latin.woff2\") format(\"woff2\")"));
    // Body and mono stay on the system stacks.
    let light = light();
    assert!(!light["font"].contains("manrope"));
    assert!(!light["mono"].contains("manrope"));
    let uses: Vec<&str> = CSS
        .lines()
        .filter(|l| l.contains("var(--font-display)"))
        .collect();
    assert_eq!(uses.len(), 1, "{uses:#?}");
    assert!(!uses[0].contains("body"), "{}", uses[0]);
}

/// static/charts.js draws in the theme's ink tokens, so each is set in every theme.
#[test]
fn chart_tokens_are_set_in_every_theme() {
    let js = include_str!("../../static/charts.js");
    for token in ["--text", "--muted", "--rule"] {
        assert!(js.contains(&format!("token(\"{token}\")")), "{token}");
        for (name, theme) in themes() {
            assert!(theme.contains_key(&token[2..]), "{name}: {token}");
        }
    }
}

/// The chart series palette (DESIGN.md, The Series Keep Their Words Rule): every series
/// colour is a graphical object at 3:1 on the card and the ground in every theme, and none
/// is a project line colour (The Line Is Identity Rule).
#[test]
fn chart_series_meet_three_to_one_and_are_not_lines() {
    let series = [
        "chart-1",
        "chart-2",
        "chart-3",
        "chart-4",
        "chart-5",
        "chart-6",
        "sig-red",
        "sig-green",
        "muted",
        "text",
    ];
    assert_pairs(&series, &["card", "bg"], 3.0);
    for (which, theme) in themes() {
        let lines: Vec<&str> = (0..=6)
            .map(|n| token(&theme, &format!("line-{n}"), which))
            .collect();
        for n in 1..=6 {
            let c = token(&theme, &format!("chart-{n}"), which);
            assert!(
                !lines.contains(&c),
                "{which}: --chart-{n} {c} is a line colour"
            );
        }
    }
    let js = include_str!("../../static/charts.js");
    assert!(
        js.contains("token(`--${c"),
        "charts.js reads the series tokens"
    );
}
