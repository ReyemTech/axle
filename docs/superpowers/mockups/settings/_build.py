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


TAXONOMY = [
    ("Workspace", [("Interface", 6), ("Needs you", 4), ("Knowledge search", 4)]),
    ("Intake and planning", [("New work", 4), ("Task sources", 1), ("Standing jobs and schedules", 2), ("Plans", 5)]),
    ("Agents", [("Capacity and limits", 5), ("Autonomy and wake-ups", 6), ("Stalls and hand-overs", 5),
                ("Sessions and handoff", 6), ("Agent context", 4)]),
    ("Fleet", [("Placement", 4), ("Runs and retention", 5)]),
    ("Review", [("Review rounds", 7), ("Quality gates", 7)]),
    ("Delivery", [("Pull requests and stacks", 4), ("Merging", 6), ("Merge safety", 5), ("Engine and GitHub", 4),
                  ("Release and deploy", 5)]),
]
GROUP_OF = {s: g for g, secs in TAXONOMY for s, _ in secs}


# Editors: no native widgets; Select, Switch and Input drawn as the React primitives.
def switch(on, label):
    return (f'<span class="s-switch" role="switch" aria-checked="{"true" if on else "false"}" tabindex="0" aria-label="{label}">'
            f'<span class="s-switch-track"></span><span class="s-switch-word">{"On" if on else "Off"}</span></span>')


def select(value, label):
    return f'<button type="button" class="s-select" aria-haspopup="listbox" aria-label="{label}">{value}{icon("chevron")}</button>'


def number(value, unit, label):
    return f'<span class="s-input-wrap"><input class="s-input" type="text" inputmode="numeric" value="{value}" aria-label="{label}"><span class="muted">{unit}</span></span>'


def text(value):
    return f'<span class="s-value-text">{value}</span>'


WORDS = {"default": "Default", "all": "All projects", "repo": "Config repo @9f3c2e1", "prepo": "Project repo @51ab0e7",
         "here": "Overridden here", "locked": "Locked by config repo @9f3c2e1", "global-only": "All projects only",
         "set-here": "Set here"}


def src(kind):
    return f'<span class="s-source" data-source="{kind}">{WORDS[kind]}</span>'


def R(key, label, meaning, value, source, over=(), here=None, complex_=False):
    """One setting row's data. `here`: (value, inherits-words) when web-app overrides it."""
    return dict(key=key, label=label, meaning=meaning, value=value, source=source, over=list(over), here=here,
                complex=complex_)


# The All projects page shows the Review group in full (14 keys).
REVIEW = {
    "Review rounds": [
        R("review.source", "Review source", "Where a pull request's review may come from.", select("GitHub", "Review source"), "default"),
        R("review.reviewer_login", "Reviewer account", "The GitHub account whose review counts as a round.",
          text("chatgpt-codex-connector[bot]"), "all", complex_=True),
        R("review.request_message", "Review request message", "The comment Axle posts to ask for a review round.",
          text("<code>@codex review</code>"), "all", complex_=True),
        R("review.request_as", "Post review requests as", "Who posts the review request.", select("GitHub App", "Post review requests as"), "default"),
        R("review.reply_as", "Post review replies as", "Who replies to review threads.", select("Agent", "Post review replies as"), "default"),
        R("review.first_round_wait", "First round wait", "Minutes to wait for the reviewer's own first round.",
          number(10, "min", "First round wait"), "default", ["web-app", "mobile"], here=(number(5, "min", "First round wait"), "10 min from Default")),
        R("review.max_rounds", "Review rounds cap", "Most review rounds on one pull request.",
          number(3, "rounds", "Review rounds cap"), "all", ["web-app"], here=(number(4, "rounds", "Review rounds cap"), "3 from All projects")),
    ],
    "Quality gates": [
        R("review.blocking_severity", "Blocking severity", "Findings at this severity or worse must be fixed before merge.",
          select("P2 and worse", "Blocking severity"), "repo", ["billing-api"]),
        R("review.local", "Review locally before pushing", "Agents review their own diff before each push.", switch(True, "Review locally before pushing"), "all"),
        R("review.local_rounds", "Local review rounds", "Most local review rounds before a push.", number(1, "rounds", "Local review rounds"), "all"),
        R("review.local_reviewer", "Local reviewer", "Who reviews locally.", select("auto", "Local reviewer"), "default", ["web-app"],
          here=(select("claude", "Local reviewer"), "auto from Default")),
        R("guardrails.enforce", "When axl check is missing", "What task_complete does without a passing axl check.", text("Warn"), "locked"),
        R("delivery.pr_checklist", "PR verification checklist", "Keep a checklist of the gates in each linked PR's body.", switch(True, "PR verification checklist"), "default"),
        R("delivery.pr_checklist_items", "PR checklist extra items", "Your own items after Axle's.", text("2 items"), "all", complex_=True),
    ],
}

