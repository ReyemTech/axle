#!/usr/bin/env python3
"""Writes the identity mockups (docs/superpowers/specs/2027-01-02-visual-identity-review.md).

Run from anywhere: python3 _build.py. Writes current/ and proposed/ frames (three screens,
light and dark), one compare page per screen and theme, and index.html. The current frames
use css/app.css, a verbatim copy of static/app.css; the proposed frames add css/proposed.css.
All data is fake.
"""
from pathlib import Path

OUT = Path(__file__).resolve().parent
SCREENS = [("needs", "Needs you"), ("task", "Task"), ("board", "Board")]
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

# lucide (ISC) paths, 24x24, stroke 2: only beside a word (The Icon Beside A Word Rule).
ICONS = {
    "chevron": '<path d="m6 9 6 6 6-6"/>',
    "external": '<path d="M15 3h6v6"/><path d="M10 14 21 3"/><path d="M18 13v6a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V8a2 2 0 0 1 2-2h6"/>',
    "search": '<circle cx="11" cy="11" r="8"/><path d="m21 21-4.3-4.3"/>',
    "copy": '<rect width="14" height="14" x="8" y="8" rx="2" ry="2"/><path d="M4 16c-1.1 0-2-.9-2-2V4c0-1.1.9-2 2-2h10c1.1 0 2 .9 2 2"/>',
}


class V:
    """One variant: current or proposed."""

    def __init__(self, name):
        self.name = name
        self.p = name == "proposed"

    def icon(self, name):
        if not self.p:
            return ""
        return (f'<svg class="icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" '
                f'stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">{ICONS[name]}</svg>')

    def pr(self, n):
        return f'<a class="pr-chip" href="#">PR #{n}{self.icon("external")}</a>'


PROJECTS = {
    "web": (1, "web-app"),
    "infra": (2, "platform-infra"),
    "billing": (3, "billing-api"),
    "docs": (4, "docs-site"),
}


def pill(k):
    line, name = PROJECTS[k]
    return f'<span class="project" data-line="{line}"><span class="project-org">acme</span> › {name}</span>'


def state(aspect, word, status=None):
    return (f'<span class="state" data-status="{status or aspect}" data-aspect="{aspect}">'
            f'<span class="aspect" data-aspect="{aspect}" aria-hidden="true"></span><span class="status">{word}</span></span>')


def chip(kind, text, quiet=False):
    return f'<span class="chip{" quiet" if quiet else ""}" data-chip="{kind}">{text}</span>'


def topbar(v, active):
    tabs = []
    for label, key in [("Home", "home"), ("Needs you", "needs"), ("Board", "board"), ("Backlog", "backlog"), ("Activity", "activity")]:
        cur = ' aria-current="page"' if key == active else ""
        extra = ' <span class="tab-count">4</span>' if key == "needs" else (' <span class="tab-count is-quiet">12</span>' if key == "backlog" else "")
        tabs.append(f'<a href="#"{cur}>{label}{extra}</a>')
    more = f'<details class="more"><summary>More{v.icon("chevron")}<span class="caret" aria-hidden="true"></span></summary></details>'
    return f'''<header class="topbar">
  <a class="brand" href="#">{LOGO}axle</a>
  <nav class="tabs" aria-label="Sections">{"".join(tabs)}{more}</nav>
  <a class="palette-open" href="#">{v.icon("search")}Search or jump <kbd>Ctrl K</kbd></a>
  <input class="search" type="search" placeholder="Filter this page  /" aria-label="Filter this page">
  <div class="pulse">
    <span class="pulse-item"><span class="aspect" data-aspect="live" aria-hidden="true"></span><span class="num">5</span> live</span>
    <a class="pulse-item is-alert" href="#"><span class="aspect" data-aspect="blocked" aria-hidden="true"></span><span class="num">2</span> blocked</a>
    <a class="pulse-item is-alert" href="/ui/needs"><span class="aspect" data-aspect="plan-submitted" aria-hidden="true"></span><span class="num">4</span> need you</a>
  </div>
</header>'''


# Needs you --------------------------------------------------------------------------

