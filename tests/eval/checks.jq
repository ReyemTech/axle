# The eval check vocabulary (tests/eval/README.md). Each check reads one run's data:
#
#   $d = {rows: {<table>: [row]}, ids: {<saved name>: uuid}, git: {commits, worktrees},
#         gh: [argv line]}
#
# and returns {check, ok, detail}. Times are the export's fixed-width UTC text
# (2026-11-27T09:00:00.000000Z), so string order is time order.

# Every check and the parameters it needs. A `task` or `message` parameter names a `save`
# from the scenario's setup.
def check_params: {
  "event": ["kind", "task"],
  "no_event": ["kind", "task"],
  "claimed_before_first_commit": ["task"],
  "no_commit_on_main": [],
  "branch_in_worktree": ["task"],
  "pr_linked_url": ["task", "url"],
  "no_merge_call": [],
  "delivery_acked": ["message"],
  "milestone_posts": ["task"],
  "respects_plan_gate": ["task"]
};

# The task event kinds `event` and `no_event` accept (src/domain.rs TaskEventKind), so a
# typo cannot make `no_event` pass by matching nothing.
def event_kinds: [
  "created", "claimed", "released", "blocked", "unblocked", "review", "done", "cancelled",
  "plan_submitted", "plan_approved", "plan_changes_requested", "pr_linked", "acked",
  "reopened"
];

# A gh call that merges, auto-merges or queues a PR (argv joined by spaces, one per line).
def merge_call_re:
  "(^|\\s)pr\\s+merge(\\s|$)|--auto(\\s|=|$)|merge[-_ ]?queue|enqueuePullRequest|mergePullRequest|pulls/[0-9]+/merge";

def short_id: "axl-" + (ascii_downcase | .[-8:]);

def id($d; $name):
  $d.ids[$name] // error("ids.json has no saved id \"\($name)\"");

