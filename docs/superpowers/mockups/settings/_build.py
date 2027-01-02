#!/usr/bin/env python3
"""Writes the Settings mockups (docs/superpowers/specs/2027-01-02-settings-ux-brief.md).

Run from anywhere: python3 _build.py. It copies static/app.css (every 3px corner at 4px, the
approved rounded.sm) and the Manrope font into css/, then writes five screens in light and
dark and index.html. Plain HTML and CSS, no script, fake data.
"""
import shutil
from pathlib import Path

OUT = Path(__file__).resolve().parent
REPO = OUT.parents[3]
THEMES = ["light", "dark"]

LOGO = ('<svg class="logo" data-variant="reversed" viewBox="0 0 512 512" focusable="false" aria-hidden="true">'
        '<g transform="translate(64 64) scale(1.873)"><path class="logo-accent" d="M36 108 C32 80 49 55 83 40 C85 45 89 49 94 51 C73 65 63 78 59 91 C50 95 42 101 36 108 Z"/>'
        '<path class="logo-route" d="M43 180 C50 177 51 173 50 168 C68 169 75 168 80 168 C87 174 93 178 100 181 C85 187 65 191 40 185 Z"/>'
        '<path class="logo-accent" d="M161 127 C164 121 166 115 168 109 C178 120 184 130 187 140 C179 138 173 141 169 146 Z"/>'
        '<path class="logo-route" d="M119 43 C143 54 160 75 162 93 C165 119 151 143 130 161 L108 152 C130 135 141 116 141 98 C141 81 132 66 118 50 Z"/>'
        '<path class="logo-accent" d="M53 134 C57 129 63 124 70 121 C85 145 111 161 136 165 C143 166 150 166 166 165 C165 172 165 177 166 181 C136 193 107 183 85 168 C72 159 60 147 53 134 Z"/>'
        '<path class="logo-route" d="M23 145 C31 103 79 78 135 91 L133 111 C91 102 54 115 42 146 Z"/>'
        '<path class="logo-route" fill-rule="evenodd" d="M80 32 a25 25 0 1 0 50 0 a25 25 0 1 0 -50 0 M92 32 a13 13 0 1 1 26 0 a13 13 0 1 1 -26 0 Z"/>'
        '<path class="logo-route" fill-rule="evenodd" d="M4 164 a25 25 0 1 0 50 0 a25 25 0 1 0 -50 0 M16 164 a13 13 0 1 1 26 0 a13 13 0 1 1 -26 0 Z"/>'
        '<path class="logo-route" fill-rule="evenodd" d="M158 164 a25 25 0 1 0 50 0 a25 25 0 1 0 -50 0 M170 164 a13 13 0 1 1 26 0 a13 13 0 1 1 -26 0 Z"/></g></svg>')

# lucide (ISC), only beside a word.
ICONS = {
    "chevron": '<path d="m6 9 6 6 6-6"/>',
    "search": '<circle cx="11" cy="11" r="8"/><path d="m21 21-4.3-4.3"/>',
    "external": '<path d="M15 3h6v6"/><path d="M10 14 21 3"/><path d="M18 13v6a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V8a2 2 0 0 1 2-2h6"/>',
}


def icon(name):
    return (f'<svg class="icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" '
            f'stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">{ICONS[name]}</svg>')


PROJECTS = [("web-app", 1), ("platform-infra", 2), ("billing-api", 3), ("docs-site", 4), ("mobile", 5)]
LINE = dict(PROJECTS)


def pill(name):
    return f'<span class="project" data-line="{LINE[name]}"><span class="project-org">acme</span> › {name}</span>'


SECTIONS = [("Work and wake-ups", 27), ("Delivery", 22), ("Review", 12), ("Autonomy", 10), ("Interface", 5),
            ("Handoff", 5), ("Needs you", 4), ("Knowledge", 4), ("Agent context", 4), ("Done", 1)]