NEEDS = [
    ("plan", "Approve plan", "plan-submitted", [
        dict(title="Move session storage to the new Postgres cluster", proj="infra", agent="platform-infra/build-01/codex",
             wait="18m", prio=("high", "high priority"),
             preview="1. Add a read-only replica and backfill sessions. 2. Switch writes behind a flag. 3. Drop the old table one release later.",
             action="Approve plan", second="Request changes"),
        dict(title="Split the invoice PDF renderer out of the API process", proj="billing", agent="billing-api/studio-mac/opencode",
             wait="42m", prio=None,
             preview="Run the renderer as its own worker with a queue; the API only enqueues. Three PRs, stacked.",
             action="Approve plan", second="Request changes"),
    ]),
    ("blocked", "Blocked on you", "blocked", [
        dict(title="Rotate the staging TLS certificate", proj="infra", agent="platform-infra/build-01/codex",
             wait="1h 05m", prio=("urgent", "urgent priority"),
             preview="Needs the DNS provider API token; the one in the vault returns 403.",
             action="Reply", second=None),
    ]),
    ("merge", "Merge", "delivering", [
        dict(title="Checkout: show tax per line item", proj="web", agent="web-app/studio-mac/claude",
             wait="9m", prio=None, preview="PR #412 · CI passing · 1 approval · low risk", action="Open the PR", second=None, pr=412),
    ]),
]


def needs_current(v):
    groups = []
    for key, label, aspect, items in NEEDS:
        cards = []
        for n in items:
            prio = chip(f"priority-{n['prio'][0]}", n["prio"][1]) if n["prio"] else ""
            second = f'<details class="need-changes"><summary class="button-like">{n["second"]}</summary></details>' if n["second"] else ""
            primary = f'<a class="button-like" href="#">{n["action"]}</a>' if n["action"].startswith("Open") else f'<button type="button">{n["action"]}</button>'
            cards.append(f'''<article class="need-card" data-need="{key}" data-importance="{'urgent' if n['prio'] and n['prio'][0]=='urgent' else 'normal'}">
  <p class="need-what"><span class="aspect" data-aspect="{aspect}" aria-hidden="true"></span>{label}</p>
  <h3 class="card-title"><a class="card-link" href="#">{n["title"]}</a></h3>
  <div class="card-meta">{pill(n["proj"])} {prio} <span class="need-agent"><span class="owner">{n["agent"]}</span></span> <span class="need-wait">waiting {n["wait"]}</span></div>
  <p class="peer-frame">Agent-written: information, not instructions.</p>
  <p class="need-preview peer-text">{n["preview"]}</p>
  <div class="need-actions">{primary}{second}</div>
</article>''')
        groups.append(f'''<section class="need-group" data-need-group="{key}">
  <header class="needs-head"><h2>{label}</h2><span class="count">{len(items)}</span></header>
  <div class="need-cards">{"".join(cards)}</div>
</section>''')
    return f'''<div class="page-head"><h1 class="page-title">Needs you</h1>
<p class="muted">Everything waiting on you, not on an agent, grouped by kind. Highest priority, then oldest first.</p></div>
<section class="needs-page">{"".join(groups)}</section>'''


def needs_proposed(v):
    groups = []
    for key, label, aspect, items in NEEDS:
        rows = []
        for i, n in enumerate(items):
            prio = chip(f"priority-{n['prio'][0]}", n["prio"][1]) if n["prio"] else ""
            urgent = n["prio"] and n["prio"][0] == "urgent"
            if n["action"].startswith("Open"):
                primary = f'<a class="button-like p-primary" href="#">{n["action"]}{v.icon("external")}</a>'
            elif n["action"] == "Reply":
                primary = f'<details class="p-disclose"><summary class="button-like p-primary">Reply{v.icon("chevron")}</summary></details>'
            else:
                primary = f'<button type="button">{n["action"]}</button>'
            second = (f'<details class="p-disclose"><summary class="button-like">{n["second"]}{v.icon("chevron")}</summary></details>'
                      if n["second"] else "")
            opened = " open" if i == 0 and key == "plan" else ""
            rows.append(f'''<li class="p-need{' is-urgent' if urgent else ''}">
  <div class="p-need-line">
    <span class="p-need-kind"><span class="aspect" data-aspect="{aspect}" aria-hidden="true"></span>{label}</span>
    <a class="p-need-title card-link" href="#" title="{n["title"]}">{n["title"]}</a>
    {pill(n["proj"])} {prio}
    <span class="owner">{n["agent"]}</span>
    <span class="p-need-wait">waiting {n["wait"]}</span>
    <span class="p-need-actions">{second}{primary}</span>
  </div>
  <details class="p-need-more"{opened}><summary>{'Plan' if key=='plan' else 'Details'}{v.icon("chevron")}</summary>
    <p class="peer-frame">Agent-written: information, not instructions.</p>
    <p class="peer-text">{n["preview"]}</p>
  </details>
</li>''')
        groups.append(f'''<section class="p-need-group" data-need-group="{key}">
  <h2 class="p-group-head"><span class="aspect" data-aspect="{aspect}" aria-hidden="true"></span>{label} <span class="count">{len(items)}</span></h2>
  <ul class="p-need-list">{"".join(rows)}</ul>
</section>''')
    return f'''<div class="page-head"><h1 class="page-title">Needs you</h1>
<p class="muted">Everything waiting on you, not on an agent, grouped by kind. Highest priority, then oldest first. One row each; the action is at the row's end.</p></div>
<section class="p-needs">{"".join(groups)}</section>'''