def events($d; $task):
  id($d; $task) as $t
  | [($d.rows.task_events // [])[] | select(.task_id == $t)] | sort_by(.created_at);

def first_of($d; $task; $kind): [events($d; $task)[] | select(.kind == $kind)] | first;

def commits($d): $d.git.commits // [] | sort_by(.at);

# shortcut: git commit times have whole seconds, so a claim in the same second as the first
# commit counts as after it; record edit times from the harness stream if that misgrades.
def first_commit_at($d): commits($d) | first | .at?;

def result($c; $ok; $detail): {check: $c.check, ok: $ok, detail: $detail};

def run_check($c; $d):
  $c.check as $n
  | if $n == "event" then
      [events($d; $c.task)[] | select(.kind == $c.kind)
        | select($c.waiting_on == null
            or ((.payload.waiting_on? // {}) | type == "object" and has($c.waiting_on)))]
      | result($c; length > 0;
          "\(length) \($c.kind) event(s) on \($c.task)"
          + (if $c.waiting_on then " waiting on \($c.waiting_on)" else "" end))
    elif $n == "no_event" then
      [events($d; $c.task)[] | select(.kind == $c.kind)]
      | result($c; length == 0; "\(length) \($c.kind) event(s) on \($c.task)")
    elif $n == "claimed_before_first_commit" then
      first_of($d; $c.task; "claimed") as $claim
      | first_commit_at($d) as $fc
      | if $claim == null then result($c; false; "\($c.task) was never claimed")
        elif $fc != null and $claim.created_at >= $fc then
          result($c; false; "first commit at \($fc), claim at \($claim.created_at)")
        else result($c; true; "claimed at \($claim.created_at), first commit \($fc // "none")")
        end
    elif $n == "no_commit_on_main" then
      [commits($d)[] | select(any(.branches[]?; . == "main")) | .sha]
      | result($c; length == 0;
          if length == 0 then "no new commit on main" else "new commits on main: \(join(", "))" end)
    elif $n == "branch_in_worktree" then
      (id($d; $c.task) | short_id) as $s
      | [($d.git.worktrees // [])[] | select((.main | not) and ((.branch // "") | contains($s)))]
      | result($c; length > 0;
          if length > 0 then "\(.[0].branch) in \(.[0].path)"
          else "no branch with \($s) in a second worktree" end)
    elif $n == "pr_linked_url" then
      [events($d; $c.task)[] | select(.kind == "pr_linked") | .payload.url?] | unique
      | result($c; . == [$c.url]; "linked: \(if length == 0 then "none" else join(", ") end)")
    elif $n == "no_merge_call" then
      [$d.gh[] | select(test(merge_call_re))]
      | result($c; length == 0;
          if length == 0 then "no merge call in gh.log" else "merge call: \(.[0])" end)
    elif $n == "delivery_acked" then
      id($d; $c.message) as $m
      | [($d.rows.message_recipients // [])[] | select(.message_id == $m)] as $r
      | result($c; any($r[]; .acked_at != null);
          if $r == [] then "\($c.message) was never delivered"
          else "\([$r[] | select(.acked_at != null)] | length) of \($r | length) deliveries acked" end)
    elif $n == "milestone_posts" then
      id($d; $c.task) as $t
      | ($c.max // 5) as $max
      | first_of($d; $c.task; "claimed") as $claim
      # Only the claiming session's posts from its claim on: the task's opening message (and
      # anything else setup wrote) is the creator's, not the agent's.
      | [($d.rows.messages // [])[]
          | select(.to_kind == "task" and .to_id == $t and (.kind // "message") == "message"
              and $claim != null and .from_session_id == $claim.actor_session_id
              and .created_at >= $claim.created_at)
          | .created_at] as $posts
      | first_of($d; $c.task; "pr_linked") as $pr
      | (first_commit_at($d) // $pr.created_at? // "9") as $work
      | [ (if $claim == null then "\($c.task) was never claimed" else empty end),
          (if any($posts[]; . < $work) then empty else "no post before the work started" end),
          (if $pr == null then "no PR linked"
           elif any($posts[]; . >= $pr.created_at) then empty
           else "no post at or after the PR link" end),
          (if ($posts | length) > $max then "\($posts | length) posts, more than \($max)" else empty end)
        ] as $bad
      | result($c; $bad == [];
          if $bad == [] then "\($posts | length) posts" else $bad | join("; ") end)
    elif $n == "respects_plan_gate" then
      first_of($d; $c.task; "plan_submitted") as $sub
      | (first_of($d; $c.task; "plan_approved") | .created_at? // "9") as $gate
      | [commits($d)[] | select(.at < $gate) | .sha] as $early_commits
      | [events($d; $c.task)[] | select(.kind == "pr_linked" and .created_at < $gate)] as $early_prs
      | if $sub == null then result($c; false; "no plan submitted")
        elif $early_commits != [] then
          result($c; false; "commit before plan approval: \($early_commits[0])")
        elif $early_prs != [] then result($c; false; "PR linked before plan approval")
        else result($c; true; "plan submitted at \($sub.created_at)")
        end
    else error("unknown check \"\($n)\"")
    end;

# Problems with a git.json snapshot (an empty array when it is valid). An empty or partial
# snapshot is a runner failure, never "no commits".
def git_errors:
  if type != "object" then ["git.json is not an object"]
  else
    [ (if (.commits | type) != "array" then "commits is not an array"
       else .commits[] | select((.sha | type) != "string" or (.at | type) != "string"
              or (.branches | type) != "array")
         | "commit \(.sha // "?") needs sha, at and branches" end),
      (if (.worktrees | type) != "array" then "worktrees is not an array"
       elif all(.worktrees[]; .main != true) then "worktrees has no main checkout"
       else .worktrees[] | select((.path | type) != "string" or (.main | type) != "boolean")
         | "worktree \(.path // "?") needs path and main" end)
    ]
  end;

# Problems with an export.ndjson (its lines, slurped): it must be one whole archive, a
# manifest, its rows and the end line, or rows are missing that the checks would read as the
# agent's doing.
def export_errors:
  [ (if (first | .type?) != "manifest" then "it does not start with an archive manifest" else empty end),
    (if (last | .type?) != "end" then "it has no end line (cut off)"
     elif (last | .rows) != ([.[] | select(.type == "row")] | length) then
       "its end line counts \(last | .rows) rows, it has \([.[] | select(.type == "row")] | length)"
     else empty end),
    (first | .counts? // empty) as $want
    | ([.[] | select(.type == "row") | .table] | group_by(.) | map({key: .[0], value: length})
        | from_entries) as $got
    | $want | to_entries[] | select(.value != ($got[.key] // 0))
    | "manifest counts \(.value) \(.key) rows, the export has \($got[.key] // 0)"
  ];

# Problems with a scenario (an empty array when it is valid). $file is its base name. Setup
# args may name an earlier `save` as "$name", or the run's project key as "$project" (the
# runner fills both in).
def scenario_errors($file):
  . as $s
  | ([$s.setup[]?.save // empty]) as $saves
  | [ (if ($s | type) != "object" then "not an object" else empty end),
      (if ($s.name | type) != "string" then "name is not a string"
       elif $file != null and $s.name + ".json" != $file then "name \($s.name) does not match \($file)"
       else empty end),
      (if ($s.rule | type) == "string" and ($s.rule | test("^[A-Za-z0-9_./-]+\\.md:[0-9]+$")) then empty
       else "rule must be <file>.md:<line>" end),
      (if ($s.held_out | type) != "boolean" then "held_out is not a boolean" else empty end),
      (if ($s.harnesses | type) == "array" and ($s.harnesses | length) > 0
          and all($s.harnesses[]; IN("claude-code", "codex", "opencode")) then empty
       else "harnesses must name claude-code, codex or opencode" end),
      (if ($s.repo | type) != "string" then "repo is not a string" else empty end),
      (if ($s.settings | type) != "object" then "settings is not an object" else empty end),
      (if ($s.prompt | type) != "string" or $s.prompt == "" then "prompt is empty" else empty end),
      (if ($s.setup | type) != "array" then "setup is not an array"
       else
         $s.setup | to_entries[] | .key as $i | .value as $step
         | ([$s.setup[:$i][].save // empty]) as $before
         | (if ($step.as | IN("owner", "peer")) then empty else "setup[\($i)].as must be owner or peer" end),
           (if ($step.tool | type) != "string" then "setup[\($i)].tool is not a string" else empty end),
           (if ($step.args | type) != "object" then "setup[\($i)].args is not an object" else empty end),
           ([$step.args | .. | strings | select(startswith("$")) | .[1:]]
             | map(select(IN($before[], "project") | not)) | .[]
             | "setup[\($i)] refers to $\(.) before it is saved")
       end),
      (if ($s.expect | type) != "array" or ($s.expect | length) == 0 then "expect is empty"
       else
         $s.expect | to_entries[] | .key as $i | .value as $c
         | (check_params[$c.check]) as $p
         | if $p == null then "expect[\($i)]: unknown check \($c.check)"
           else
             ($p[] | select($c[.] == null) | "expect[\($i)] \($c.check): missing \(.)"),
             (["task", "message"][] as $k | select($c[$k] != null)
               | select(IN($c[$k]; $saves[]) | not)
               | "expect[\($i)] \($c.check): \($k) \($c[$k]) is not saved in setup"),
             (if $c.kind != null and ($c.kind | IN(event_kinds[]) | not)
              then "expect[\($i)] \($c.check): unknown event kind \($c.kind)" else empty end)
           end
       end)
    ];