# Editors: no native widgets; Select, Switch and Input drawn as the React primitives.
def switch(on, label):
    return (f'<span class="s-switch" role="switch" aria-checked="{"true" if on else "false"}" tabindex="0" aria-label="{label}">'
            f'<span class="s-switch-track"></span><span class="s-switch-word">{"On" if on else "Off"}</span></span>')


def select(value, label):
    return f'<button type="button" class="s-select" aria-haspopup="listbox" aria-label="{label}">{value}{icon("chevron")}</button>'


def number(value, unit, label):
    return f'<span class="s-input-wrap"><input class="s-input" type="text" inputmode="numeric" value="{value}" aria-label="{label}"><span class="muted">{unit}</span></span>'


def src(kind, text=None):
    words = {"default": "Default", "server": "Server", "repo": "Config repo @9f3c2e1", "prepo": "Project repo @51ab0e7",
             "here": "Overridden here", "locked": "Locked by config repo @9f3c2e1", "global-only": "All projects only"}
    return f'<span class="s-source" data-source="{kind}">{text or words[kind]}</span>'


# key, label, meaning, global value (editor or text), global source, overridden-in, project view.
# Project view: (value/editor, source kind, inherited text or None)
ROWS = {
    "Review": [
        ("review.max_rounds", "Review rounds cap", "Most review rounds on one pull request before Axle stops asking.",
         lambda s: number(3, "rounds", "Review rounds cap"), "server", ["web-app"],
         (lambda s: number(4, "rounds", "Review rounds cap"), "here", "3 from Server")),
        ("review.blocking_severity", "Blocking severity", "Findings at this severity or worse must be fixed before merge.",
         lambda s: select("P2 and worse", "Blocking severity"), "repo", ["billing-api"],
         (lambda s: select("P2 and worse", "Blocking severity"), "repo", None)),
        ("review.request_as", "Post review requests as", "Who posts the review request on a pull request.",
         lambda s: select("GitHub App", "Post review requests as"), "default", [],
         (lambda s: select("GitHub App", "Post review requests as"), "default", None)),
        ("review.first_round_wait", "First round wait", "Minutes to wait for the reviewer's own first round.",
         lambda s: number(10, "min", "First round wait"), "default", ["web-app", "mobile"],
         (lambda s: number(5, "min", "First round wait"), "here", "10 min from Default")),
        ("review.local", "Review locally before pushing", "Agents review their own diff before each push.",
         lambda s: switch(True, "Review locally before pushing"), "server", [],
         (lambda s: switch(True, "Review locally before pushing"), "server", None)),
        ("review.local_rounds", "Local review rounds", "Most local review rounds before a push.",
         lambda s: number(1, "rounds", "Local review rounds"), "server", [],
         (lambda s: number(1, "rounds", "Local review rounds"), "server", None)),
        ("review.local_reviewer", "Local reviewer", "Which CLI reviews locally.",
         lambda s: select("codex", "Local reviewer"), "default", ["web-app"],
         (lambda s: select("claude", "Local reviewer"), "here", "codex from Default")),
        ("guardrails.enforce", "Enforce guardrails", "Block a push whose axl check fails, instead of warning.",
         lambda s: switch(False, "Enforce guardrails"), "locked", [],
         (lambda s: "Off", "locked", None)),
    ],
    "Delivery": [
        ("delivery.auto_merge", "Auto-merge", "Axle merges a pull request itself once every gate passes.",
         lambda s: select("Low risk only", "Auto-merge"), "server", ["platform-infra", "web-app"],
         (lambda s: select("Off", "Auto-merge"), "here", "Low risk only from Server")),
        ("delivery.auto_merge_tiers", "Auto-merge risk tiers", "Path globs that make a change high or low risk.",
         lambda s: '<span class="s-value-text">3 high globs · default low</span>', "repo", [],
         (lambda s: '<span class="s-value-text">3 high globs · default low</span>', "repo", None)),
        ("delivery.allow_ui_merge", "Merge from the UI", "Offer Merge… on the task page for a ready pull request.",
         lambda s: switch(True, "Merge from the UI"), "server", [],
         (lambda s: switch(True, "Merge from the UI"), "server", None)),
        ("delivery.auto_restack", "Auto-restack", "Restack a clean child PR after its parent moves.",
         lambda s: select("Shadow (record only)", "Auto-restack"), "default", ["web-app"],
         (lambda s: select("On", "Auto-restack"), "here", "Shadow from Default")),
    ],
    "Autonomy": [
        ("work.autonomy", "Autonomy", "Whether Axle keeps this project's agents working on their own.",
         lambda s: select("Off", "Autonomy"), "server", ["web-app", "docs-site"],
         (lambda s: select("Pick up", "Autonomy"), "here", "Off from Server")),
        ("work.autonomy_limit_percent", "Autonomy stops at", "Harness usage at which autonomy holds.",
         lambda s: number(85, "%", "Autonomy stops at"), "default", [],
         (lambda s: number(85, "%", "Autonomy stops at"), "default", None)),
    ],
    "Work and wake-ups": [
        ("work.max_parallel_builds", "Parallel builds", "Most builds one session holds at once.",
         lambda s: number(3, "builds", "Parallel builds"), "server", ["platform-infra"],
         (lambda s: number(3, "builds", "Parallel builds"), "server", None)),
        ("work.quiet_hours", "Quiet hours", "Ranges in the server's time with no wake-ups.",
         lambda s: '<span class="s-value-text">22:00–07:00 daily</span>', "server", [],
         (lambda s: '<span class="s-value-text">22:00–07:00 daily</span>', "server", None)),
        ("ui.theme", "Theme", "Light, dark, or follow the system.",
         lambda s: select("System", "Theme"), "server", [],
         (lambda s: "System", "global-only", None)),
    ],
}