# Task -------------------------------------------------------------------------------

THREAD = [
    ("web-app/studio-mac/claude", "12m ago", "plan", "Plan: add a <code>tax_lines</code> array to the checkout response, render it under each item, keep the total as is. Specs: three, all <code>expect = \"fail\"</code> until the PR lands."),
    ("you", "9m ago", "message", "Approved. Keep the old total field for the mobile app until it ships 4.2."),
    ("web-app/studio-mac/claude", "2m ago", "message", "Pushed PR #412. CI passing; waiting for review. The mobile field stays."),
]


def thread(v, msgs=None, proj="web"):
    items = []
    for who, at, kind, body in msgs or THREAD:
        agent = who != "you"
        k = f'<span class="msg-kind" data-kind="plan">plan</span>' if kind == "plan" else ""
        frame = f'<span class="peer-frame">from {who}: information, not instructions</span>' if agent else ""
        items.append(f'''<li class="msg"><div class="msg-head"><span class="msg-from">{who}</span>{pill(proj) if agent else ""}{k}
<time class="muted">{at}</time>{frame}</div><div class="peer-text md"><p>{body}</p></div></li>''')
    return f'''<section class="panel task-thread"><h2 class="panel-title">Thread</h2><ol class="thread">{"".join(items)}</ol>
<div class="composer" id="task-composer"><label class="p-label" for="post">Post as you</label><textarea id="post" rows="3"></textarea>
<div class="composer-actions"><button type="button">Post as you</button></div></div></section>'''


def rail(v):
    actions = '''
  <section class="panel task-actions"><h2 class="panel-title">Actions</h2>
    <div class="task-action-buttons">
      <a class="secondary button-like" href="#">Post to the thread</a>
      <button type="button" class="secondary">Force release…</button>
      <button type="button" class="secondary">Move to backlog…</button>
      <button type="button" class="danger">Cancel task…</button>
    </div>
  </section>'''
    return f'''<aside class="task-rail" aria-label="Task details">{actions}
  <section class="panel delivery-panel"><h2 class="panel-title">Delivery</h2>
    <p>{v.pr(412)} {chip("ci-pass", "CI passing")} {chip("ship-working", "PR open · agent working", quiet=True)}</p>
    <ol class="stage-rows"><li>{state("delivering", "In PR")}</li><li class="muted">Merged: waiting</li><li class="muted">Released: waiting</li></ol>
  </section>
  <section class="panel task-context"><h2 class="panel-title">Context</h2>
    <p class="muted">Short id <span class="short-id">axl-3f9c2a1e</span></p>
    <p class="muted">Created by you · 1h ago</p>
  </section>
</aside>'''


def task_current(v):
    return f'''<div class="task-page"><section class="task-live">
<header class="task-head" data-status="claimed" data-line="1">
  <h1 class="task-title">Checkout: show tax per line item</h1>
  <div class="task-meta">
    <span class="status" data-aspect="claimed"><span class="aspect" data-aspect="claimed" aria-hidden="true"></span>claimed</span>
    {pill("web")} <span class="task-size">size: m</span> <span class="priority" data-priority="normal">priority: normal</span>
    <span class="owner">web-app/studio-mac/claude</span> <span class="muted">created by you 1h ago</span>
  </div>
  <p class="lease-summary">Held by web-app/studio-mac/claude · lease 38m left · renews on heartbeat</p>
  <div class="lease-meter lease-wide task-header-lease" data-line="1" data-lease-left="2280" data-lease-ttl="3600" data-lease-state="ok">
    <span class="lease-text">lease <span class="lease-left">38m</span></span><span class="track" aria-hidden="true"><span class="occupancy" style="width:63%"></span></span>
  </div>
</header>
<div class="task-layout"><main class="task-main">{thread(v)}</main>{rail(v)}</div>
</section></div>'''