# web-app's overrides, by group and section (the Only overridden view).
WEB_OVERRIDES = [
    ("Review", "Review rounds", [REVIEW["Review rounds"][5], REVIEW["Review rounds"][6]]),
    ("Review", "Quality gates", [REVIEW["Quality gates"][3]]),
    ("Agents", "Autonomy and wake-ups", [
        R("work.autonomy", "Autonomy", "Whether Axle keeps this project's agents working on their own.", select("Off", "Autonomy"), "all",
          here=(select("Pick up", "Autonomy"), "Off from All projects"))]),
    ("Delivery", "Pull requests and stacks", [
        R("delivery.auto_restack", "Restack stacked PRs automatically", "Rebase child PRs when their parent is force-pushed.",
          select("Shadow", "Restack"), "default", here=(select("On", "Restack"), "Shadow from Default"))]),
    ("Delivery", "Release and deploy", [
        R("delivery.tag_pattern", "Tag prefix", "Only tags and releases matching this glob count.", text("<code>v*</code>"), "all",
          here=(text("<code>web-v*</code>"), "v* from All projects"), complex_=True)]),
    ("Delivery", "Merging", [
        R("delivery.auto_merge", "Auto-merge", "Axle merges a pull request itself once every gate passes.",
          select("Low risk only", "Auto-merge"), "all", here=(select("Off", "Auto-merge"), "Low risk only from All projects"))]),
]

# web-app's Intake and planning group, with the editors moved in from the Project page.
INTAKE = [
    ("New work", [
        R("work.auto_start_peer_requests", "Auto-start peer requests", "Other agents' work requests start without your approval.",
          switch(False, "Auto-start peer requests"), "all"),
        R("work.wake_on_new_task", "Wake agents for new tasks", "A new open task wakes the agents that may claim it.",
          switch(True, "Wake agents for new tasks"), "default"),
        R("tasks.duplicate_min_score", "Duplicate warning bar", "Score at which creating a task warns of a duplicate.",
          number("0.5", "", "Duplicate warning bar"), "default"),
        R("work.task_nesting_limit", "Agent task nesting limit", "How deep agents may nest child tasks.",
          number(4, "levels", "Agent task nesting limit"), "default"),
    ]),
    ("Task sources", [
        R("source:issues", "GitHub Issues: label <code>axle</code>", "Imports open issues of acme/web-app that carry the label.",
          switch(True, "GitHub Issues source enabled"), "set-here", complex_=True),
        R("delivery.triage_unlinked_prs", "Triage unlinked PRs", "Open a task for each open PR no task holds.",
          switch(True, "Triage unlinked PRs"), "prepo"),
    ]),
    ("Standing jobs and schedules", [
        R("job:triage", "Job: Issue triage", "Pinned to web-app/studio-mac/claude · from GitHub Issues · weekly Mon 09:00.",
          switch(True, "Issue triage job enabled"), "set-here", complex_=True),
        R("job:deps", "Job: Dependency updates", "Pinned to any agent · schedule monthly 1 06:00.",
          switch(False, "Dependency updates job enabled"), "set-here", complex_=True),
        R("work.schedules", "Recurring tasks", "Tasks this project creates on a schedule.", text("2 schedules"), "here", complex_=True,
          here=(text("2 schedules"), "no schedules from Default")),
        R("work.triggers", "Event triggers", "Rules that turn an event into a plan-first task; uses the signal webhook.",
          text("1 trigger: deploy failed"), "prepo", complex_=True),
    ]),
    ("Plans", [
        R("work.require_plan_default", "Plan first by default", "Tasks agents create need a plan you approve.",
          switch(True, "Plan first by default"), "all"),
        R("work.planning_model", "Planning model", "The model a plan is written on, per harness.", text("claude: opus · codex: best"), "all", complex_=True),
        R("work.plan_auto_approve", "Automatic plan approval", "Approve small eligible plans at once or after a veto window.",
          select("After 30 min veto", "Automatic plan approval"), "repo"),
        R("work.plan_low", "Low-risk plan paths", "Extra globs counted as low risk for plan approval.", text("3 globs"), "default", complex_=True),
        R("work.max_parallel_plans", "Parallel plans", "Most plans one session drafts at once.", number(2, "plans", "Parallel plans"), "default"),
    ]),
]