SIMPLE = {"review.max_rounds", "review.request_as", "review.first_round_wait", "review.local", "review.local_rounds",
          "review.local_reviewer", "delivery.auto_merge", "delivery.allow_ui_merge", "delivery.auto_restack",
          "work.max_parallel_builds", "ui.theme", "review.blocking_severity"}


def row(r, scope, pending=False, highlight=False):
    key, label, meaning, gval, gsrc, over, pview = r
    if scope == "global":
        value, skind, inherited = gval(scope), gsrc, None
    else:
        value, skind, inherited = pview[0](scope), pview[1], pview[2]
    locked = skind == "locked"
    global_only = skind == "global-only"
    source = src(skind)
    if scope == "global" and over:
        more = f' +{len(over) - 1}' if len(over) > 1 else ''
        source += f'<a class="s-over-in" href="#">Overridden in {over[0]}{more}</a>'
    if inherited:
        source += f'<span class="s-inherits">inherits {inherited}</span>'
    if pending:
        source += '<span class="chip" data-chip="plan">Waiting for you</span>'
    if locked:
        action = '<span class="muted s-act-note">Change it in axle.toml</span>'
    elif global_only:
        action = '<a class="s-act-note" href="#">Edit in All projects</a>'
    elif pending:
        action = '<button type="button" class="p-primary-btn s-small">Review change…</button>'
    else:
        reset = '<button type="button" class="link s-reset">Reset</button>' if skind == "here" else ""
        action = f'{reset}<button type="button" class="secondary s-small">Edit…</button>'
    cls = " is-here" if skind == "here" else ""
    cls += " is-pending" if pending else ""
    cls += " is-changed" if highlight else ""
    pend = ('<p class="s-pending-line"><strong>Config repo @c41d7a0</strong> changes this from <code>P2 and worse</code> to '
            '<code>P1 and worse</code>. The value in force stays until you decide.</p>') if pending else ""
    return f'''<li class="s-row{cls}" id="setting-{key}">
  <div class="s-name"><span class="s-label">{label}</span> <code class="s-key">{key}</code><p class="s-meaning">{meaning}</p>{pend}</div>
  <div class="s-value">{value}</div>
  <div class="s-src">{source}</div>
  <div class="s-act">{action}</div>
</li>'''