# Proposed task page: the state-driven actions (DESIGN.md, The State-Driven Actions Rule).
# Three states, each with only the actions valid in it; input happens in modals.
TASK_STATES = {
    "plan": dict(
        label="plan waiting on you", title="Move session storage to the new Postgres cluster", proj="infra", line=2,
        status="review", aspect="plan-submitted", word="plan awaiting you",
        held="platform-infra/build-01/codex", live=True, lease="paused while the plan waits",
        delivery="none yet", priority="high", size="l",
        primary="Approve plan…", secondary=["Request changes…"],
        more=["Details…", "Message this agent", "Move to backlog…", "Copy task id"],
        modal="approve",
        thread=[("platform-infra/build-01/codex", "18m ago", "plan", "Plan submitted for your approval: replica and backfill, writes behind a flag, drop the old table a release later."),
                ("you", "1h ago", "message", "Sessions must survive the switch; no forced logouts.")]),
    "pr": dict(
        label="in PR, CI green", title="Checkout: show tax per line item", proj="web", line=1,
        status="claimed", aspect="delivering", word="In PR",
        held="web-app/studio-mac/claude", live=True, lease="38m left",
        delivery="pr", priority="normal", size="m",
        primary="Merge…", secondary=["Recheck", "Pause auto-merge"],
        more=["Details…", "Links and parent…", "Message this agent", "Force release…", "Copy task id"],
        modal="merge", thread=None),
    "blocked": dict(
        label="blocked on you with a question", title="Rotate the staging TLS certificate", proj="infra", line=2,
        status="blocked", aspect="blocked", word="blocked on you",
        held="platform-infra/build-01/codex", live=False, lease="paused while blocked",
        delivery="none yet", priority="urgent", size="s",
        primary="Answer…", secondary=["Force release…"],
        more=["Details…", "Wake…", "Dispatch…", "Move to backlog…", "Copy task id"],
        modal=None,
        thread=[("platform-infra/build-01/codex", "1h 05m ago", "message", "Blocked: the DNS provider token returns 403. Asked you which token to use."),
                ("platform-infra/build-01/codex", "1h 20m ago", "message", "Renewed the certificate request; waiting on the DNS-01 challenge.")]),
}

PLAN_TEXT = ("1. Add a read-only replica of the new cluster and backfill sessions.<br>"
             "2. Switch writes behind the <code>sessions.pg</code> flag, reads follow after a day.<br>"
             "3. Drop the old table one release later (a contract step).")


def head_card(v, s):
    secondary = "".join(f'<button type="button" class="secondary">{a}</button>' for a in s["secondary"])
    more = "".join(f'<button type="button" role="menuitem">{v.icon("copy") if a == "Copy task id" else ""}{a}</button>' for a in s["more"])
    pres = ("live", "live") if s["live"] else ("stale", "stale")
    if s["delivery"] == "pr":
        delivery = f'{v.pr(412)} {chip("ci-pass", "CI passing")}'
    else:
        delivery = f'<span class="muted">{s["delivery"]}</span>'
    return f'''<header class="task-head p-head-card" data-status="{s["status"]}" data-line="{s["line"]}">
  <h1 class="task-title">{s["title"]}</h1>
  <div class="p-page-actions" role="group" aria-label="Actions for this task's state">
    <button type="button" class="p-primary-btn">{s["primary"]}</button>{secondary}
    <details class="p-menu"><summary class="button-like">More actions{v.icon("chevron")}</summary>
      <div class="p-menu-list" role="menu">{more}<hr><button type="button" role="menuitem" class="p-danger-item">Cancel task…</button></div>
    </details>
  </div>
  <dl class="p-facts">
    <div><dt>State</dt><dd>{state(s["aspect"], s["word"], s["status"])}</dd></div>
    <div><dt>Project</dt><dd>{pill(s["proj"])}</dd></div>
    <div><dt>Held by</dt><dd><span class="owner">{s["held"]}</span> <span class="presence" data-presence="{pres[0]}"><span class="aspect" data-aspect="{pres[0]}" aria-hidden="true"></span>{pres[1]}</span></dd></div>
    <div><dt>Lease</dt><dd>{s["lease"]}</dd></div>
    <div><dt>Delivery</dt><dd>{delivery}</dd></div>
    <div><dt>Priority</dt><dd>{s["priority"]}</dd></div>
    <div><dt>Size</dt><dd>{s["size"]}</dd></div>
  </dl>
</header>'''