def release_rows(scope):
    rows = [
        R("delivery.stages", "Stages after a PR", "What a task with a PR moves through before it is done.",
          text("Merged → Released → Deployed"), "all", ["docs-site"], complex_=True),
        R("delivery.release_source", "Release source", "What moves a merged task to Released. Auto: GitHub releases for github.com projects, generic otherwise.",
          select("Auto: GitHub releases", "Release source"), "default", ["platform-infra"]),
        R("delivery.tag_pattern", "Tag prefix", "Only tags and releases matching this glob count.",
          text("<code>v*</code>"), "all", ["web-app"],
          here=(text("<code>web-v*</code>"), "v* from All projects"), complex_=True),
        R("delivery.deploy_source", "Deploy source", "What moves a released task to Deployed. Auto: GitHub deployments for github.com projects, generic otherwise.",
          select("Auto: GitHub deployments", "Deploy source"), "default"),
        R("delivery.required_environment", "Required environment", "The deploy environment that counts as deployed.",
          text("<code>production</code>"), "default", complex_=True),
    ]
    if scope == "project":
        rows.append(R("hook:signals", "Signal webhook", "Signing secret for axl report and work.triggers events; set 3 days ago.",
                      text("fingerprint <code>a41f…9c</code>"), "set-here", complex_=True))
    return rows


RECORD_ACTIONS = {"hook:signals": "Rotate secret…", "source:issues": "Edit source…", "job:triage": "Edit job…", "job:deps": "Edit job…"}


