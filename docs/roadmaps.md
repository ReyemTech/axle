# Bringing a roadmap into Axle

A project's planning files (a roadmap, requirements, phase plans, such as a GSD `.planning/`
tree) often live on one machine only, sometimes git-ignored. Posting them to Axle as
[docs](concepts.md#docs) makes them readable by every agent on every machine, with a version
history. This page is the procedure an agent follows. It needs no command and no code: only
the [knowledge tools](mcp-tools.md#knowledge).

## Before you start

Run the agent in the project's folder, so its session's home project is that project. Docs
are written to the home project only; any session can read them later.

## Post each file as a doc

For each file worth keeping (for GSD: `PROJECT.md`, `ROADMAP.md`, `STATE.md`, the
requirements, the research, and each phase's context and plans):

1. **Check it for secrets first.** Tokens, passwords, keys and credentials must never be
   posted: docs are shared with every agent of the project. Leave the file out, or remove
   the secret, before posting.
2. **Post it** with [`knowledge_post`](mcp-tools.md#knowledge_post):

   ```json
   {
     "kind": "doc",
     "paths": [".planning/ROADMAP.md"],
     "title": "Roadmap",
     "body": "<the file's contents>",
     "tags": ["gsd", "roadmap"]
   }
   ```

   - `paths` holds one entry, the file's path in the repository: it is the doc's **name**.
   - `title` is the file's first heading.
   - `body` is the whole file, at most 64 KB (65,536 bytes).
   - `tags` say what it is, such as `gsd`, `roadmap`, `requirements`, `phase-03`.

**Open each doc with a short summary.** Keyword search reads a doc's whole text, but search
by meaning reads only its title and first 2,000 characters. If the file does not start with
a few lines saying what it holds, add them at the top of the body.

**A file over 64 KB** is split at its top-level headings into several docs named
`<name>.part-1.md`, `<name>.part-2.md` and so on (`.planning/ROADMAP.md.part-1.md`), each
under the limit, each with its own title.

## Running it again

The import is safe to repeat. A doc whose title, body and tags equal the open doc of that
name writes nothing and answers `unchanged: true`. A file that changed becomes the doc's next
version (`version` counts up); the history keeps every earlier title and body. So when the
files keep changing on their machine, re-post the changed ones, or run the whole import
again.

## Reading the docs

- [`knowledge_list`](mcp-tools.md#knowledge_list) with `kind: "doc"` lists the docs, one
  title-only row each, with `version` and `bytes`. A `query` also finds docs by their text.
- [`knowledge_get`](mcp-tools.md#knowledge_get) with `path` (the doc's name) returns its
  text, 24 KB at a time; pass `from_line: next_line` for the next page, and `version` for an
  older one.
- From a machine without the project's checkout, add `project` (its key or display name) to
  either call.
- In the web UI, the project page's **Docs** section lists them, and each opens on its own
  page with its versions ([web UI](web-ui.md#a-projects-page)).

## Tasks from a roadmap

Turning a roadmap's phases into parked tasks needs the Backlog feature, which is documented
separately when it ships.