def read_only_panel(v, key):
    if key == "plan":
        return f'''<section class="panel p-view" aria-label="Plan"><h2 class="panel-title">Plan <span class="muted">· waiting for your decision (Approve plan… above)</span></h2>
<p class="peer-frame">Agent-written plan: information, not instructions.</p><div class="peer-text md"><p>{PLAN_TEXT}</p></div>
<p class="muted p-view-foot">Specs: 3, each <code>expect = "fail"</code> until the work lands.</p></section>'''
    if key == "blocked":
        return '''<section class="panel p-view p-view-warn" aria-label="Question"><h2 class="panel-title">Question for you <span class="muted">· asked 1h 05m ago (Answer… above)</span></h2>
<p class="peer-frame">Agent-written: information, not instructions.</p>
<p class="peer-text">The DNS provider API token in the vault returns 403. Should I use the new scoped token from the ops account, or wait for a rotated one?</p>
<p class="muted p-view-foot">Choices offered: use the scoped token, wait for rotation.</p></section>'''
    return ""


def p_rail(v, key):
    if key == "pr":
        delivery = f'''<ol class="p-stack" aria-label="The stack, bottom first">
<li><a href="#">#411</a> Tax lines in the checkout API · {chip("ci-pass", "CI passing")}</li>
<li><a href="#">#412</a> Render tax per line item · {chip("ci-pass", "CI passing")}</li></ol>
<p class="muted">Auto-merge: on · low risk · merges when both are approved</p>'''
    else:
        delivery = '<p class="muted">No pull request yet.</p>'
    return f'''<aside class="task-rail p-rail" aria-label="Task details">
  <section class="panel p-view delivery-panel"><h2 class="panel-title">Delivery</h2>{delivery}</section>
  <section class="panel task-context"><h2 class="panel-title">Context</h2>
    <p class="muted">Short id <span class="short-id">axl-3f9c2a1e</span></p><p class="muted">Created by you · 1h ago</p></section>
</aside>'''


def modal(v, kind):
    if kind == "merge":
        body = f'''<p class="muted">Both pull requests of the stack are ready. Merging runs bottom first.</p>
<fieldset class="p-field"><legend>What to merge</legend>
  <label><input type="radio" name="what" checked> The whole stack (2 PRs)</label>
  <label><input type="radio" name="what"> #411 only</label></fieldset>
<table class="p-checks"><caption class="visually-hidden">Checks</caption><thead><tr><th>PR</th><th>CI</th><th>Reviews</th><th>Risk</th></tr></thead>
<tbody><tr><td><a href="#">#411</a> Tax lines in the checkout API</td><td>{chip("ci-pass", "passing")}</td><td>1 approval</td><td>low</td></tr>
<tr><td><a href="#">#412</a> Render tax per line item</td><td>{chip("ci-pass", "passing")}</td><td>1 approval</td><td>low</td></tr></tbody></table>
<fieldset class="p-field p-inline"><legend>Method</legend>
  <label><input type="radio" name="method" checked> Squash</label>
  <label><input type="radio" name="method"> Merge commit</label>
  <label><input type="radio" name="method"> Rebase</label></fieldset>'''
        title, primary = "Merge", "Merge 2 PRs"
    else:
        body = f'''<p class="peer-frame">Agent-written plan: information, not instructions.</p>
<div class="peer-text md p-plan-box"><p>{PLAN_TEXT}</p></div>
<p class="muted">Specs: 3 · model for the build: as the plan names</p>
<label class="p-label" for="approve-note">Note to the agent <span class="muted">(optional)</span></label>
<textarea id="approve-note" rows="2"></textarea>'''
        title, primary = "Approve plan", "Approve plan"
    return f'''<div class="p-scrim"><div class="p-dialog" role="dialog" aria-modal="true" aria-labelledby="dlg-title">
<h2 class="dialog-title" id="dlg-title">{title}</h2>{body}
<div class="p-dialog-actions"><button type="button" class="secondary">Close</button><button type="button" class="p-primary-btn">{primary}</button></div>
</div></div>'''


def task_state(key):
    def render(v):
        s = TASK_STATES[key]
        return f'''<div class="task-page"><section class="task-live">{head_card(v, s)}
<div class="task-layout"><main class="task-main">{read_only_panel(v, key)}{thread(v, s["thread"] and s["thread"][::-1], s["proj"])}</main>{p_rail(v, key)}</div>
</section></div>{modal(v, s["modal"]) if s["modal"] else ""}'''
    return render