def row(r, scope, pending=False, highlight=False):
    if scope == "project" and r["here"]:
        value, skind, inherited = r["here"][0], "here", r["here"][1]
    else:
        value, skind, inherited = r["value"], r["source"], None
    if skind == "here" and r["here"] and scope == "project":
        inherited = r["here"][1]
    source = src(skind)
    if scope == "global" and r["over"]:
        more = f' +{len(r["over"]) - 1}' if len(r["over"]) > 1 else ''
        source += f'<a class="s-over-in" href="#">Overridden in {r["over"][0]}{more}</a>'
    if inherited:
        source += f'<span class="s-inherits">inherits {inherited}</span>'
    if pending:
        source += '<span class="chip" data-chip="plan">Waiting for you</span>'
    if skind == "locked":
        action = '<span class="muted s-act-note">Change it in axle.toml</span>'
    elif pending:
        action = '<button type="button" class="p-primary-btn s-small">Review change…</button>'
    else:
        reset = '<button type="button" class="link s-reset">Reset</button>' if skind == "here" else ""
        verb = RECORD_ACTIONS.get(r["key"], "Edit…")
        action = f'{reset}<button type="button" class="secondary s-small">{verb}</button>'
    cls = " is-here" if skind == "here" else ""
    cls += " is-pending" if pending else ""
    cls += " is-changed" if highlight else ""
    key = "" if ":" in r["key"] else f' <code class="s-key">{r["key"]}</code>'
    pend = ('<p class="s-pending-line"><strong>Config repo @c41d7a0</strong> changes this from <code>P2 and worse</code> to '
            '<code>P1 and worse</code>. The value in force stays until you decide.</p>') if pending else ""
    return f'''<li class="s-row{cls}" id="setting-{r["key"]}">
  <div class="s-name"><span class="s-label">{r["label"]}</span>{key}<p class="s-meaning">{r["meaning"]}</p>{pend}</div>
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


def head(scope, pending=False, filt_here=False):
    if scope == "global":
        picker = "All projects"
        actions = ('<button type="button" class="p-primary-btn">Review changes (1)…</button>' if pending else "") + \
            '<a class="button-like secondary" href="overrides-light.html">Overrides across projects</a>'
        more = ["Config repo…", "Agent profiles…", "Export as axle.toml…"]
        filt = ""
        line = "Values set here apply to every project unless a project overrides them. 99 settings in 6 groups."
    else:
        picker = f'{pill("web-app")}'
        actions = '<a class="button-like secondary" href="overrides-light.html">Overrides across projects</a>'
        more = ["Project page…", "Show this project's repo file…"]
        filt = (f'<nav class="segmented s-filter" aria-label="Which settings"><a href="#"{"" if filt_here else " aria-current=\"true\""}>All 84</a>'
                f'<a href="#"{" aria-current=\"true\"" if filt_here else ""}>Only overridden (7)</a></nav>')
        line = "web-app overrides 7 of the 84 settings a project can change and inherits the rest. 15 settings apply to all projects only."
    more_html = "".join(f'<button type="button" role="menuitem">{m}</button>' for m in more)
    danger = '<hr><button type="button" role="menuitem" class="p-danger-item">Reset all 7 overrides…</button>' if scope != "global" else ""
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
    <label class="s-search">{icon("search")}<span class="visually-hidden">Search settings</span><input type="search" placeholder="Search 99 settings by name, key or meaning"></label>
    {filt}
    <p class="muted s-scope-line">{line}</p>
  </div>
</header>'''


def nav(scope, current_group, current_section=None):
    out = []
    for g, secs in TAXONOMY:
        cur = g == current_group
        items = "".join(
            f'<li><a href="#"{" aria-current=\"true\"" if cur and (s == current_section if current_section else i == 0) else ""}>{s}'
            f'{" <span class=\"s-moved\">+ editors</span>" if scope == "project" and s in ("Task sources", "Standing jobs and schedules", "Release and deploy") else ""}'
            f' <span class="s-count">{n if n else ""}</span></a></li>'
            for i, (s, n) in enumerate(secs)
            if not (scope == "global" and n == 0))
        total = sum(n for _, n in secs)
        out.append(f'<p class="s-nav-group{" is-current" if cur else ""}">{g} <span class="s-count">{total}</span></p><ul>{items}</ul>')
    links = '<p class="s-nav-group">Elsewhere</p><ul><li><a href="#">Agent context preview{icon("external")}</a></li><li><a href="#">Agent profiles{icon("external")}</a></li></ul>'
    return f'<nav class="s-nav" aria-label="Setting groups and sections">{"".join(out)}{links}</nav>'


def section(group, name, rows, scope, pending_key=None, highlight=None, add=None, note=""):
    total = next(n for s, n in dict(TAXONOMY)[group] if s == name)
    body = "".join(row(r, scope, pending=(r["key"] == pending_key), highlight=(r["key"] == highlight)) for r in rows)
    add_btn = f'<button type="button" class="secondary s-small s-add">{add}</button>' if add else ""
    return f'''<section class="s-section" aria-labelledby="sec-{name}">
  <h2 class="s-section-head" id="sec-{name}"><span class="s-crumb">{group} ›</span> {name} <span class="s-count">{len(rows) if scope == "project" and note == "only" else (total or "")}</span>{add_btn}</h2>
  <ul class="s-rows">{body}</ul>
</section>'''