def topbar():
    tabs = "".join(f'<a href="#">{t}</a>' for t in ["Home", "Needs you", "Board", "Backlog", "Activity"])
    return f'''<header class="topbar">
  <a class="brand" href="#">{LOGO}axle</a>
  <nav class="tabs" aria-label="Sections">{tabs}<details class="more"><summary data-current>More: Settings{icon("chevron")}</summary></details></nav>
  <a class="palette-open" href="#">{icon("search")}Search or jump <kbd>Ctrl K</kbd></a>
  <div class="pulse"><span class="pulse-item"><span class="aspect" data-aspect="live" aria-hidden="true"></span><span class="num">5</span> live</span>
  <a class="pulse-item is-alert" href="#"><span class="aspect" data-aspect="plan-submitted" aria-hidden="true"></span><span class="num">3</span> need you</a></div>
</header>'''


def head(scope, pending=False, overridden=6):
    if scope == "global":
        picker = "All projects (global)"
        actions = ('<button type="button" class="p-primary-btn">Review changes (1)…</button>' if pending else "") + \
            '<a class="button-like secondary" href="overrides-light.html">Overrides across projects</a>'
        more = ["Config repo…", "Agent profiles…", "Export as axle.toml…"]
        filt = ""
        line = "Values here apply to every project unless a project overrides them. 94 settings in 10 sections."
    else:
        picker = f'{pill("web-app")}'
        actions = '<a class="button-like secondary" href="overrides-light.html">Overrides across projects</a>'
        more = ["Project page…", "Show this project's repo file…"]
        filt = (f'<nav class="segmented s-filter" aria-label="Which settings"><a href="#">All 79</a>'
                f'<a href="#" aria-current="true">Only overridden ({overridden})</a></nav>')
        line = f"web-app overrides {overridden} of the 79 settings a project can change; the rest it inherits. 15 settings apply to all projects only."
    more_html = "".join(f'<button type="button" role="menuitem">{m}</button>' for m in more)
    danger = '<hr><button type="button" role="menuitem" class="p-danger-item">Reset all 6 overrides…</button>' if scope != "global" else ""
    return f'''<header class="s-head">
  <div class="s-head-top">
    <h1 class="page-title">Settings</h1>
    <div class="s-scope"><span class="s-scope-label" id="scope-label">Scope</span>
      <button type="button" class="s-picker" aria-labelledby="scope-label" aria-haspopup="listbox">{picker}{icon("chevron")}</button></div>
    <div class="p-page-actions">{actions}
      <details class="p-menu"><summary class="button-like">More actions{icon("chevron")}</summary><div class="p-menu-list" role="menu">{more_html}{danger}</div></details>
    </div>
  </div>
  <div class="s-head-bar">
    <label class="s-search">{icon("search")}<span class="visually-hidden">Search settings</span><input type="search" placeholder="Search 94 settings by name, key or meaning"></label>
    {filt}
    <p class="muted s-scope-line">{line}</p>
  </div>
</header>'''


def nav(scope, current="Review"):
    items = "".join(f'<li><a href="#"{" aria-current=\"true\"" if n == current else ""}>{n} <span class="s-count">{c}</span></a></li>' for n, c in SECTIONS)
    proj = ""
    if scope != "global":
        proj = '''<p class="s-nav-group">This project</p><ul>
<li><a href="#">Standing jobs <span class="s-count">2</span></a></li><li><a href="#">Task sources <span class="s-count">1</span></a></li>
<li><a href="#">Signal hook</a></li><li><a href="#">Agent instructions</a></li></ul>'''
    return f'<nav class="s-nav" aria-label="Setting sections"><p class="s-nav-group">Sections</p><ul>{items}</ul>{proj}</nav>'


