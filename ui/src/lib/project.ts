// How a project is named everywhere in the UI: `org/repo` from its key, as the server's
// `domain::project_org` and `label_name` read it (src/domain.rs). The forge host is dropped:
// `github.com/reyemtech/axle` is `reyemtech/axle`, a local `local/mbp/notes` is `mbp/notes`,
// and a nested `gitlab.com/acme/mono/web` is `acme/mono/web`. A key with fewer than three
// parts has no org; it shows its display name, or the key itself.

export interface ProjectLabel {
  /** The owner of a forge key, the host of a local key; null when the key has none. */
  org: string | null;
  /** The rest after the org (`axle`, `mono/web`), or the whole name without an org. */
  repo: string;
  /** `org/repo`, or `repo` without an org: what a label, a chip or an input shows. */
  text: string;
  /** The display name, when it says more than the repo; shown as secondary text. */
  name: string | null;
  /** Everything a search matches: org, repo, the display name and the full key. */
  search: string;
}

/** `name` without a leading `org/` (any case), as the server's `label_name` does. */
export function labelName(org: string, name: string): string {
  return name.slice(0, org.length + 1).toLowerCase() === `${org.toLowerCase()}/`
    ? name.slice(org.length + 1)
    : name;
}

export function projectLabel(key: string, displayName?: string | null): ProjectLabel {
  const [, org, ...rest] = key.split("/");
  const shown = displayName?.trim() ?? "";
  if (org && rest.length > 0 && rest.every((p) => p !== "")) {
    const repo = rest.join("/");
    const name = shown === "" ? "" : labelName(org, shown);
    const extra = name !== "" && name.toLowerCase() !== repo.toLowerCase() ? name : null;
    const text = `${org}/${repo}`;
    return { org, repo, text, name: extra, search: [text, extra ?? "", key].join(" ") };
  }
  const repo = shown === "" ? key : shown;
  return { org: null, repo, text: repo, name: null, search: [repo, key].join(" ") };
}

/** Whether every word of `query` appears in `search`, in any order and case. */
export function matchesQuery(search: string, query: string): boolean {
  const haystack = search.toLowerCase();
  return query
    .toLowerCase()
    .split(/\s+/)
    .every((word) => haystack.includes(word));
}