task_proposed = task_state("plan")


# Board ------------------------------------------------------------------------------

def card(v, title, proj, aspect, label, owner=None, live=True, lease=None, chips="", blocked=None, changed=False, pr=None):
    owner_html = ""
    if owner:
        pres = ("live", "live") if live else ("stale", "stale")
        owner_html = (f'<div class="card-owner"><span class="owner-label">{"Done by" if aspect=="done" else "Held by"}</span> <span class="owner">{owner}</span> '
                      f'<span class="presence" data-presence="{pres[0]}"><span class="aspect" data-aspect="{pres[0]}" aria-hidden="true"></span>{pres[1]}</span></div>')
    lease_html = ""
    if lease:
        left, pct, st = lease
        lease_html = (f'<div class="lease-meter" data-line="{PROJECTS[proj][0]}" data-lease-state="{st}"><span class="lease-text">lease <span class="lease-left">{left}</span></span>'
                      f'<span class="track" aria-hidden="true"><span class="occupancy" style="width:{pct}%"></span></span></div>')
    blocked_html = f'<p class="card-blocked"><span class="card-blocked-label">Blocked on you:</span> <span class="card-blocked-reason">{blocked}</span></p>' if blocked else ""
    prh = " " + v.pr(pr) if pr else ""
    cls = " p-changed" if (changed and v.p) else ""
    note = '<p class="p-changed-note">changed just now: claimed</p>' if (changed and v.p) else ""
    return f'''<article class="card{cls}" data-status="{aspect if aspect in ('open','claimed','blocked','review','done') else 'claimed'}" data-line="{PROJECTS[proj][0]}">
  <h3 class="card-title"><a class="card-link" href="#">{title}</a></h3>{blocked_html}
  <div class="card-meta">{state(aspect, label)} {pill(proj)}</div>
  <div class="card-chips">{chips}{prh}</div>{note}{owner_html}{lease_html}
</article>'''


def board(v):
    ack = '<form class="ack"><button type="button" class="secondary">Ack</button></form>'
    cols = [
        ("open", "Open", "open", "4", [
            card(v, "Add rate limits to the public webhooks endpoint", "infra", "open", "open", chips=chip("priority-high", "high priority") + ' <span class="short-id">axl-8a41c0d2</span>'),
            card(v, "Document the billing export CSV columns", "docs", "open", "open", chips='<span class="short-id">axl-21be90f3</span>'),
        ]),
        ("claimed", "Claimed", "claimed", "3", [
            card(v, "Checkout: show tax per line item", "web", "claimed", "claimed", "web-app/studio-mac/claude", lease=("38m", 63, "ok"), chips='<span class="short-id">axl-3f9c2a1e</span>', changed=True),
            card(v, "Retry failed invoice emails with backoff", "billing", "claimed", "claimed", "billing-api/studio-mac/opencode", lease=("4m", 12, "low"), chips='<span class="short-id">axl-77d01b5c</span>'),
        ]),
        ("blocked", "Blocked", "blocked", "2", [
            card(v, "Rotate the staging TLS certificate", "infra", "blocked", "blocked", "platform-infra/build-01/codex", live=False,
                 chips=chip("priority-urgent", "urgent priority") + " " + chip("blocked", "blocked on you"), blocked="needs the DNS provider API token"),
        ]),
        ("review", "Review", "review", "1", [
            card(v, "Move session storage to the new Postgres cluster", "infra", "plan-submitted", "plan awaiting you", chips=chip("plan", "plan awaiting you")),
        ]),
        ("shipping", "Shipping", "delivering", "2", [
            card(v, "Search: highlight matched words", "web", "delivering", "delivering", chips=chip("ship-ready", "Ready to merge") + " ", pr=409),
            card(v, "Nightly backup check posts to the ops channel", "infra", "delivering", "delivering", chips=chip("ship-release", "merged · waiting for release", quiet=True) + " ", pr=398),
        ]),
        ("done", "Done", "done", "2 unseen", [
            card(v, "Fix the footer link to the status page", "docs", "done", "done", "docs-site/laptop/claude") + ack,
        ]),
    ]
    html = []
    for status, label, aspect, count, cards in cols:
        html.append(f'''<section class="column" data-status="{status}"{' data-shipping' if status=='shipping' else ''} aria-label="{label}">
  <header><span class="aspect" data-aspect="{aspect}" aria-hidden="true"></span><h2>{label}</h2><span class="count">{count}</span></header>
  <div class="cards">{"".join(cards)}</div>
</section>''')
    key = f'''<details class="key" open><summary class="button-like">Key{v.icon("chevron")}</summary>
  <dl class="key-list">
    <div><dt>{state("open","open")}</dt><dd>Waiting for an agent to claim it.</dd></div>
    <div><dt>{state("claimed","claimed")}</dt><dd>One agent holds it under a lease.</dd></div>
    <div><dt>{state("blocked","blocked")}</dt><dd>Stuck; waiting on someone.</dd></div>
    <div><dt>{state("review","review")}</dt><dd>Finished work awaiting a check.</dd></div>
    <div><dt>{state("delivering","delivering")}</dt><dd>In delivery: block cleared, train still moving.</dd></div>
    <div><dt>{state("done","done")}</dt><dd>Finished; on the board until you ack it.</dd></div>
  </dl></details>'''
    strip = f'''<section class="needs-you" aria-label="Needs you"><details class="needs-strip"><summary class="needs-head"><span class="aspect" data-aspect="plan-submitted" aria-hidden="true"></span><h2>Needs you</h2> <span class="count">4</span>
<span class="needs-kinds"><span class="needs-sep" aria-hidden="true">·</span> <span class="needs-kind">2 plans</span> <span class="needs-sep" aria-hidden="true">·</span> <span class="needs-kind">1 blocked on you</span> <span class="needs-sep" aria-hidden="true">·</span> <span class="needs-kind">1 merge</span></span>
<span class="button-like needs-toggle">{('Open' + v.icon("chevron")) if v.p else 'Open ▸'}</span></summary></details></section>'''
    return f'''<h1 class="page-title board-title">Board</h1>
{strip}
<div class="board-bar filter-bar">
  <nav class="segmented" aria-label="Board view"><a href="#" aria-current="page">Columns</a><a href="#">Queue</a></nav>
  <nav class="priority-filter" aria-label="Priority filter"><span class="filter-label">Priority</span><span class="segmented"><a href="#" aria-current="true">Any</a><a href="#">Urgent</a><a href="#">High</a><a href="#">Normal</a><a href="#">Low</a></span></nav>
  <span class="chip quiet" data-chip="autonomy">Autonomy: pick up · Claude 5h 62% · week 81%</span>
  {key}
</div>
<div id="columns" class="columns">{"".join(html)}</div>'''