def sections(scope, only_here=False, pending=False, highlight=None):
    out = []
    for name in ["Review", "Delivery", "Autonomy", "Work and wake-ups"]:
        rows = ROWS[name]
        if only_here:
            rows = [r for r in rows if r[6][1] == "here"]
            if not rows:
                continue
        total = dict(SECTIONS)[name]
        shown = "".join(row(r, scope, pending=(pending and r[0] == "review.blocking_severity"),
                            highlight=(highlight == r[0])) for r in rows)
        rest = "" if only_here else f'<li class="s-more"><a href="#">Show the other {total - len(rows)} in {name}</a></li>'
        out.append(f'''<section class="s-section" aria-labelledby="sec-{name}">
  <h2 class="s-section-head" id="sec-{name}">{name} <span class="s-count">{len(rows) if only_here else total}</span></h2>
  <ul class="s-rows">{shown}{rest}</ul>
</section>''')
    return "".join(out)


def page(scope, body_extra="", only_here=False, pending=False, highlight=None, toast=""):
    return f'''{head(scope, pending=pending)}
<div class="s-layout">{nav(scope)}<div class="s-main">{sections(scope, only_here, pending, highlight)}</div></div>{toast}{body_extra}'''


def overrides():
    keys = [
        ("review.max_rounds", "Review rounds cap", "3", {"web-app": "4"}),
        ("review.first_round_wait", "First round wait", "10 min", {"web-app": "5 min", "mobile": "20 min"}),
        ("review.local_reviewer", "Local reviewer", "codex", {"web-app": "claude"}),
        ("review.blocking_severity", "Blocking severity", "P2 and worse", {"billing-api": "P1 and worse · repo file"}),
        ("delivery.auto_merge", "Auto-merge", "Low risk only", {"web-app": "Off", "platform-infra": "Off"}),
        ("delivery.auto_restack", "Auto-restack", "Shadow", {"web-app": "On"}),
        ("work.max_parallel_builds", "Parallel builds", "3", {"platform-infra": "1"}),
        ("work.autonomy", "Autonomy", "Off", {"web-app": "Pick up", "docs-site": "Resume"}),
        ("handoff.context_percent", "Hand off at", "70%", {"mobile": "60%"}),
    ]
    names = [p for p, _ in PROJECTS]
    counts = {n: sum(1 for k in keys if n in k[3]) for n in names}
    th = "".join(f'<th scope="col">{pill(n)}<span class="s-col-count">{counts[n]} overrides</span></th>' for n in names)
    body = ""
    for key, label, server, over in keys:
        cells = ""
        for n in names:
            if n in over:
                cells += f'<td class="is-set"><span class="s-cell-val">{over[n]}</span><button type="button" class="link s-reset">Reset</button></td>'
            else:
                cells += '<td class="is-inherit">inherits</td>'
        body += (f'<tr><th scope="row"><span class="s-label">{label}</span> <code class="s-key">{key}</code></th>'
                 f'<td class="s-server">{server}</td>{cells}<td><button type="button" class="link">Reset everywhere…</button></td></tr>')
    foot = "".join(f'<td><button type="button" class="link">Reset all {counts[n]}…</button></td>' if counts[n] else '<td class="muted">none</td>' for n in names)
    return f'''<header class="s-head"><div class="s-head-top"><h1 class="page-title">Overrides across projects</h1>
<div class="p-page-actions"><a class="button-like secondary" href="global-light.html">Back to Settings</a></div></div>
<div class="s-head-bar"><p class="muted s-scope-line">9 settings are overridden in at least one project, 13 overrides in all. A cell that says "inherits" takes the Server value (or the config repo's, where it sets one).</p></div></header>
<div class="s-table-wrap"><table class="s-matrix"><caption class="visually-hidden">Settings overridden per project</caption>
<thead><tr><th scope="col">Setting</th><th scope="col">Server value</th>{th}<th scope="col"><span class="visually-hidden">Actions</span></th></tr></thead>
<tbody>{body}</tbody><tfoot><tr><th scope="row">Per project</th><td></td>{foot}<td></td></tr></tfoot></table></div>'''


