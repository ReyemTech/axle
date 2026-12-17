#!/usr/bin/env python3
"""Fails when a rendered manifest (stdin) has a mapping with the same key twice.

Kubernetes and yq silently keep the last of duplicate keys, so a template that sets a label
twice renders "fine". This reads Helm's block-style output without a YAML library: a stack
of (indent, keys seen) per mapping, a new mapping for each `- ` list item, and block
scalars (`|`, `>`) skipped.
"""
import re
import sys

KEY = re.compile(r"^(\s*)(- )?([^\s#'\"][^:#]*?|\"[^\"]*\"|'[^']*'):(\s|$)")

def check(text):
    errors = []
    doc = 0
    stack = []  # (indent, set of keys)
    scalar_indent = None
    for n, line in enumerate(text.splitlines(), 1):
        if line.strip() == "---":
            doc += 1
            stack = []
            scalar_indent = None
            continue
        if not line.strip() or line.lstrip().startswith("#"):
            continue
        indent = len(line) - len(line.lstrip(" "))
        if scalar_indent is not None:
            if indent > scalar_indent:
                continue
            scalar_indent = None
        m = KEY.match(line)
        if not m:
            continue
        lead, item, key = len(m.group(1)), m.group(2), m.group(3).strip().strip("\"'")
        kindent = lead + (2 if item else 0)
        while stack and (stack[-1][0] > kindent or (item and stack[-1][0] >= kindent)):
            stack.pop()
        if not stack or stack[-1][0] < kindent:
            stack.append((kindent, set()))
        seen = stack[-1][1]
        if key in seen:
            errors.append(f"line {n}: duplicate key {key!r}")
        seen.add(key)
        rest = line[m.end():].strip()
        if rest[:1] in ("|", ">"):
            scalar_indent = kindent
    return errors

if __name__ == "__main__":
    errors = check(sys.stdin.read())
    for e in errors:
        print(e, file=sys.stderr)
    sys.exit(1 if errors else 0)