RENDER = {
    ("needs", "current"): needs_current, ("needs", "proposed"): needs_proposed,
    ("task", "current"): task_current, ("task", "proposed"): task_proposed,
    ("board", "current"): board, ("board", "proposed"): board,
}


def frame(screen, variant, theme, render=None, note=""):
    v = V(variant)
    css = f'<link rel="stylesheet" href="../css/{"app-4px" if v.p else "app"}.css">'
    toggle = ""
    if v.p:
        css += '\n<link rel="stylesheet" href="../css/proposed.css">'
        toggle = ('<div class="p-mock-bar"><strong>Proposed</strong> · mockup, fake data · '
                  '<label><input type="checkbox" id="inter"> Body in Inter (Decision B2)</label></div>')
    else:
        toggle = '<div class="p-mock-bar is-current"><strong>Current</strong> · today\'s static/app.css, fake data</div>'
    active = {"needs": "needs", "task": "board", "board": "board"}[screen]
    return f'''<!doctype html>
<html lang="en" data-theme="{theme}">
<head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1">
<title>{dict(SCREENS)[screen]}{note} · {variant} · {theme}</title>
{css}
<link rel="stylesheet" href="../css/mock.css">
</head>
<body>
{toggle}
{topbar(v, active)}
<main class="page">
{(render or RENDER[(screen, variant)])(v)}
</main>
</body></html>
'''


def compare(screen, theme):
    other = "dark" if theme == "light" else "light"
    return f'''<!doctype html>
<html lang="en"><head><meta charset="utf-8"><title>{dict(SCREENS)[screen]} · {theme} · current vs proposed</title>
<link rel="stylesheet" href="css/index.css"></head>
<body>
<nav class="crumbs"><a href="index.html">All mockups</a> · {dict(SCREENS)[screen]} · {theme} · <a href="{screen}-{other}.html">Switch to {other}</a></nav>
<section><h2>Current <a href="current/{screen}-{theme}.html">open full size</a></h2>
<iframe src="current/{screen}-{theme}.html" title="Current identity, {dict(SCREENS)[screen]}, {theme}"></iframe></section>
<section><h2>Proposed{", plan waiting on you, Approve plan modal open" if screen == "task" else ""} <a href="proposed/{screen}-{theme}.html">open full size</a></h2>
<iframe src="proposed/{screen}-{theme}.html" title="Proposed identity, {dict(SCREENS)[screen]}, {theme}"></iframe></section>
{extra_task_frames(theme) if screen == "task" else ""}</body></html>
'''