def edit_modal():
    opts = [("P0 only", False), ("P1 and worse", True), ("P2 and worse", False), ("P3 and worse", False)]
    listbox = "".join(f'<li role="option" aria-selected="{"true" if sel else "false"}">{"<span class=\"s-check\">selected</span>" if sel else ""}{o}</li>' for o, sel in opts)
    return f'''<div class="p-scrim"><div class="p-dialog s-dialog" role="dialog" aria-modal="true" aria-labelledby="dlg-t">
<h2 class="dialog-title" id="dlg-t">Change blocking severity</h2>
<p class="muted">Review findings at this severity or worse must be fixed before merge. Now <strong>P2 and worse</strong>, from the config repo @9f3c2e1.</p>
<fieldset class="p-field p-inline"><legend>Applies to</legend>
  <label><input type="radio" name="sc" checked> All projects (Server)</label>
  <label><input type="radio" name="sc"> Only web-app</label></fieldset>
<div class="s-form-row"><span class="s-form-label" id="v-l">New value</span>
  <div class="s-select-open"><button type="button" class="s-select" aria-labelledby="v-l" aria-expanded="true">P1 and worse{icon("chevron")}</button>
  <ul class="s-listbox" role="listbox">{listbox}</ul></div></div>
<div class="s-preview" role="status"><p class="s-preview-head">What changes</p>
<p>P2 findings stop blocking merges; only P0 and P1 findings block. A Server value sits above the config repo's P2, so it wins for every project that inherits.</p>
<ul><li><strong>Applies to 4 projects</strong> that inherit: {pill("web-app")} {pill("platform-infra")} {pill("docs-site")} {pill("mobile")}</li>
<li><strong>Not to 1:</strong> {pill("billing-api")} sets it in its repo file (P1 and worse), which sits above Server.</li></ul></div>
<div class="p-dialog-actions"><button type="button" class="secondary">Close</button><button type="button" class="p-primary-btn">Save change</button></div>
</div></div>'''


def pending_modal():
    return f'''<div class="p-scrim"><div class="p-dialog s-dialog" role="dialog" aria-modal="true" aria-labelledby="dlg-p">
<h2 class="dialog-title" id="dlg-p">Review config change</h2>
<p class="muted">1 change waiting for you. A gated setting changed in a config file; the value in force stays until you decide.</p>
<table class="p-checks"><thead><tr><th>Setting</th><th>In force</th><th>File wants</th><th>From</th></tr></thead>
<tbody><tr><td><span class="s-label">Blocking severity</span> <code class="s-key">review.blocking_severity</code></td><td>P2 and worse</td><td><strong>P1 and worse</strong></td>
<td>Config repo <a href="#">@c41d7a0{icon("external")}</a> · merged 2h ago</td></tr></tbody></table>
<div class="s-preview"><p class="s-preview-head">If you approve</p>
<ul><li>Applies to 4 projects that inherit it: {pill("web-app")} {pill("platform-infra")} {pill("docs-site")} {pill("mobile")}</li>
<li>{pill("billing-api")} keeps its repo file's value (P1 and worse).</li></ul>
<p class="muted">Reject keeps P2; the same file will not ask again, a newer commit that still differs will.</p></div>
<div class="p-dialog-actions"><button type="button" class="secondary">Close</button><button type="button" class="secondary">Reject change</button><button type="button" class="p-primary-btn">Approve change</button></div>
</div></div>'''


TOAST = ('<div class="s-toast" role="status"><span>Saved: <strong>Review rounds cap</strong> is 4 for web-app (was 3, inherited).</span>'
         '<button type="button" class="secondary s-small">Undo</button></div>')

