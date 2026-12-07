"""Print one CHANGELOG.md release section as an Artifact Hub `artifacthub.io/changes` list.

Usage: python3 -I .github/scripts/chart_changes.py CHANGELOG.md 0.1.13

The output is a YAML list of {kind, description[, links]} objects, the structured form of the
annotation (https://artifacthub.io/docs/topics/annotations/helm/). Keep a Changelog headings
map to Artifact Hub kinds; anything else (release-plz's "Other", "Performance", ...) counts as
"changed". Merge-commit entries are dropped. A missing or empty section prints `[]` and exits
0: release notes must never fail a release. Standard library only, so it runs on any runner.
"""

import json
import re
import sys

KINDS = {
    "added": "added",
    "changed": "changed",
    "deprecated": "deprecated",
    "removed": "removed",
    "fixed": "fixed",
    "security": "security",
}

REPO = "https://github.com/ReyemTech/axle"

VERSION_HEADING = re.compile(r"^##\s+\[?v?([^\]\s]+)\]?")
KIND_HEADING = re.compile(r"^###\s+(.+?)\s*$")
BULLET = re.compile(r"^(\s*)[-*+]\s+(.*)$")
SCOPE = re.compile(r"^\*\(([^)]+)\)\*\s*")
MD_LINK = re.compile(r"\[([^\]]*)\]\(([^)\s]*)\)")
# "(#123)", "([#123](url))" once links are flattened, "#123" at the end
PR_REF = re.compile(r"\s*\(\s*#(\d+)\s*\)|\s+#(\d+)\s*$")
MERGE = re.compile(r"^Merge (pull request|branch)\b", re.IGNORECASE)


def section(lines, version):
    """The lines of the `## [version]` section, without its heading."""
    out, inside = [], False
    for line in lines:
        m = VERSION_HEADING.match(line)
        if m:
            if inside:
                break
            inside = m.group(1) == version
            continue
        if inside:
            out.append(line)
    return out


def clean(text):
    """Plain text for one entry, plus the PR links pulled out of it."""
    links = []
    text = text.strip()
    scope = SCOPE.match(text)
    if scope:
        text = f"{scope.group(1)}: {text[scope.end():]}"
    text = MD_LINK.sub(lambda m: m.group(1), text)

    def pr(m):
        number = m.group(1) or m.group(2)
        links.append({"name": f"PR #{number}", "url": f"{REPO}/pull/{number}"})
        return ""

    text = PR_REF.sub(pr, text)
    text = text.replace("**", "").replace("`", "")
    text = re.sub(r"(?<![\w*])\*(?!\s)([^*]+?)\*(?![\w*])", r"\1", text)
    text = re.sub(r"\s+", " ", text).strip()
    return text, links


def entries(lines):
    kind, items, current = None, [], None
    for line in lines:
        heading = KIND_HEADING.match(line)
        if heading:
            kind = KINDS.get(heading.group(1).strip().lower(), "changed")
            current = None
            continue
        if kind is None or not line.strip():
            current = None if not line.strip() else current
            continue
        bullet = BULLET.match(line)
        if bullet:
            current = [kind, bullet.group(2)]
            items.append(current)
        elif current is not None and line.startswith((" ", "\t")):
            current[1] += " " + line.strip()  # a wrapped bullet
    for kind, raw in items:
        text, links = clean(raw)
        if text and not MERGE.match(text):
            yield kind, text, links


def render(changes):
    if not changes:
        return "[]"
    out = []
    for kind, text, links in changes:
        # JSON strings are valid YAML double-quoted scalars.
        out.append(f"- kind: {kind}")
        out.append(f"  description: {json.dumps(text, ensure_ascii=False)}")
        if links:
            out.append("  links:")
            for link in links:
                out.append(f"    - name: {json.dumps(link['name'])}")
                out.append(f"      url: {json.dumps(link['url'])}")
    return "\n".join(out)


def main(argv):
    if len(argv) != 3:
        print(__doc__.strip().splitlines()[2], file=sys.stderr)
        return 2
    path, version = argv[1], argv[2].lstrip("v")
    try:
        with open(path, encoding="utf-8") as f:
            lines = f.read().splitlines()
    except OSError as e:
        print(f"warning: cannot read {path}: {e}; no changes listed", file=sys.stderr)
        print("[]")
        return 0
    body = section(lines, version)
    if not body:
        print(f"warning: no section for {version} in {path}; no changes listed", file=sys.stderr)
    print(render(list(entries(body))))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