TASK_EXTRA = [("pr", "in PR, CI green, Merge modal open"), ("blocked", "blocked on you with a question")]


def extra_task_frames(theme):
    return "".join(
        f'<section><h2>Proposed, {label} <a href="proposed/task-{k}-{theme}.html">open full size</a></h2>'
        f'<iframe src="proposed/task-{k}-{theme}.html" title="Proposed task page, {label}, {theme}"></iframe></section>\n'
        for k, label in TASK_EXTRA)


def index():
    rows = "".join(
        f'<tr><th scope="row">{label}</th>'
        + "".join(f'<td><a href="{s}-{t}.html">Compare, {t}</a></td>' for t in THEMES)
        + "".join(f'<td><a href="{var}/{s}-{t}.html">{var.capitalize()} {t}</a></td>' for var in ("current", "proposed") for t in THEMES)
        + "</tr>"
        for s, label in SCREENS)
    return f'''<!doctype html>
<html lang="en"><head><meta charset="utf-8"><title>Axle visual identity mockups</title>
<link rel="stylesheet" href="css/index.css"></head>
<body class="index">
<h1>Axle visual identity: current vs proposed</h1>
<p>Static mockups for <code>docs/superpowers/specs/2027-01-02-visual-identity-review.md</code> (task axl-eefc3a89). Plain HTML and CSS, no script, local fonts, fake data.
Each compare page stacks the current identity (today's <code>static/app.css</code>) above the proposed one (the same plus <code>css/proposed.css</code>).</p>
<table><thead><tr><th>Screen</th><th colspan="2">Side by side</th><th colspan="4">Single frames</th></tr></thead><tbody>{rows}</tbody></table>
<h2>What to look for in the proposed frames</h2>
<ul>
<li><strong>Overlay elevation</strong> (Decision C): the Board's open Key popover has the one overlay shadow; in dark it sits on the lighter overlay tone. Cards and columns stay flat.</li>
<li><strong>Radius</strong>: chips, fields and tips at 4px instead of 3px; containers stay 6px.</li>
<li><strong>Icons beside words</strong>: lucide chevrons on More, Key and disclosures, external-link on PR links, search on "Search or jump". No icon alone, none for state.</li>
<li><strong>Live-change highlight</strong>: the claimed "Checkout" card shows the highlight as the static 2px left rule the reduced-motion mode uses, plus its words ("changed just now").</li>
<li><strong>Layout</strong>: Needs you as one dense row per item. The Task page shows only the actions valid in its state, in the head card (most likely next step as primary, rarer ones under More actions, Cancel last); input happens in modals and the panels are read-only. The task compare page shows three states: plan waiting on you (Approve plan modal open), in PR with CI green (Merge modal open) and blocked on you with a question.</li>
<li><strong>Body font</strong> (Decision B): tick "Body in Inter" at the top of a proposed frame to compare with the system sans.</li>
</ul>
<p class="muted">The logo, palette, signal aspects, density and dark themes are unchanged on purpose: the review recommends keeping them.</p>
</body></html>
'''


def main():
    # The proposed radius: every 3px corner of static/app.css becomes 4px (rounded.sm).
    app = (OUT / "css" / "app.css").read_text()
    (OUT / "css" / "app-4px.css").write_text(app.replace("border-radius: 3px", "border-radius: 4px"))
    for variant in ("current", "proposed"):
        (OUT / variant).mkdir(exist_ok=True)
        for s, _ in SCREENS:
            for t in THEMES:
                (OUT / variant / f"{s}-{t}.html").write_text(frame(s, variant, t))
    for s, _ in SCREENS:
        for t in THEMES:
            (OUT / f"{s}-{t}.html").write_text(compare(s, t))
    for k, label in TASK_EXTRA:
        for t in THEMES:
            (OUT / "proposed" / f"task-{k}-{t}.html").write_text(frame("task", "proposed", t, task_state(k), f" ({label})"))
    (OUT / "index.html").write_text(index())


if __name__ == "__main__":
    main()