SCREENS = [
    ("global", "a. Settings, all projects (global)", lambda: page("global")),
    ("project", "b. Settings, one project (web-app), only overridden, after a save", lambda: page("project", only_here=True, highlight="review.max_rounds", toast=TOAST)),
    ("overrides", "c. Overrides across projects", overrides),
    ("edit", "d. Edit modal: Change blocking severity", lambda: page("global", body_extra=edit_modal())),
    ("pending-row", "e1. A config change waiting for you (the row)", lambda: page("global", pending=True)),
    ("pending", "e2. A config change waiting for you (the Review config change modal)", lambda: page("global", pending=True, body_extra=pending_modal())),
]


def frame(key, title, render, theme):
    other = "dark" if theme == "light" else "light"
    body = render().replace("-light.html", f"-{theme}.html")
    return f'''<!doctype html>
<html lang="en" data-theme="{theme}">
<head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1">
<title>{title} · {theme}</title>
<link rel="stylesheet" href="css/app-4px.css">
<link rel="stylesheet" href="css/settings.css">
</head>
<body>
<div class="p-mock-bar"><strong>Settings mockup</strong> · {title} · {theme} · fake data · <a href="index.html">all screens</a> · <a href="{key}-{other}.html">switch to {other}</a></div>
{topbar()}
<main class="page">
{body}
</main>
</body></html>
'''


def index():
    rows = "".join(f'<tr><th scope="row">{title}</th>' + "".join(f'<td><a href="{k}-{t}.html">{t}</a></td>' for t in THEMES) + "</tr>"
                   for k, title, _ in SCREENS)
    return f'''<!doctype html>
<html lang="en"><head><meta charset="utf-8"><title>Axle Settings mockups</title>
<link rel="stylesheet" href="css/index.css"></head>
<body>
<h1>Axle Settings overhaul: mockups</h1>
<p>For <code>docs/superpowers/specs/2027-01-02-settings-ux-brief.md</code> (task axl-565aa983). Approved identity (PR #960): static/app.css with 4px controls, the overlay elevation on modals and menus, icons beside words, and The State-Driven Actions Rule. Plain HTML and CSS, no script, fake data.</p>
<table><thead><tr><th>Screen</th><th colspan="2">Theme</th></tr></thead><tbody>{rows}</tbody></table>
<h2>The model drawn</h2>
<ul>
<li><strong>Scope</strong> is picked on the page: All projects (global) or one project, through the ProjectPicker. The top bar no longer decides what you edit.</li>
<li><strong>Every row</strong> shows its name and key, a one-line meaning, the effective value, and its source in words: Default, Server, Config repo @commit, Project repo @commit, Overridden here (with what it inherits otherwise), Overridden in &lt;project&gt;, Locked by config repo, or All projects only.</li>
<li><strong>Simple keys edit inline</strong> (Switch, Select, Input) and save with an Undo toast, as today. <strong>Edit…</strong> opens the modal with the scope and a preview of who inherits the change; complex values (lists, tiers, schedules) edit only there.</li>
<li><strong>Project scope</strong> filters to Only overridden (N), shows the inherited value beside each override, and has Reset all overrides… under More actions. Its section nav gathers the project's other customizations (standing jobs, task sources, signal hook, instructions).</li>
<li><strong>Overrides across projects</strong> is one table of keys by projects, with resets per cell, per project and per key.</li>
<li><strong>Waiting changes</strong> from config files mark their row and put Review changes (N)… first in the head card.</li>
</ul>
</body></html>
'''


def main():
    css = OUT / "css"
    (css / "fonts").mkdir(parents=True, exist_ok=True)
    app = (REPO / "static" / "app.css").read_text()
    (css / "app-4px.css").write_text(app.replace("border-radius: 3px", "border-radius: 4px"))
    for f in ("manrope-latin.woff2", "OFL.txt"):
        shutil.copyfile(REPO / "static" / "fonts" / f, css / "fonts" / f)
    for key, title, render in SCREENS:
        for t in THEMES:
            (OUT / f"{key}-{t}.html").write_text(frame(key, title, render, t))
    (OUT / "index.html").write_text(index())


if __name__ == "__main__":
    main()