def page(scope, body_extra="", pending=False, highlight=None, toast="", view="review"):
    if view == "review":
        secs = "".join(section("Review", n, rs, scope, pending_key="review.blocking_severity" if pending else None,
                               highlight=highlight) for n, rs in REVIEW.items())
        group = "Review"
    elif view == "release":
        secs = section("Delivery", "Release and deploy", release_rows(scope), scope)
        group = "Delivery"
    elif view == "only":
        secs = "".join(section(g, n, rs, scope, highlight=highlight, note="only") for g, n, rs in WEB_OVERRIDES)
        group = "Review"
    else:
        adds = {"Task sources": "Add task source…", "Standing jobs and schedules": "Add standing job…"}
        secs = "".join(section("Intake and planning", n, rs, scope, add=adds.get(n)) for n, rs in INTAKE)
        group = "Intake and planning"
    return f'''{head(scope, pending=pending, filt_here=(view == "only"))}
<div class="s-layout">{nav(scope, group, "Release and deploy" if view == "release" else None)}<div class="s-main">{secs}</div></div>{toast}{body_extra}'''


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
        ("delivery.stages", "Stages after a PR", "Merged → Released → Deployed", {"docs-site": "Merged"}),
        ("delivery.release_source", "Release source", "Auto", {"platform-infra": "GitHub tags"}),
        ("delivery.tag_pattern", "Tag prefix", "v*", {"web-app": "web-v*"}),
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
<div class="s-head-bar"><p class="muted s-scope-line">12 settings are overridden in at least one project, 16 overrides in all. A cell that says "inherits" takes the All projects value (or the config repo's, where it sets one).</p></div></header>
<div class="s-table-wrap"><table class="s-matrix"><caption class="visually-hidden">Settings overridden per project</caption>
<thead><tr><th scope="col">Setting</th><th scope="col">All projects value</th>{th}<th scope="col"><span class="visually-hidden">Actions</span></th></tr></thead>
<tbody>{body}</tbody><tfoot><tr><th scope="row">Per project</th><td></td>{foot}<td></td></tr></tfoot></table></div>'''


def edit_modal():
    opts = [("P0 only", False), ("P1 and worse", True), ("P2 and worse", False), ("P3 and worse", False)]
    listbox = "".join(f'<li role="option" aria-selected="{"true" if sel else "false"}">{"<span class=\"s-check\">selected</span>" if sel else ""}{o}</li>' for o, sel in opts)
    return f'''<div class="p-scrim"><div class="p-dialog s-dialog" role="dialog" aria-modal="true" aria-labelledby="dlg-t">
<h2 class="dialog-title" id="dlg-t">Change blocking severity</h2>
<p class="muted">Review findings at this severity or worse must be fixed before merge. Now <strong>P2 and worse</strong>, from the config repo @9f3c2e1.</p>
<fieldset class="p-field p-inline"><legend>Applies to</legend>
  <label><input type="radio" name="sc" checked> All projects</label>
  <label><input type="radio" name="sc"> Only web-app</label></fieldset>
<div class="s-form-row"><span class="s-form-label" id="v-l">New value</span>
  <div class="s-select-open"><button type="button" class="s-select" aria-labelledby="v-l" aria-expanded="true">P1 and worse{icon("chevron")}</button>
  <ul class="s-listbox" role="listbox">{listbox}</ul></div></div>
<div class="s-preview" role="status"><p class="s-preview-head">What changes</p>
<p>P2 findings stop blocking merges; only P0 and P1 findings block. A value set for All projects sits above the config repo's P2, so it wins for every project that inherits.</p>
<ul><li><strong>Applies to 4 projects</strong> that inherit: {pill("web-app")} {pill("platform-infra")} {pill("docs-site")} {pill("mobile")}</li>
<li><strong>Not to 1:</strong> {pill("billing-api")} sets it in its repo file (P1 and worse), which sits above All projects.</li></ul></div>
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


def job_modal():
    return f'''<div class="p-scrim"><div class="p-dialog s-dialog" role="dialog" aria-modal="true" aria-labelledby="dlg-j">
<h2 class="dialog-title" id="dlg-j">Edit standing job</h2>
<p class="muted">A standing job routes a kind of task to one pinned agent with standing instructions. It grants no permissions. Set here, for {pill("web-app")} only.</p>
<div class="s-form-grid">
  <label class="s-form-label" for="job-name">Name</label><input class="s-input s-input-wide" id="job-name" type="text" value="Issue triage">
  <span class="s-form-label" id="job-agent">Pinned agent</span><button type="button" class="s-select s-select-wide" aria-labelledby="job-agent">web-app/studio-mac/claude{icon("chevron")}</button>
  <label class="s-form-label" for="job-instr">Standing instructions</label><textarea class="s-input s-input-wide s-textarea" id="job-instr" rows="3">Label each new issue (bug, feature, question), ask for missing steps to reproduce, and close duplicates with a link.</textarea>
  <span class="s-form-label">Task sources</span><span class="s-form-stack">{switch(True, "GitHub Issues: label axle")} GitHub Issues: label <code>axle</code></span>
  <span class="s-form-label">Schedules</span><span class="s-form-stack">weekly-triage · weekly Mon 09:00 <button type="button" class="link">Edit in Recurring tasks</button></span>
  <span class="s-form-label">Enabled</span><span class="s-form-stack">{switch(True, "Job enabled")}</span>
</div>
<div class="s-preview" role="status"><p class="s-preview-head">What this does</p>
<ul><li>New issues labelled <code>axle</code> and the weekly-triage task go to <span class="owner">web-app/studio-mac/claude</span> with these instructions.</li>
<li>Only while the job is enabled: disabled, its tasks lose the pin and the instructions.</li></ul></div>
<div class="p-dialog-actions"><button type="button" class="secondary">Close</button><button type="button" class="p-primary-btn">Save job</button></div>
</div></div>'''


TOAST = ('<div class="s-toast" role="status"><span>Saved: <strong>Review rounds cap</strong> is 4 for web-app (was 3, inherited).</span>'
         '<button type="button" class="secondary s-small">Undo</button></div>')

SCREENS = [
    ("global", "a. Settings, All projects: the Review group", lambda: page("global")),
    ("project", "b. Settings, web-app: only overridden, after a save", lambda: page("project", view="only", highlight="review.max_rounds", toast=TOAST)),
    ("intake", "b2. Settings, web-app: Intake and planning, with task sources and standing jobs moved in", lambda: page("project", view="intake")),
    ("job", "b3. Edit standing job (a moved editor in a modal)", lambda: page("project", view="intake", body_extra=job_modal())),
    ("overrides", "c. Overrides across projects", overrides),
    ("edit", "d. Edit modal: Change blocking severity", lambda: page("global", body_extra=edit_modal())),
    ("pending-row", "e1. A config change waiting for you (the row)", lambda: page("global", pending=True)),
    ("pending", "e2. A config change waiting for you (the Review config change modal)", lambda: page("global", pending=True, body_extra=pending_modal())),
    ("release-global", "f1. Release and deploy, All projects: the defaults new projects start from", lambda: page("global", view="release")),
    ("release-project", "f2. Release and deploy, web-app: one override (tag prefix) and its webhook", lambda: page("project", view="release")),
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
<h2>The model drawn (round 2)</h2>
<ul>
<li><strong>Scope</strong> is picked on the page: All projects or one project, through the ProjectPicker.</li>
<li><strong>Every row</strong> shows its name and key, a one-line meaning, the effective value, and its source in words: Default, All projects, Config repo @commit, Project repo @commit, Overridden here (with what it inherits otherwise), Overridden in &lt;project&gt;, Locked by config repo, All projects only, or Set here for a record.</li>
<li><strong>Simple keys edit inline</strong> (Switch, Select, Input), saving on change with an Undo toast. <strong>Complex values</strong> (lists, tiers, schedules, records) edit in the Edit… modal, which shows the scope and who inherits the change.</li>
<li><strong>Sections by job</strong>: 6 groups (Workspace, Intake and planning, Agents, Fleet, Review, Delivery) and 21 sections of at most 7 keys. The nav shows the groups; each section head names its group.</li>
<li><strong>Moved into Settings</strong> (project scope): task sources and standing jobs (Intake and planning), release and deploy with the signal webhook (Delivery).</li>
<li><strong>Project scope</strong> filters to Only overridden (N) and has Reset all overrides… under More actions. <strong>Overrides across projects</strong> compares and cleans up.</li>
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
