# Changelog

All notable changes to Axle are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and Axle uses
[Semantic Versioning](https://semver.org/spec/v2.0.0.html). Before 1.0, minor versions may
include breaking changes.

## [Unreleased]

## [0.4.6](https://github.com/ReyemTech/axle/compare/v0.4.5...v0.4.6) - 2027-01-02

### Added

- *(ui)* React Backlog page with bulk actions
- *(ui)* React Task page with state-driven actions
- *(operator)* Chat's agent list, conversation and read routes
- *(operator)* board and queue routes
- *(ui)* React shell with top bar, scope, counters, live events and palette
- *(settings)* release and deploy settings with all-projects defaults
- *(ui)* embed the React bundle, mount the operator API at /ui/api, serve the React shell
- *(operator)* task page routes for links, delivery, estimate, spec changes and hand-off

### Fixed

- *(ui)* a React page starts in the URL's ?project= scope
- *(operator)* expose plan_only so Plan this claims keep Move to backlog
- *(operator)* a Queue rank clear refuses a backlog task
- *(board)* a Shipping card's stage comes from its project's stages
- *(board)* one ordering for the classic board and the API
- *(settings)* refuse a delivery save with a locked field before writing
- *(settings)* write only the delivery fields a save changes
- *(settings)* resolve delivery settings inside the sync's write
- *(operator)* expose a pending spec change before it is decided
- *(operator)* match a PR's pause mark by forge and host too
- *(ui)* give /ui/api requests the store's real scope id
- *(settings)* mark work.schedules as enforced

### Other

- Merge pull request #971 from ReyemTech/axl-55c69fd3
- Merge pull request #967 from ReyemTech/axl-e1e5ed42
- *(needs)* card data lives in service::needs
- operator handlers use services, never src/ui
- Merge pull request #966 from ReyemTech/axl-cefef987
- shared task-page actions live in services
- *(settings)* specs for work.schedules enforced

## [0.4.5](https://github.com/ReyemTech/axle/compare/v0.4.4...v0.4.5) - 2027-01-01

### Added

- *(messages)* owner questions close themselves when settled

### Fixed

- *(node)* end runs without waiting on gone groups or dropping their marks
- *(wake)* read release history back to the latest progress
- *(wake)* keep routing a parent whose own PR is still open
- *(chat)* refresh a settled question's bubble in an open chat
- *(wake)* stop re-waking parents with no work and sessions that just released
- *(store)* export the settlement note in archives

### Other

- cheaper Postgres per-test setup
- Merge pull request #953 from ReyemTech/axl-bcbe4f10

## [0.4.4](https://github.com/ReyemTech/axle/compare/v0.4.3...v0.4.4) - 2027-01-01

### Added

- add recipe capabilities and cleanup retries
- *(delivery)* triage open PRs that have no task
- *(sources)* --replace narrows a source's projects
- *(check)* draft guardrails from GitHub Actions workflows
- *(check)* --skip flag and an advisory axl check step in CI
- *(review-jobs)* add reviewer filtering and release
- *(plan)* count paths in the default risk tier for plan auto-approve
- *(node)* run local and recipe fleet runs on named accounts
- *(ui)* show the machine account per session, on limit chips and in Usage

### Fixed

- *(node)* set account_ref on recipe harness offers
- initialize recipe test configs correctly
- move recipe tests after implementation
- respect disabled recipe harnesses
- *(delivery)* track triage tasks by mark and see closures outside the recent window
- *(delivery)* a triage retry adopts the task an earlier attempt created
- *(delivery)* only resume tasks completed while delivery was off
- *(delivery)* follow a done task's open PR once stages are turned on
- *(review-jobs)* keep worker claims moving past a full skip list
- *(review-jobs)* keep the job age limit in shared so the thin build has it
- *(review-jobs)* fail jobs nobody can run after 24h, bound the worker skip list, accept SHA-256 ids
- *(sources)* a stale refresh can't undo a --replace
- *(sources)* wait for the official install before an update, and close a removed source's cards
- *(check)* skip CI checks that may continue on error
- *(check)* fail imported gofmt checks on formatting differences
- *(store)* lock the binding then the queue row in the snapshot fence
- *(store)* keep domain-row-first lock order for effect settlement
- *(accounts)* build the thin client and recover absent credential files
- make account re-auth promotion recoverable
- *(review)* keep searching other repos after a thread lookup error
- *(review)* reply on any PR of a task's stack and on a follow-up's parent PR
- *(fleet)* name no account for recipe nodes
- *(fleet)* judge the selected account's own readings
- *(fleet)* gate claims by launch account
- *(review)* lower the stored round count when a counted round's findings are all rejected
- *(delivery)* keep a push intent's first window on a same-head retry
- *(delivery)* attribute a holder's push from a dirty worktree
- *(delivery)* don't treat a task holder's own push as an external push
- *(review-jobs)* skip tried jobs, release only unrunnable ones, test both backends
- *(ui)* keep the Needs-you page when a boosted merge confirmation posts
- *(sources)* keep one open install card per commit when replacements race
- *(sources)* replace an official install card only while the source serves its commit
- *(plan)* check a middle ** of a declared path against high name patterns
- *(plan)* compare wildcard segments of a declared path as patterns
- *(sources)* serialize install card replacement on Postgres
- *(sources)* supersede a stale official install card when the source moves
- *(plan)* meet declared directories with high globs by prefix or segment
- *(plan)* check dotted names under the default tier as directories
- *(engine)* cap migrated manual sends at one attempt
- *(hook)* reserve the separator for the mail block in session-start budget
- *(webhook)* flush the health of every scope a forge delivery fanned out to
- keep rejected review findings rejected after later replies and store whether the next round counts
- *(usage)* a stop-only limit report labels the session's account
- *(ui)* label a re-check review round as not counted; name reply verdicts in agent rules

### Other

- Merge pull request #943 from ReyemTech/axl-04dce349
- Merge pull request #947 from ReyemTech/axl-cfef77a5
- *(store)* fence effects from effects_queue only and stop legacy mirror writes
- Merge pull request #938 from ReyemTech/axl-422ed246
- Merge pull request #939 from ReyemTech/axl-04c9e4e7
- *(store)* turn JIT off on Axle's Postgres runtime connections
- *(store)* name the claim's reviewer and skip filters
- *(plugins)* a machine-wide Never does not quiet a project-list source
- Merge pull request #920 from ReyemTech/axl-9e6838b1
- *(store)* lock round caps per PR, not per scope
- resolve metrics project attribution in one pass

## [0.4.3](https://github.com/ReyemTech/axle/compare/v0.4.2...v0.4.3) - 2026-12-31

### Added

- *(delivery)* let an extension tick a PR checklist item
- *(delivery)* show the parent's specs on step PR checklists
- report project config sync failures
- re-checks after a clean or rejected round don't count toward review.max_rounds (axl-b9ea19a4)

### Fixed

- *(delivery)* refuse ticks for unconfigured checklist items
- *(delivery)* wake the engine after a checklist item tick
- *(hook)* trim the harness rules so the owner block keeps room
- *(ui)* separate the rose chart colour from red
- *(ui)* wrap and thin chart x labels to fit
- *(delivery)* refetch zero-count file lists and clear every false zero
- *(delivery)* keep per-file line counts from the PR files list
- close plan auto approval gaps
- use config snapshot commit sha
- *(ui)* keep chart line end labels apart
- *(ui)* keep bulk backlog titles out of the station column
- give each finding thread one review round, and no cap card when a re-check is still due (axl-b9ea19a4)
- trust verdict markers only from Axle's or the PR author's replies (axl-b9ea19a4)
- renew the webhook delivery lease while a delivery runs

### Other

- *(ui)* bound the metrics reads and batch the bulk start preview
- Merge pull request #907 from ReyemTech/axl-2a072d89
- *(ui)* read the engine page's merge guards and rule owners in one read each

## [0.4.2](https://github.com/ReyemTech/axle/compare/v0.4.1...v0.4.2) - 2026-12-30

### Added

- *(check)* record local PR review outcomes
- configurable extra items in the PR verification checklist
- keep an Axle-owned verification checklist in linked PR bodies
- configure automatic merge queue admission attempts per project
- show merged-until-released time in Where feature time goes
- wake an agent about a task from the task page
- 12-week sparklines for the Merged PRs and Feature cycle time tiles
- force-wake an agent about a task from the operator API
- reprioritize a project's backlog through an approved order plan
- start or plan several backlog tasks from the operator API
- start or plan several backlog tasks at once
- check every plan for auto-approval and count own-project agent tasks

### Fixed

- read unknown task event kinds instead of failing the task (axl-cad70b9f)
- offer plan tasks to sessions at their build or subagent cap in autonomy pickup (axl-a4fa33d3)
- metrics chart end labels, duration ticks, integer count ticks and distinct chore colour
- treat dot directories as directories in plan auto-approval path gates
- keep dotted directory declarations high when a high glob names their inside
- decide plan auto-approval schema and settings gates on declared paths only
- fold the check --review rule into the local review instruction
- *(check)* ignore dirty local review outcomes
- isolate PR review data per checked task
- reset a reset_on_push tick made after the last render when the head moves
- read the PR body with the read credential
- retry an oversized PR body instead of marking the checklist current
- re-render the checklist on a return to an earlier head and read threads in full
- preserve GitHub not found merge refusals
- include the queue attempt setting in the registry length
- surface sanitized queue refusals and escalate definitive errors immediately
- reclaim only matching legacy admission failures under the send lease
- *(store)* ack a folded agent's own mail without the task-mail watermark
- worktree cleanup preview keeps a branch checked out elsewhere
- keep a branch another worktree is rebasing or bisecting
- worktree cleanup removes every PR worktree of a task, not only the recorded one
- keep the task page's Wake panel from inheriting the live region's hx-select
- retry an alert webhook whose alert cannot be re-read
- skip a malformed security alert instead of aborting the reconcile pass
- serialize a forced wake's cooldown and never queue a paused one
- apply an approved order idempotently from a recorded target
- apply an approved order on completion when the approval did not
- keep a reprioritize Queue order in priority order and settle too-few requests
- refuse retries of one-shot manual engine sends and show why
- remove redundant SQL concat macros
- make owner merge run enqueue atomic
- enqueue owner merges durably
- keep the bulk form on an empty backlog for rows a refresh brings
- start a selected parent after a child that lifted it
- hold the backlog return link to its path
- keep backlog selections across live refreshes
- add no auto-merged label for an unconfirmed request at label time
- keep the auto-merged mark confirmed when the audit stays open
- label auto-merged PRs only once GitHub merged or queued them

### Other

- Merge pull request #900 from ReyemTech/axl-5a2e58fd
- Merge pull request #873 from ReyemTech/fix/axl-86de9fe7-owner-merge
- Merge pull request #899 from ReyemTech/axl-cad70b9f
- batch stack reads and run one top-bar computation at a time (axl-5a2e58fd)
- Merge pull request #885 from ReyemTech/feat/axl-830f21e3-check-review
- set order on plan_auto gate test inputs
- drop a needless borrow in the checklist handler
- format the PR checklist rule
- expect the live-task indexes in the tasks rebuild check
- *(store)* bound task-mail inbox reads by a per-agent watermark for closed tasks
- load the task page's wake target only when Wake is opened
- format the alert skip
- format the idempotent order apply
- format the reprioritize changes
- regenerate the MCP tool catalog
- Merge pull request #870 from ReyemTech/feat/axl-fa254aa6-bulk-backlog-ui
- format the plan auto-approval tests

## [0.4.1](https://github.com/ReyemTech/axle/compare/v0.4.0...v0.4.1) - 2026-12-30

### Added

- merge a ready stack from Needs you and the operator API
- opt-in auto-switch to an account with headroom at a fresh launch
- several subscription accounts per harness with axl account and --account
- Needs you cards and Shipping tags for stuck delivery
- let the holder correct an approved spec on a claimed task
- *(bridge)* poll the server on resume from sleep and every 5 minutes
- group usage by feature and show the unattributed total
- attribute usage records to the task named by their branch or worktree
- *(wake)* hold wakes for a sleeping session for up to a day
- complete parent tasks from verified child checks
- harden delivery and task retries
- cap agent task nesting
- bound PR follow-up automation
- let agents forget knowledge, guard re-adds, refuse peer-framed text
- add the axl reviewer worker for local review jobs
- add operator task dispatch API
- persist operator dispatch idempotency
- queue local review jobs and accept receipts over /v1/review-jobs
- add axl worktree cleanup preview and run with verified branch deletion
- add axl worktree add with .worktreeinclude and shared dirs
- show velocity, feature flow, WIP, merge queue and releases on metrics, in colour
- store velocity and feature-flow metrics data
- create tasks from security alerts

### Fixed

- take over an abandoned merge reservation only as it was read
- send an owner merge only for the request it was decided for
- reserve a merge request's id before writing its marks
- answer a merge retry with the PRs the request accepted
- let the owner's merge request pass a per-PR pause when sending
- acknowledge a merge retry only when the bottom PR carries its request
- write a merge request's marks bottom last and reuse the Needs you reads
- write each limits reading through a temp file of its own
- never auto-switch to a signed-out account
- leave the Codex account for the bridge on later hooks too
- note a PR closed again at a new head
- report each named account's limits under its own account ref
- judge no-release eligibility by a task's own stage and retry a failed closed-PR note
- add Axle's cargo cache dir to Codex's sandbox writable_roots on install
- route plan tasks past the build cap under work.max_parallel_plans
- drop a pending spec change when the task changes holder
- follow approved spec changes in the board's spec waits
- show the proposed spec wording before approval
- refuse a completion when the approved specs change mid-write
- check the spec change holder before reading the task history
- keep the spec change instruction within the hook budget
- refresh the Codex task hint from each turn's folder
- *(wake)* count a kept-behind trigger toward an offline wake's hold
- reuse scope bind in child check query
- enforce child-first completion branch IDs
- explicitly scope child check lookup
- exempt idle coordinator parents from the build cap
- fence follow-up rounds against reclaimed budget slots
- count the task nesting key in the settings catalogue
- reclaim orphaned follow-up budget slots and fix nesting checks
- close delivery hardening review gaps
- preserve lease guards through rebase
- map task nesting limit errors
- guard review transitions by lease epoch
- settle overlapping operator dispatches and the new table's catalogues
- check the knowledge re-add guard in the post's own transaction
- post a reviewer receipt only for a recognised review
- address operator dispatch review findings
- keep each reviewer process's worktree its own
- remove a reviewer worktree stopped mid-setup
- read local review receipts for every stack member and auto-merge candidate
- harden operator dispatch retries and target checks
- atomically start and assign operator dispatch
- keep a managed worktree whose task records another workspace on this host
- include workspace-only branch claims in cleanup evidence and judge copies in ignored directories per file
- make Filter this page work on the backlog
- count every feature in the steps table and drop a lazy then
- refuse symlinked parents before creating shared-dir links
- keep the codex app-server's log off the terminal
- leave a merge's size unknown when its file list was never read
- rebuild review and delivering stretches the history does not name
- renew a held autonomy wake's reservation while its bridge validates it
- keep a late-reported wake answered when the session claimed after its expiry
- confirm deferred and late-reported wakes before counting them unanswered
- count only confirmed wakes as unanswered and retry held wakes after the task gap
- reconcile missed security alert closures
- scope security alert identities to rules
- register security alert permissions

### Other

- check one card's no-releases tag against its own project only
- Merge pull request #858 from ReyemTech/feat/axl-3a186ef3-spec-change
- count the new plan cap setting in the settings key tests
- Merge pull request #847 from ReyemTech/fix/axl-8b942a7f-spec-correction
- Merge pull request #848 from ReyemTech/feat/axl-78583a12-reviewer-worker
- Merge pull request #846 from ReyemTech/feat/axl-78583a12-review-receipts
- Merge pull request #844 from ReyemTech/feat/axl-17602e42-worktree-cleanup
- refresh help, man pages and install fixtures for axl worktree
- Merge pull request #832 from ReyemTech/fix/axl-b50f79ca-security-alert
- expect security alert permissions in the manifest and read lists

## [0.4.0](https://github.com/ReyemTech/axle/compare/v0.3.8...v0.4.0) - 2026-12-28

### Added

- auto-approve low-risk plans after a short veto window
- add structured needs-you answers
- ci_failed trigger rules for a red default branch
- work.triggers and the signed task hook
- *(check)* show spec waits and run checks after push
- *(check)* record checks by repository task
- let a plan-only task be planned past its blocked-by
- axl doctor checks harness sign-in, gh, disk, repo tools and CLI versions

### Fixed

- fence automatic approvals against config-file setting changes
- refuse an automatic approval when settings changed since the gate read
- treat any settings wording as manual and box the approval outcome
- keep plan approval reasons and settle the stacked counts
- count every new setting after stacking on #819
- keep planner instructions within the session-start budget
- release a stale busy turn after 15 quiet minutes of its own reports
- restore structured needs-you CI updates
- retain questions on no-progress cards
- validate combined question answer body
- keep question revisions unique across unblock
- replay wakes from the gap after a wake stream reconnects
- account for merged trigger setting in registry
- repair needs-you question regressions
- keep human answers visible after autonomy stops
- resolve needs-you CI checks
- address needs-you CI compile failures
- guard needs-you question updates
- guard the automatic ci_failed cancel and read the aggregate status
- box the not-routed judge and budget its project-page read
- call a head with more than a page of check suites pending
- wait for every check suite before calling a head green
- read every page of check runs before calling a head green
- say why a queued task's sessions were skipped
- *(usage)* persist reset continuation state
- don't count plans being drafted toward the claim cap
- enforce the trigger hourly cap in the task insert
- keep a capped task hook delivery retryable
- hold concurrent trigger events to the hourly cap
- keep a failed task hook delivery retryable
- *(usage)* use postgres scope id accessor
- *(usage)* cover limit continuation CI regressions
- *(usage)* harden reset continuation delivery
- resume sessions after usage limit resets
- preserve hard empty-test failures in reports
- identify empty nextest runs by exit code
- preserve nextest no-tests options
- fail cargo specs with no matched tests
- require axl 0.2.16 or newer (findings routes removed)
- lease only running webhook deliveries and never prune queued ones
- *(check)* match launcher command exactly
- *(check)* validate detached process before cancellation
- *(check)* match nested project PR repositories
- *(ui)* collapse check actor label conditions
- *(ui)* label sessionless check actors
- *(ui)* use eager open PR head option
- *(ui)* prefetch spec waits for live cards
- *(ui)* keep historical head display without stale wait
- *(ui)* batch spec waits and scope them to open PRs
- *(ui)* batch PR reads for spec waits
- *(check)* scope failure reasons to spec file
- *(check)* preserve task id prefix for branch routing
- *(check)* resolve CI and review findings
- *(check)* bind reports to enrolled machine route
- *(check)* detect pushes by remote branch ref
- *(check)* recognize suffixed task branches
- fail on a missing Claude Code or Codex CLI and warn on an unreadable version
- measure the current folder's disk when the target dir is relative
- offer queued and autonomy work to a session below its build cap
- *(postgres)* scope findings settings cleanup under RLS

### Other

- Merge pull request #828 from ReyemTech/plan/axl-d1335396-auto-approve
- count the auto-approve setting keys after restacking
- plan auto-approve settings slice (GREEN not run)
- match needs-you tests to version-based question revisions
- Merge pull request #825 from ReyemTech/feat/axl-5eb2eeba-ci-failed
- Merge pull request #823 from ReyemTech/feat/axl-7c2cb729-task-hook
- Merge pull request #820 from ReyemTech/fix/axl-00b130a0-window-usage
- *(usage)* update scope inventories and golden order
- answer forge webhooks at once and work them in a job
- *(ui)* bundle stage column render inputs
- *(ui)* reuse board spec settings read
- *(check)* batch task PR routing reads
- *(check)* place PID test module after functions
- fold buffered webhook health by time, not arrival order
- write the webhook health drained requests counted after the last flush
- keep the newest webhook health times whatever order batches land in
- serialize webhook health flushes and cap new buckets too
- flush a replica's webhook health before the owner views read it
- keep the forge webhook's limit and health counts off the database
- evaluate the RLS scope check once per statement
- Merge pull request #809 from ReyemTech/fix/axl-675dfc1b-build-cap
- Merge pull request #807 from ReyemTech/perf/axl-d9a3d54a-warm-topbar
- Merge pull request #805 from ReyemTech/fix/axl-b3326516-remove-finding-names
- say repo_tracked compares paths only, as qualifying_repos does
- make the forge webhook's delivery reads cheaper
- keep the UI top-bar snapshot warm between pages
- [**breaking**] remove legacy finding compatibility

## [0.3.8](https://github.com/ReyemTech/axle/compare/v0.3.7...v0.3.8) - 2026-12-28

### Added

- add device-scoped direct chats to the operator API
- read the wake-up pause state from the Operator API
- park tasks agents keep releasing without work
- *(sources)* open a PR that bumps a config-file source's rev when its ref moves

### Fixed

- page the task thread back to the oldest release for a human reset
- *(sources)* page through open PRs when looking for a bump PR
- *(sources)* show a config source's update PR on every replica
- *(sources)* key bump PRs by file, check the entry still follows the ref, retry cleanup

### Other

- Merge pull request #794 from ReyemTech/feat/axl-23e3b2a8-config-sources
- publish the axle-runner image for k8s fleet nodes

## [0.3.7](https://github.com/ReyemTech/axle/compare/v0.3.6...v0.3.7) - 2026-12-27

### Added

- *(fleet)* ask to bind an API key, not to sign in, for k8s nodes
- *(node)* k8s executor, one locked-down pod per run
- *(skills)* record each served skill's digest per session
- *(hook)* leave MCP-served skills out of the SessionStart text
- *(fleet)* audit credential and binding changes
- *(fleet)* add sealed credential vault
- plugin asks on Codex and OpenCode, and offer to switch off a plugin a project disables
- skills and auto-installed plugins on fleet runs
- *(skills)* ask to update installed plugins and list plugin installs by machine
- *(config)* sync each project's .axle/config.toml from its repo
- *(skills)* ask the user to install an expected plugin

### Fixed

- *(sources)* refuse approving an update card made for a ref the source no longer follows
- *(sources)* supersede an old ref's cards only after the re-add succeeds
- *(sources)* poll a re-add with its new settings and supersede cards of an old ref
- *(sources)* keep the poll's seen head on a re-add with a new ref or path
- *(sources)* guard refresh saves, poll re-adds, succeed on gone, split at_head
- *(chat)* tell agents to answer the human with send_message
- *(sources)* return 409 when a refresh races another change
- *(wake)* reset the unanswered count when a session claims after its reservation expired
- *(wake)* count only plain task wakes as unanswered, not steers
- *(wake)* stop routing to sessions that leave task wakes unanswered, and log why each session was skipped
- *(sources)* send refresh of an auto source through the poll's rules
- *(fleet)* offer no vault key to a run when the server cannot open it
- *(fleet)* count vault keys only with AXL_SECRET_KEY and skip the subscription gate on them
- *(fleet)* show an API key chip for a vault-backed harness on the node card
- *(fleet)* count vault-backed harnesses as ready outside the claim
- list every workspace source entry and say when a file copy is shadowed
- *(fleet)* let vault-backed harnesses claim runs and mask credential file lines
- *(fleet)* include credentials in scope purge
- *(fleet)* update credential scope test inventories
- *(fleet)* account for credential tables in archive checks
- *(fleet)* satisfy binding lint check
- *(fleet)* retain provider when rotating credentials
- *(node)* name the credential env tuple for clippy's type_complexity
- *(fleet)* make credential delivery safe and deterministic
- pin OpenCode installs only to a complete semantic version
- guard plugin specs against non-ASCII, skip disabled Codex plugins, validate reported names
- file disables on store-source rows; config-file sources in axl sources list
- record every review wake outcome and open the review follow-up when the grace ends
- wait for cold skill reads before returning a run's bundle
- tighten fleet bundle fallback and skill writing
- *(skills)* pin plugin updates to the approved commit and compare external plugins with their entry commit
- *(skills)* ask to update only to a newer version and keep install and update answers apart
- a personal UI source no longer hides a config-file source; list file sources on Agent context
- a source scoped to another project no longer hides a config-file source
- *(config)* make an early-claimed project sync reclaimable after its lease
- *(config)* refuse unreadable config files and re-read projects on the current interval
- *(skills)* pin plugin installs to the approved commit and answer by id

### Other

- *(sources)* reuse source file bytes by blob SHA across commits
- Merge pull request #783 from ReyemTech/feat/axl-e0d0e2cc
- cargo fmt
- Merge pull request #776 from ReyemTech/feat/axl-8f80d537-plugin-updates
- Merge pull request #769 from ReyemTech/feat/axl-1b5ad39b-project-repo-sync

## [0.3.6](https://github.com/ReyemTech/axle/compare/v0.3.5...v0.3.6) - 2026-12-25

### Added

- *(node)* recipe and Docker executors for axl node
- *(skills)* official marketplace as a default source and registry skill-source entries
- *(skills)* sync instructions, skills and sources from config repos
- *(skills)* serve skills with the MCP Skills extension on /mcp and the bridge
- *(cli)* axl sources disable and enable for one project
- *(sources)* plugin contents card and installed plugin reports
- *(ui)* skills, sources and pending source diffs on Agent context
- *(mcp)* skill_get, the skill list in whoami and per-project source disables
- *(sources)* poll sources for updates with review diffs and auto-update for trusted owners
- *(sizing)* sort by priority before fit
- *(api)* task size and capability profile on HTTP and MCP
- *(cli)* axl sources add, list, refresh, remove, validate
- *(config)* open pull requests from settings
- add agent source subscriptions
- *(serve)* configurable worker threads and pool min/idle
- *(fleet)* auto dispatch through autonomy with FleetPolicy limits
- gate delivery on expected PR count

### Fixed

- *(node)* identify a leftover create script by its start time, not its argv
- *(node)* journal the create script's group and target, mark recipe runs finished only when reported
- *(registry)* find an approved skill-source entry in any registry read
- *(settings)* ignore a registry.official_repo that is not a GitHub owner/repo
- *(registry)* resolve a skill-source kill switch from the approved entry
- *(sources)* an unapproved source never goes live through an automatic update
- *(skills)* refuse a skill-source over a subscription that follows its ref
- apply applies_to before deduplicating config-file sources
- *(skills)* fill the source fields main added for file sources
- *(skills)* quote skill names in SKILL.md frontmatter
- *(sources)* ask for installs on add and refresh by the source's mode
- *(sources)* scope plugin install replacement to covered sources
- *(ui)* drop a stale behind count once a poll sees another head
- fence in-flight source polls on the policy they read
- *(ui)* refuse an unknown policy on the source pin action
- *(skills)* key cached source reads by their pinned-only mode
- *(skills)* serve skills from the cache only, retry partial reads, refuse unpinned entries
- *(sources)* hold updates when a source repo's history was rewritten or re-created
- *(bridge)* record a reconcile notice as sent when it is delivered
- *(sources)* guard every poll write on the served commit, poll apart from the bootstrap, review new skill names
- *(sources)* refresh keeps review sources at their commit
- *(config)* remove unused preview value
- *(config)* remove unused preview input
- *(config)* remove unused confirm value
- *(config)* address settings PR CI findings
- read open pending changes once for config and source install cards
- clear clippy on agent sources
- re-stamp the sources migration after main's latest
- address agent source review findings
- *(fleet)* read node slot quota readings; honour task eligibility in auto dispatch
- *(store)* lock the task row before checking live runs in a reservation
- *(fleet)* hold autonomous runs at claim on a node at the subscription limit
- *(fleet)* refuse session reservations for run-held tasks and cap auto queue at node capacity
- scope expected-prs edit guard subqueries by bound scope
- register blocked_clean_note as a built-in rule and update fixtures
- make blocked-clean review decisions fresh
- only treat PR links as open pull requests
- reject block with newly linked pull request
- guard descendant waits on block updates
- prevent blocking active task work
- remove unused delivery lookup helper
- build expected-prs on current main
- reject late expected PR declarations
- set expected PR count for registry tasks

### Other

- cargo fmt
- Merge pull request #761 from ReyemTech/feat/axl-a9911a62-mcp-skills
- Merge pull request #762 from ReyemTech/feat/axl-7909ef40-sources-disable-cli
- Merge pull request #755 from ReyemTech/feat/axl-aea9b5b7-plugin-installs
- share the installed-plugin report type with the hook
- pin component-wise project folder match for plugin reports
- count skill_get in the builder and whoami budgets
- pin skill_get errors, escaped descriptions and the composite FK count
- Merge pull request #753 from ReyemTech/feat/axl-45768252-source-updates
- *(autonomy)* pick order puts priority before fit
- *(config)* preserve valid inline setting
- satisfy clippy 1.101 lints
- Merge pull request #749 from ReyemTech/feat/axl-6d375b57-sources
- Merge pull request #747 from ReyemTech/feat/axl-cb98501f-server-concurrency
- Merge pull request #742 from ReyemTech/feat/axl-662d49b4-fleet-auto-dispatch
- Merge pull request #740 from ReyemTech/feat/axl-6aaa8ce7-expected-prs
- *(store)* drive pending inbox messages from the agent's cursors and tasks
- *(store)* hot-path indexes and finer store-query buckets
- batch PostgreSQL delivery row lookups

## [0.3.5](https://github.com/ReyemTech/axle/compare/v0.3.4...v0.3.5) - 2026-12-24

### Added

- fleet run placement by node and labels
- *(api)* operator event stream with resume
- *(api)* operator routes and OpenAPI spec
- *(auth)* operator tokens, phone pairing and device list
- run_context MCP tool
- backfill pending wakes into effects queue
- schedule config sync through effects queue
- axl node daemon
- mirror task source effects into shared queue
- add durable effects queue operations

### Fixed

- *(auth)* refuse a request for a scope the server does not serve
- *(fleet)* lines editor for labels; placement-aware follow-up routing
- a retried fleet run keeps an empty selector
- *(install)* keep the recorded axl when a refresh cannot plan a harness
- *(install)* keep the recorded axl when a repoint cannot plan a harness
- *(install)* repoint env-located harnesses in their recorded dirs
- *(api)* refresh project keys in the operator stream after adoption
- *(api)* keep the event stream's ids from going down
- *(api)* give the reset event the newest id
- *(api)* recheck the token before each replayed event
- *(install)* send every failed plan of a repoint to install --refresh
- *(install)* repoint an asked harness's recorded dirs and retry after a failure
- *(api)* check a request reply's version in its insert
- *(api)* refuse a stale request reply
- *(install)* send a failed repoint to install --refresh
- *(install)* keep the remote-control step for --codex-launcher
- *(install)* a partial install repoints every recorded harness
- *(migrations)* re-stamp the operator token migrations after the effects queue
- *(archive)* carry the operator token role
- renew task leases from active worktrees
- *(mcp)* offer the run's branch only once a PR shows it was pushed
- *(mcp)* frame node-authored run event details
- *(hook)* keep the recorded axl path through the automatic refresh
- satisfy wake queue scope lint
- make scoped queue joins explicit
- refresh harness configs only from the installed axl
- route a started backlog task to the session that parked it
- satisfy effect queue tests
- address effects queue review findings
- address remaining effects queue CI failures
- address effects queue test failures
- lock the node, bound run output, observe harness exit
- satisfy clippy for effects queue
- resolve pending wake compile errors
- own effects retry command id
- use pending wake fields in wake gate
- audit effect retries transactionally
- associate deferred wakes with queued effects
- preserve sink reapproval through lease expiry
- dead-letter expired effects at attempt limit
- handle periodic config sync retries
- compute effect retry action before row mapping
- render effects grant approval purpose

### Other

- Merge pull request #733 from ReyemTech/feat/axl-cb2afce2-fleet-placement
- Merge pull request #739 from ReyemTech/fix/axl-efb5be04-scope-not-served
- Merge pull request #734 from ReyemTech/feat/axl-0ce4e5d9-operator-routes
- Merge pull request #729 from ReyemTech/feat/axl-31f50f57-operator-tokens
- count the two fleet placement keys
- rustfmt
- Merge pull request #725 from ReyemTech/feat/axl-5fa96474-effects-queue
- schedule pending wakes in shared effects queue
- schedule pending wakes in shared effects queue
- schedule event sinks in shared effects queue
- schedule engine sends in shared effects queue
- schedule review jobs in shared effects queue
- schedule task source effects in shared queue
- describe effects owner grant
- list effects command in grouped help

## [0.3.4](https://github.com/ReyemTech/axle/compare/v0.3.3...v0.3.4) - 2026-12-23

### Added

- centralize wake admission and explanations
- *(registry)* outbound event webhooks

### Fixed

- keep wake engine tests and not_routed notes consistent
- combine held wake branches
- preserve held wake retry intent
- recheck wake gates for autonomy candidates
- *(security)* frame Axle's own notes as Axle's, not the owner's
- count a refused read as missing for the matching write capability
- keep a partial token check's error on the status lane
- keep a refused or unfinished token probe unconfirmed
- judge GitHub permissions with one capability check per credential kind
- *(security)* name the editor of an imported task's text
- *(security)* one framing path for untrusted text
- *(registry)* enforce the event sink's approval cutoff in delivery
- *(registry)* ignore superseded stopped approvals in Needs you
- *(registry)* bound each event-sink call by the sink's lease
- default the task source repository and show form errors inline
- check issue write access by credential kind and report the real failure

### Other

- Merge pull request #721 from ReyemTech/fix/axl-0cab429a-capability
- route wake admission through shared decisions
- add pure wake admission policy
- why Axle, seven use cases and when not to use it
- *(site)* Starlight docs site generated from docs/

## [0.3.3](https://github.com/ReyemTech/axle/compare/v0.3.2...v0.3.3) - 2026-12-22

### Added

- *(registry)* remote fact providers and remote action handlers
- support owner-gated repo-local risk presets
- *(ui)* show a live repo-local rule's text in its pending change
- *(registry)* let repo-local rules go live through the reviewed config
- poll registry remote task feeds
- *(config)* bind the workspace config repo and sync its default branch
- *(engine)* declarative registry rules and repo-local rules
- *(ui)* render approved registry links on tasks
- *(mcp)* proxy approved extension MCP tools
- *(registry)* review and apply checksum-pinned project packs
- *(ui)* Needs you cards for pending config changes and refused config files
- *(ui)* fleet page, run page and Run on fleet
- *(registry)* add approvals and registry UI controls
- *(ui)* setting sources, locks, config errors and pending changes
- *(fleet)* dispatch follow-ups as fleet runs automatically
- *(fleet)* run queue and node server
- *(config)* validate config files on server
- *(registry)* axl registry add|list|refresh|disable|remove with the egress guard
- *(settings)* workspace and repo config layers with locks

### Fixed

- *(registry)* judge remote actions by status, skip ambiguous fact providers, man pages
- refuse preset path files during sync
- preserve local preset detection markers
- reject malformed local preset markers
- show local preset approval in settings
- reject excess local presets before fetch
- *(ui)* label a pending rule's sides as last approved and proposed
- *(tasks)* namespace feed item identities
- continue remote feed reconciliation after errors
- run remote feeds without GitHub
- *(engine)* registry rules need and are held to their action's permission; managed labels are not added
- *(ui)* fall back to registry link names
- *(config)* keep the sync time on a failed read so the next pass retries
- *(config)* thread the sync fence through Registry 7's snapshot writes
- *(config)* validate axle-registry.toml without storing a second snapshot
- *(config)* fence the snapshot write with the sync lease
- *(config)* fence config syncs with a lease token
- *(config)* run one config sync at a time per binding
- *(config)* sync every scope, apply only the branch head, refuse a stale bind
- *(engine)* registry rule sends keyed by checksum; a retried note is not doubled
- *(engine)* a retried registry comment checks for an earlier copy
- *(engine)* key a registry rule's send by its registry
- *(engine)* key a registry rule's send by its checksum too
- *(engine)* refuse fact conditions until registry facts are observed
- *(engine)* registry rules read no file fields from a cut-short list
- *(engine)* add registry-rule labels as plain labels
- *(registry)* refuse a registry review when the live layers changed
- *(store)* clear the cached config layers after a registry review
- *(registry)* disable an extension its registry no longer lists
- *(registry)* keep a subscription another config layer declares
- *(mcp)* list proxied tools for the project a call resolves to
- *(registry)* keep an mcp-tool's tool pin on state-only approval writes
- *(registry)* recheck inherited pack values and load presets only where needed
- *(registry)* commit settings packs and their history atomically
- *(ui)* normalize registry review token line endings
- *(ui)* no node code before axl node ships; poll a run page until its outcome
- *(registry)* bind config approval to the reviewed entries
- *(registry)* make #695 build and pass tests
- *(registry)* apply reviewed config changes atomically
- *(ui)* order approval snapshots after the one they replace; keep decisions out of section saves
- *(fleet)* require the owner's push when a PR's fork status is unknown
- *(fleet)* keep subtask rounds off the fleet and gate node eligibility on version
- *(fleet)* no lease revival, no GitHub token for an ended run
- *(fleet)* retry run settlement from the scheduler
- *(fleet)* keep a follow-up's block, prune per scope, store the log tail
- *(config)* validate repo files before project registration
- *(config)* resolve a project file's project from the folder holding .axle
- *(config)* send project context and honour AXL_SERVER_URL in config validate
- *(registry)* refuse a refresh whose revision an add changed meanwhile
- *(registry)* serialize state changes with registry reads on Postgres
- *(registry)* publish a registry read in one guarded transaction
- *(registry)* checksum history, a recorded revision, pinned host and race-safe reads
- *(registry)* change state without touching the commit
- *(registry)* keep the kill switch across a refresh and kind fields in entries
- *(wake)* a claimed parent does not make its creator busy for its own steps
- *(wake)* order release and unblock as the store orders events
- *(wake)* route an unblocked step to the session that created it
- *(settings)* give an applied config snapshot one race winner
- *(settings)* check schedule job references in config files
- *(ui)* keep acceptance specs inside plan cards
- *(settings)* apply a held-back workspace file once its binding is trusted
- *(settings)* write config snapshots and their pending changes atomically

### Other

- *(registry)* satisfy clippy in the registry handler and fact cache
- Merge pull request #704 from ReyemTech/feat/axl-d79be983-registry-rules
- rustfmt
- *(registry)* limit link lookups to approved registries
- *(registry)* drop the CRLF rewrite the hex review token makes moot
- Merge pull request #695 from ReyemTech/feat/axl-48819abb-registry-ui
- Merge pull request #696 from ReyemTech/feat/axl-96c580ce-settings-sources
- Merge pull request #689 from ReyemTech/feat/axl-19a1fdea-registry-sync
- *(wake)* read the latest unblock only when a session could be excluded

## [0.3.2](https://github.com/ReyemTech/axle/compare/v0.3.1...v0.3.2) - 2026-12-21

### Added

- open a follow-up when the merge queue fails a PR's checks
- configure issue closure on standing jobs
- close cancelled standing job issues
- *(ui)* list each standing job's schedules on the jobs page
- recurring schedules can belong to a standing job
- leader ticker creates recurring tasks through the external_refs ledger
- *(ui)* Standing jobs page, job chip on tasks, "handles" on Agents
- route imported issues to a task source's standing job, add the 'any' trigger

### Fixed

- let the store judge PR-less parents in the released sweep
- sweep tasks whose final stage is In PR
- complete live tasks whose delivery finished
- *(wake)* announce requested plans
- keep the merge-queue failure facts with the follow-up round
- record the merge-queue removal with its follow-up round
- note failed-checks merge-queue removals at the PR head
- scope standing job cancellation lookups
- use task eligibility schema columns
- read close_issue_on_cancel for pinned standing jobs
- satisfy clippy for eligibility edit history
- expose task eligibility clearing in MCP catalog
- clear a herdr pane whose only work is background subagents
- check schedule job names before saving any setting in the section
- read the stored engine pass before saying Off
- scheduled tasks carry no standing job until a schedule names one
- keep this process's budgets when its engine is stale; stale chip via ui::chip
- if_open skip waits while the last run is open, then catches up once
- skip decision reads the cancel time, not updated_at
- *(ui)* keep a refused save's agent; folded jobs count for handles
- *(store)* save a standing job and its sources in one write
- judge this process's engine by the same freshness rule
- Health says whether any engine runs in the deployment, and where
- judge the leader's pass against the configured reconcile interval
- Health shows the leader's engine, not this process's
- bound the 'any' reconcile to 7 days and import what it read at the page cap
- offer every-new-issue intake in the source form, cut the cutoff to the second

### Other

- skip released-sweep candidates below the project's last stage
- Merge pull request #674 from ReyemTech/fix/axl-b9235768-standing-triage
- Merge pull request #672 from ReyemTech/fix/axl-de237cbb-leader-engine-health
- Merge pull request #667 from ReyemTech/feat/axl-6c166716-schedule-ticker

## [0.3.1](https://github.com/ReyemTech/axle/compare/v0.3.0...v0.3.1) - 2026-12-21

### Added

- schedule form editor with presets, advanced cron and a next-run preview

### Fixed

- show the next run without today's UTC offset
- deduplicate delivery merge hunk ranges

### Other

- correct merge queue regression expectations

## [0.3.0](https://github.com/ReyemTech/axle/compare/v0.2.16...v0.3.0) - 2026-12-20

### Added

- [**breaking**] the server half answers as axl-server
- zoomable timeline chart over the task's spans table
- ship axl-server and a thin axl in the Docker image
- backfill task timeline spans from existing history
- task timeline read API and Timeline panel
- add bounded forge registry reads
- add registry persistence plumbing

### Fixed

- agents never enqueue or merge pull requests
- keep timeline chart focus across a live refresh
- force the cargo install in the axl-server hint
- replay parents, plans and legacy claims as the writers record them
- keep other projects' subtasks out of a session's timeline rollup
- enforce cached response bounds
- align registry CI fixtures
- bound registry responses and decisions
- align registry store CI checks
- persist registry writes and purge children first
- use scoped SQLite connections for registry writes
- remove stale rebase markers
- align dequeued wake with auto-merge requeue

### Other

- Merge pull request #653 from ReyemTech/feat/axl-4d64648d-client-server-split
- split axle-mcp into client and server halves
- Merge pull request #645 from ReyemTech/axl-660ff27e
- collapse cached 304 conditional

## [0.2.16](https://github.com/ReyemTech/axle/compare/v0.2.15...v0.2.16) - 2026-12-20

### Added

- knowledge — rename findings and add project docs
- task backlog with plan-only claims and Start
- label pull requests that auto-merge merges or the queue drops
- *(autonomy)* nudge silent task turns
- follow-up tasks are created without a new-task wake
- chat view for conversations with agents
- *(usage)* warn agents at budget thresholds
- task_spans table and span writers for the task timeline
- *(bridge)* deliver urgent inbox notices
- warn or refuse task_claim next over the subscription limit; stagger new-task wakes by headroom
- *(store)* standing_jobs table and store methods
- say on the routed event when subscription headroom picked the session
- route plain wakes by subscription headroom through a shared capacity module
- work.schedules setting with presets or 5-field cron and a pure due_slot

### Fixed

- find a doc by its exact name, and name the old server's tool in the hook pointer
- *(findings)* cap implicit path context
- rank a shared backlog task within the section it was ranked in
- backlog tasks are live, Start skips plan-only subtrees, and the Backlog page keeps started epics and spanned tasks
- refuse work requests under a backlog or plan-only parent
- nothing starts under a task being planned only; lock backlog moves on Postgres
- guard the backlog invariant in the store and park subtasks of plan-only tasks
- a head's own review round overrides a carried review
- auto-merge re-queues a PR after a rebase-only push
- keep the auto-merged label through same-pass and pending merges
- update purge order length after rebase
- finish reminder scoped catalog updates
- complete turn reminder CI coverage
- scope turn reminders and busy silence controls
- *(autonomy)* resolve reminder compile errors
- resolve usage warning CI failures
- route usage warnings by session header
- fit chat to the viewport, space state marks, plain previews
- scope usage warnings to caller billing
- resolve usage warning CI errors
- refuse a re-requested review round after a newer push
- open a re-requested review round only once its post succeeds
- *(bridge)* skip mail-hook harnesses
- *(bridge)* resolve notice compilation errors
- skip the routing lock when a session has no deferred wakes
- decide the new-task stagger under the task's routing lock
- *(store)* keep standing job names unique across a folded project
- edit work.schedules as named groups instead of raw JSON
- accept cron schedules whose slots are years apart

### Other

- Merge pull request #639 from ReyemTech/axl-b804555d
- Merge pull request #638 from ReyemTech/axl-ea6cffdb
- format rebased store imports
- Merge pull request #637 from ReyemTech/axl-ad00049f

## [0.2.15](https://github.com/ReyemTech/axle/compare/v0.2.14...v0.2.15) - 2026-12-19

### Added

- match named paths against reservations in the duplicate check
- warn of possible duplicate tasks on task_create and task_request
- *(ui)* add agent context previews
- comment on the PR when it is removed from the merge queue
- show check specs on task page
- *(ui)* label a check of another head as other head
- *(ui)* show guardrail checks on the task page and per-rule counts in metrics
- *(metrics)* link fix-forwards by overlapping changed lines
- file follow-up tasks from task_complete
- *(engine)* document built-in rules in registry
- *(specs)* record spec outcomes and hold completion until they pass
- *(guardrails)* ask rules answered by the local reviewer
- record merge commit hunk ranges
- *(ui)* stale holder cards and a lost-work warning on release
- *(settings)* owner and project agent instructions at session start
- *(metrics)* distinguish linked fix-forwards
- *(ui)* add approve-once controls
- honor owner approval in auto-merge gate
- *(stalls)* release quiet holders after work.stall_release_hours
- *(guardrails)* advertise axl check and add this repo's first rule set
- *(check)* run acceptance specs from .axle/specs with strict xfail
- *(ui)* count live projects in the autonomy banner, announce it once
- *(ui)* show a banner while autonomy is off, with one-click enable
- *(delivery)* owner approval mark and the scope rule for high-risk PRs
- *(handoff)* let an agent start a session handoff for its user or a full context
- *(guardrails)* record axl check results and gate task_complete on them

### Fixed

- name only the caller's own path in a duplicate's why
- *(hook)* include startup text in Claude preview
- *(ui)* align context previews with session scope and budgets
- keep spec results in the checked event alongside the run id
- keep latest clean spec report
- use bounded queries for task specs panel
- *(metrics)* count a guardrail run once when recorded on several tasks
- keep an existing link when a follow-up matches a linked task
- place queue retry tests after helpers
- count transient queue retries independently
- *(delivery)* invalidate stale hunks on PR head change
- require matching known hunk bases
- *(engine)* keep PR hunk bases distinct
- retry transient merge queue enqueue failures
- *(store)* register delivery_merge_hunks for archive, purge and composite FKs
- *(ui)* use DataTable for engine registry
- prefer the env merge token's login over the stored read token's in review requests
- *(guard)* warn on fork pushes a follow-up is fixing
- *(engine)* correct rule metadata
- name the merge token's login in review requests and pass the task to GithubCredentials
- *(tasks)* a cancelled task frees the tasks waiting on it
- *(specs)* say xfail lets completion through and match the client filter to the server
- *(guardrails)* ignore the cancelled reviewer calls' results explicitly
- *(guardrails)* stop rules and reviewers on SIGHUP and SIGQUIT too
- *(guardrails)* key cached answers by variant and stop reviewers on interrupt
- *(guardrails)* run the claude reviewer without tools and drain its output
- *(handoff)* continue a Codex session after a pane-driver clear
- persist merge hunks on metadata retry
- *(ui)* fold a waiting follow-up into a stale holder card on hide
- *(ui)* stale holder fingerprints match on hide; share the PR read
- *(ui)* stale holder reads less and survives a hidden PR card
- *(ui)* edit a scope's own instructions layer, never the inherited text
- *(settings)* count agent.instructions in the key table after the rebase onto main
- *(ui)* keep approval actions available
- *(ui)* preserve approval withdrawal and declared paths
- *(stalls)* hiding the card does not bring an escalation back
- *(stalls)* guard the escalation on quiet time; tell the human once per change
- record owner approval in auto-merge audit
- *(metrics)* relink fix-forwards when task relations change
- *(cli)* a timed-out spec fails even when marked expect = "fail"
- *(check)* a bad spec file skips only its own specs; reject timeout 0
- *(metrics)* count a link only while it names the stored follow-up
- *(metrics)* count a fix-forward only when it is linked to the merge
- *(settings)* count delivery.approval_max_growth in KEYS after the rebase onto guardrails.enforce
- *(hook)* reserve room for session handoff
- *(delivery)* keep an approved rename's old path in the approved scope
- *(delivery)* both ends of a rename must be in the approved scope; refuse approving a cut-short file list
- *(handoff)* keep the handoff rule within the cleared session's SessionStart budget
- wire Helm findings embeddings defaults
- *(guardrails)* check the approved push head inside the completion transaction
- *(guardrails)* read the dirty tree before the rules run
- *(handoff)* keep an owner's cancel of an agent-started context handoff, and shorten the rule
- *(guardrails)* a check on uncommitted changes never passes the head; slimmer report, stricter validation

### Other

- Merge pull request #616 from ReyemTech/axl-6b7ec112
- Merge pull request #610 from ReyemTech/feat/axl-fe7f046c-checks-ui
- *(ui)* skip empty specs event reads
- Merge pull request #623 from ReyemTech/axl-85e886c7
- Merge pull request #611 from ReyemTech/feat/axl-297141aa-spec-outcomes
- Merge pull request #608 from ReyemTech/feat/axl-23c6dd89-ask-rules
- *(instructions)* ask the human before a risky action outside a PR
- *(specs)* drop a needless borrow clippy flags
- *(store)* session bundle_rev round trip on both backends; export it in archives
- Merge pull request #602 from ReyemTech/feat/axl-16913ed8-stall-release
- Merge pull request #598 from ReyemTech/feat/axl-1db6f3bf-spec-check
- Merge pull request #597 from ReyemTech/fix/axl-7bbf3d49-fixforward-links
- Merge pull request #592 from ReyemTech/feat/axl-6bfc027e-approval-scope
- Merge pull request #596 from ReyemTech/feat/axl-bbbb1e93-autonomy-notice
- Merge pull request #587 from ReyemTech/feat/axl-c05b7e76-agent-handoff
- Merge pull request #590 from ReyemTech/fix/axl-5cfc36da-embeddings-env
- Merge pull request #589 from ReyemTech/refactor/axl-93a9d3c6-stale-holder-store
- *(store)* take TASK_LOCK first in the stale-holder release
- *(store)* guarded stale-holder release, stale_holders read and stall policy seam

## [0.2.14](https://github.com/ReyemTech/axle/compare/v0.2.13...v0.2.14) - 2026-12-18

### Added

- *(cli)* axl check runs command rules from .axle/rules.toml
- *(plans)* acceptance specs on task_propose_plan, shown and approved with the plan
- *(findings)* embeddings providers and semantic search blend
- *(hook)* SessionStart findings pointer and a findings rule in the instructions
- *(findings)* whoami findings summary and GET /v1/findings/summary
- *(ui)* findings panel on the project page, task-page list, owner pin/resolve/archive

### Fixed

- *(cli)* axl check stops the running rule's process group on SIGINT or SIGTERM
- *(cli)* axl check writes the file list privately with a final newline, and fails open when it cannot
- *(cli)* axl check passes a large file list in a file, bounds rule output and kills leftovers
- *(plans)* refuse invisible characters in spec text
- *(plans)* refuse control characters in spec text
- *(findings)* keep the keyword-filtered path and task reads in a semantic search
- *(findings)* log lock failures, record the probe's error, list the job
- *(findings)* only provider failures back embeddings off
- *(findings)* embeddings survive outages, refused notes and several workers
- *(findings)* keep the pinned rule texts; whoami's summary reuses its held tasks
- *(ui)* list a task's findings from every project it spans
- *(findings)* a slow or failing summary costs only the pointer, never whoami or SessionStart

### Other

- Merge pull request #585 from ReyemTech/feat/axl-843863e5-plan-specs

## [0.2.13](https://github.com/ReyemTech/axle/compare/v0.2.12...v0.2.13) - 2026-12-18

### Added

- *(ui)* link the blocker's release on the task page's Dependencies rows
- *(findings)* finding_post and finding_list tools and /v1/findings with keyword ranking
- *(ui)* Engine Activity lists dependency notices (rule dependents)
- *(delivery)* the engine's release records the GitHub release page url
- *(store)* export findings in axl move; an imported open twin arrives superseded
- *(store)* findings board tables and store methods
- *(delivery)* auto-merge follow-up guard warns or pauses on a high follow-up rate

### Fixed

- *(findings)* resolve a note's and a task's project through moves before checking it
- *(findings)* refuse invisible characters in paths, symbols and tags; rank every held task
- refresh auto-merge request audit marks
- *(ui)* link a dependency notice's release only when the ledger kept the whole URL
- *(store)* scope pusher note eligibility queries
- *(store)* read live reservations and their tasks from one snapshot
- *(delivery)* the blocking-thread dequeue is keyed by the queue entry, so a later entry at the same head is taken out again
- *(delivery)* a blocking thread takes the PR out while a held request's audit waits on GitHub
- *(delivery)* an entry queued before the request is not its own; an unread held request stays open
- *(delivery)* a per-PR pause leaves a late entry the observer's audit could not tie to the request
- *(delivery)* the pause never takes out a late entry the held request's result vouches for
- *(delivery)* a late entry is claimed only when the held request's result says it queued the PR
- *(delivery)* a late enqueue of Axle's held async request is still audited and paused out
- *(delivery)* the observer's audit claims only the queue entry Axle's request made
- *(delivery)* the queued flag is written with the audit that closes the request
- *(delivery)* a removal after Axle queued the PR again is not its own pause dequeue
- *(delivery)* only an entry Axle's request queued is taken out, and a failed dequeue is forgotten
- *(delivery)* the pause dequeue rechecks the pause and records only a landed dequeue
- *(delivery)* the pause dequeue rechecks the queue entry live before taking it out
- *(delivery)* the pause dequeue only takes an entry made right after Axle's request
- *(delivery)* the owner-wide auto-merge pause takes Axle's own enqueues back out of the merge queue
- *(overlap)* keep the order the thread note already gave the pair
- *(overlap)* give overlap_note's same-code advice per task, in each pair's order
- *(handoff)* a driver's refusal after a new turn asks for the handoff again
- *(handoff)* stamp a reset no earlier than the idle report it follows
- *(store)* list through a retired project id, supersede twins a merge left open, escape fold-key paths
- *(store)* fold across moved projects, guard embeddings on text, fold case in Rust
- *(delivery)* the auto-merge guard forgets what it acted on when switched off
- *(delivery)* run the auto-merge guard before every rule pass
- *(handoff)* reset a saved handoff the moment its saving turn ends
- import built-in rule check
- document shadow cleanup
- drop redundant embedder shadow diffs
- guard pusher free notes against races
- *(store)* preserve sqlite parent list index plan
- *(store)* stabilize sqlite query plans after activity indexes

### Other

- Merge pull request #578 from ReyemTech/feat/axl-60d1f1e8-findings-tools
- Merge pull request #558 from ReyemTech/fix/axl-0e19542c-pusher-announcement-stack
- *(ui)* reuse the board's reservations read only while nothing was published since
- *(ui)* a full board render reads live reservations once
- *(store)* read each live reservation's task once, not once per glob
- cargo fmt
- Merge pull request #546 from ReyemTech/axl-a461f677
- Merge pull request #564 from ReyemTech/fix/axl-2b552647-shadow-diff-cleanup
- *(store)* index project activity and split attention

## [0.2.12](https://github.com/ReyemTech/axle/compare/v0.2.11...v0.2.12) - 2026-12-18

### Added

- *(install)* stack only on same-code overlaps; mention auto-restack in agent instructions
- *(delivery)* restack a stacked child PR onto its force-pushed parent automatically

### Fixed

- *(github)* ask organization permissions only of organization installations
- *(guard)* advise stacking only on same-code overlaps; paths-only overlaps work in parallel
- *(ui)* count only top-level tasks as auto-acked, unseen; ack subtasks that finish under an acked task
- *(mcp)* overlap_note advises stacking only on same-code overlaps; paths-only overlaps work in parallel
- *(install)* sync an auto-restacked branch with git pull --rebase
- *(install)* on a same-code overlap follow the note's order; only the second task stacks
- *(delivery)* read a bounded page of each commit's files; hold an unanswered auto-restack push until it can be told
- *(delivery)* a 304 keeps a credential in use; all aged out clears the expiry
- *(delivery)* look a given-up send up by its key; age out idle credentials' expiry
- *(delivery)* box the observer item futures the panic guard wraps
- *(delivery)* show the soonest read-credential expiry, named, not the last answer's
- *(delivery)* a panicking observer item still projects what it stored
- *(delivery)* record a given-up stage send once, then stay quiet
- *(delivery)* auto-restack only a child confirmed in the parent's repository; add the design and plan
- *(delivery)* log the auto-restack intent before the branch moves; bound the rebuild by the deadline
- *(delivery)* tell the owner of an auto-restack whose note was lost after the push
- *(delivery)* one auto-restack deadline across the check and the push
- *(delivery)* compare SQLite read starts at microsecond precision
- *(delivery)* order gone marks by a snapshot's read start, not its store time
- *(sizing)* read the claimable set once in recommend
- *(delivery)* serialize gone marks with the sweep; only a missing PR lookup is null
- *(delivery)* clear gone marks by sweeping against stored snapshots
- *(delivery)* mark only a missing PR gone, and order gone marks by read time
- *(delivery)* rest gone PRs and rewind the rotation on a failed store write

### Other

- Merge pull request #556 from ReyemTech/feat/axl-0e908c80-auto-restack
- *(guard)* a paths-only overlap with a known branch warns to work in parallel
- *(delivery)* format and simplify the expiry hand-off

## [0.2.11](https://github.com/ReyemTech/axle/compare/v0.2.10...v0.2.11) - 2026-12-18

### Added

- claim overlaps and the git guard report the region once branches are pushed
- region-level overlap between live task branches
- rank autonomous pickup by capability fit
- add task sizing and capability profile UI
- post review-thread replies as configured identity
- *(ui)* live relative times in the viewer's locale
- keep a supervised child's stdin open, test the supervisor, and document it
- axl serve --role all supervises a web and a worker process
- *(ui)* syntax highlighting for code blocks
- best planning model from what each harness reports
- planning runs on the best model (work.planning_model)
- *(delivery)* derive branch hunks from linked PR patches
- *(hook)* send the pushed branch's hunks with the push report
- *(store)* keep each task branch's hunks at its latest head
- *(delivery)* parse and widen a branch's changed hunks
- serve --role with web as the role name, the role in /readyz and axl status, and the Helm worker split
- add task sizing and fit service rules
- persist capability profiles and gate claims on requirements
- *(ui)* GitHub App card as a checklist, split by who can act
- *(ui)* structured editors for PR labels and custom presets
- persist task estimates and requirements
- add GitHub issue task sources

### Fixed

- keep the path warning across different merge bases and structural changes
- drop a same-file overlap only when every path was compared; the guard never drops
- *(bridge)* signal held proxies under the registry lock; kill a handed-over child that outlives the switch
- *(bridge)* signal and hand over a proxy a Codex connection still being opened holds
- keep path warnings the pushed hunks do not settle
- *(bridge)* stop the Codex proxy before an in-place switch; upgrade says sessions switch in place
- post each overlap note once across replicas; one branch held by two tasks is not an overlap
- stack command checks out the overlapping branch; a reopened PR keeps its branch compared
- stacked-branch check matches the parent PR's repository and open state
- name the overlapping branch pair, skip stacked branches, refresh lost partners
- *(ui)* distinguish settings capability link
- rank chain offers for recipient fit
- *(ui)* preserve capability notes and publish task changes
- *(ui)* remove no-op estimate option fallback
- reach a worker bound to an unspecified IPv6 address over ::1
- report a worker without an address as unreachable, and exit when the stdin watcher cannot start
- stop supervised children promptly, give the worker a port it reports, fail SQLite locks closed, and sweep only old backups
- box the leader's background work so it never overflows a test stack
- frame imported GitHub issue titles as untrusted
- ignore inactive tasks in autonomy pickup
- box planning-model futures on the leader path (stack headroom)
- *(delivery)* announce a resumed late link on the event bus
- let a newer read from the same source replace hunks at the same head
- *(bridge)* keep the own model before the switching turn starts; report the pages read
- *(delivery)* leave a late link done when In PR is the last stage
- *(delivery)* resume only on this tick's snapshot of the engine's host
- *(bridge)* a restarted bridge still switches a Codex thread back; page model/list; /v1/models checks the harness
- retry failed model reports; a claim never fails on the model lookup
- *(bridge)* deferred planning wakes carry the model; a reconnect still switches back
- *(delivery)* resume a late link only on a fresh open snapshot
- *(delivery)* recover done tasks whose linked PR is still open
- keep the later read time when the hook's hunks replace a PR's
- read push hunks within the hook's budget and isolate failures
- let the hook's hunks replace a PR's at the same head whenever read
- keep hunk parsing panic-free and skip byte and C raw strings
- require a CPU request for the web autoscaler, set worker components once, and word a non-leading status honestly
- *(ui)* Check again keeps keyboard focus across its refresh
- *(ui)* keep focus protection; only Check again's own refresh passes
- *(delivery)* handle null completion payloads
- *(ui)* a focused button no longer holds a Needs you refresh
- *(delivery)* distinguish late-link restarts from delivery completion
- guard estimate revisions on open tasks and rank the whole eligible set
- *(ui)* your presets keep their posted order after an in-place save
- *(delivery)* isolate late-link delivery cycle
- *(ui)* testing a path never writes the tiers; refused tiers clear the cover
- *(delivery)* reset late-link acknowledgment
- *(delivery)* track late-linked task PRs
- preserve task sizing in archive imports
- cover task source CI expectations
- account for task source references in CI
- queue source effects on delivery completion
- bound GitHub task source reconciliation

### Other

- shorten leader lease and pulse waits through a timing seam
- group integration tests into area binaries
- *(ui)* format sizing service builder
- Merge pull request #540 from ReyemTech/perf/axl-368d66d2-inbox
- *(store)* fast inbox for many unread messages
- Merge pull request #537 from ReyemTech/feat/axl-03b9f8d0-role-supervisor
- Merge pull request #539 from ReyemTech/fix/axl-8430dcb7-leader-stack
- Merge pull request #533 from ReyemTech/feat/axl-742a1a2e-branch-hunks
- keep the supervisor's tests last
- rustfmt the supervisor branch
- Merge pull request #536 from ReyemTech/feat/axl-03b9f8d0-process-roles
- Merge pull request #528 from ReyemTech/feat/axl-850a15bb-planning-model
- Merge pull request #527 from ReyemTech/feat/axl-f6fa7fc3-github-app-card
- rustfmt and a clippy type alias for the hunk changes
- Merge pull request #524 from ReyemTech/feat/axl-fca48849-delivery-link
- format task sizing changes

## [0.2.10](https://github.com/ReyemTech/axle/compare/v0.2.9...v0.2.10) - 2026-12-17

### Added

- define task sizing and fit contract
- *(ui)* accessible chip tooltips: focusable, aria-describedby, shown on hover and focus
- surface repeated merge queue removals in Needs you
- query repeated merge queue removals
- *(ui)* show who is fixing a PR: follow-up lines on the task page, a board chip, and a Needs-you entry for unclaimed follow-ups
- agent instructions for claiming a follow-up on another agent's PR
- *(engine)* record REST 304 read path
- *(delivery)* one pusher per PR: the owner is told and pushes are guarded while a follow-up is claimed

### Fixed

- *(delivery)* an old closed sibling snapshot counts as stale
- *(delivery)* a stale sibling snapshot cancels no ordering task
- *(delivery)* a stale snapshot proves no bottom, and defers the order
- *(delivery)* keep the whole stack in relink guidance; ignore stale ancestry
- *(delivery)* give valid relink commands and retry a refused retarget
- *(delivery)* compile stack order retarget and test the coordinator wake
- *(delivery)* clear stack order CI failures
- derive task size default for clippy
- *(delivery)* address stack order review findings
- use public task fit type exports
- *(ui)* fallback tips follow their element on scroll and resize
- *(ui)* place tips from script where CSS anchor positioning is missing, so board columns never clip them
- *(ui)* tip ids unique across replicas; tips stay open while the pointer crosses to them
- detect stack order from commit ancestry
- count repeated dequeues once each, by when they happened
- scope the repeated-dequeue join, render its card actions, budget its read
- *(store)* scope the ended follow-up rounds join on the bound scope
- *(delivery)* sweep follow-up rounds left open on merged or closed PRs
- *(delivery)* check every unlinked parent candidate, not only the newest
- *(delivery)* recheck blocked threads by id
- *(delivery)* read an unlinked stack parent again before it blocks Merge PR
- *(delivery)* Merge PR also waits for an unlinked open parent PR
- *(delivery)* recheck review threads before dequeue
- *(engine)* count null review nodes when deciding a GraphQL page is complete
- reserve SessionStart room for future rules
- leave SessionStart room for handoffs
- *(delivery)* record auto-merge's dequeue before sending it
- *(delivery)* dequeue only at the head the decision read
- *(delivery)* unresolved blocking threads keep a PR out of the merge queue
- *(delivery)* ask for a manual restack when the child holds no known parent tip
- *(delivery)* keep the carried note when the owner is already on the new parent head, and fall back to a note when no recorded parent tip matches
- *(delivery)* name the parent's previous head in a restack note, rebase from the tip the child contains
- finish projection for already restacked children
- correct restack ancestry feedback
- choose restack base from child ancestry
- route stack command to human coordinator
- *(delivery)* box the follow-up owner-line reads so the leader loop fits the stack
- *(delivery)* the branch-free note re-checks the follow-up's lease

### Other

- Merge pull request #514 from ReyemTech/fix/axl-6bfdab8d-stack-order
- Merge pull request #513 from ReyemTech/feat/axl-a6ff7cdc-accessible-tooltips
- Merge pull request #499 from ReyemTech/feat/axl-fed63fff-repeated-dequeues
- Merge pull request #498 from ReyemTech/feat/axl-3b0dd229-followup-ui

## [0.2.9](https://github.com/ReyemTech/axle/compare/v0.2.8...v0.2.9) - 2026-12-16

### Added

- *(ui)* manual rank within a priority level; Queue view with drag and keyboard reordering (vendored SortableJS)
- reconcile Axle-managed PR labels
- AXL_GITHUB_WEBHOOK_URL (Helm github.webhookUrl) sets the public webhook address separately from AXL_PUBLIC_URL
- *(autonomy)* open tasks are re-offered until claimed, in a shared pick order; Needs you shows tasks waiting on agents
- *(delivery)* open a claimable follow-up subtask for a handoff-ready PR whose owner is away
- *(ui)* Engine's unused stage rules grouped by reason, collapsed, with a project filter
- *(ui)* Metrics at-a-glance tiles, sparklines and review-rounds histogram (vendored uPlot)
- *(ui)* Metrics page in sections, with weekly tables folded and top-10 caps with show all
- *(hook)* record the pushed head and unpushed state on each git push
- *(ui)* risk-tier presets are a multi-select picker and the JSON view updates as you edit
- *(engine)* conditional REST reads with ETags; a 304 is a free answer

### Fixed

- *(ui)* the Queue refresh selector doesn't leak into its rank forms and links
- *(ui)* the Queue refreshes live like the board
- an approved plan survives a reopen, and an unblocked task goes to its agent's live session
- update settings key count after rebase
- align activity filters on autonomy stack
- map GitHub commit headlines and exercise label reversals
- persist latest PR label reconciliation
- retry PR label reconciliation on new heads
- *(delivery)* follow-ups wait for stale snapshot fields; an open restack round tracks the newest rewrite
- *(delivery)* settle a restack follow-up by ancestry, not only the PR's commit list
- *(delivery)* a restack follow-up names the whole chain and closes only once the parent's tip is in
- *(delivery)* find an unrecorded follow-up by its round tag; close one created as its PR closed
- *(delivery)* no follow-up for a fork PR; close an unrecorded subtask with its round; name the PR in worktree paths
- *(delivery)* read the CI note by its task-qualified key; one worktree path per round
- *(delivery)* open a CI follow-up only after its note; close it only on passing checks
- *(delivery)* retry a follow-up whose creation failed; keep a hand-closed one closed until clean
- *(delivery)* one guarded round per follow-up; a pending restack waits out the grace
- *(wake)* a deferred wake keeps the PR and every reason it was deferred for
- *(ui)* the stage rules section uses the shared section head
- *(ui)* sparklines mark isolated weekly values
- *(autonomy)* owned work is never given up; capped wakes are deferred and orphaned tasks move to the agent's live session
- *(ui)* the risk-tier picker picks up custom presets saved in place
- *(hook)* a parked check looks again at the worktree just pushed
- *(hook)* count untracked files whatever status.showUntrackedFiles says
- *(hook)* a call that cannot get the watch lock asks the holder for another pass
- *(hook,store)* order a session's reports in its own clock, moves in the server's; park pushes when the watch lock is busy
- *(hook,store)* compare push observations in the server's clock
- *(hook)* report every push in one shell command
- *(hook,store)* order pushes per session; keep evicted watches until reported; check config for git push origin
- *(hook,store)* a workspace move advances the push time; evicted watches are reported; watches checked round-robin
- *(store)* refuse a push report observed before the task's recorded push
- *(hook)* keep a retried invalidation a watch's report; check push.default and refspecs for a bare push
- *(hook)* resend an unsent push as fresh; a bare push counts only when it goes to origin
- *(store)* only a watch's report is held back from replacing another branch's push
- *(store)* an unpushed report never replaces a push recorded for another branch
- *(hook)* always read origin's ref for the pushed head
- *(hook)* skip tag, delete and mirror pushes; read origin's ref for a push to origin
- *(hook)* report only a push of the checked-out branch to origin
- *(hook)* count any HEAD other than the pushed head as unpushed; check watches when a push is unreadable
- *(archive)* list tasks.pushed_session as a sessions reference
- *(hook)* serialise push watches, skip dry runs, invalidate a push when the workspace moves
- *(hook)* watch pushes per session and per branch
- *(engine)* drift judges a missing check or review only when the read holds them all
- *(engine)* a merge group that keeps the entry state still leaves the queue stale
- *(engine)* drift skips the check and review fields of a folded patch
- *(engine)* a fold that loses a patched check or review marks it stale and skips the rollup judgement
- *(ui)* Merge PR is disabled on a stacked PR until its parent PR merges
- *(ui)* the first Merge PR click says the merge was requested and resolves it in the background
- parent sweep commits its batch in one transaction
- parent sweep reads only autonomy-blocked parents
- periodic sweep unblocks parents whose children all closed before the parent rule existed
- *(engine)* keep the Link and ETag a 304 brings for the next 304
- *(engine)* store a free 304 answer as rest until older releases read rest304

### Other

- initialize commit message in patch fixture
- Merge pull request #489 from ReyemTech/feat/axl-58ce3ff4-clear-the-board
- Merge pull request #472 from ReyemTech/feat/axl-1a3be27a-followup-subtask
- Merge pull request #458 from ReyemTech/feat/axl-bf027223-push-head
- allow record_push's argument count, as other service methods do
- Merge pull request #480 from ReyemTech/fix/axl-0f17d269-merge-pending

## [0.2.8](https://github.com/ReyemTech/axle/compare/v0.2.7...v0.2.8) - 2026-12-16

### Added

- *(engine)* patch checks, reviews and merge groups from webhooks; shadow derived rollup
- *(engine)* patch PR snapshots from pull_request webhook payloads
- *(engine)* /v1/engine/* and axl engine over service::engine_api
- *(auto-merge)* built-in and custom risk-tier presets merged into the tiers

### Fixed

- *(engine)* the shadow rollup is judged only at the head its checks were patched at
- *(engine)* a check patch is replayed and judged only at the head it was patched at
- *(engine)* an earlier check or review patch is judged unless a later one wrote the same item
- *(engine)* a check patched during a full read survives it, so the shadow rollup is judged on it
- *(engine)* a full read judges only the review a webhook patch wrote
- *(engine)* drift judges only a check's latest patched state
- *(engine)* a full read judges only the check a webhook patch wrote
- *(engine)* a merge-group change marks what it leaves unknown even without a stored entry
- *(engine)* a merge-group exit leaves the queue stale until a read
- *(engine)* a review patch keeps the reviews stale when it cannot refresh them
- *(engine)* record a merge in its snapshot write's transaction
- *(engine)* a tied head or base change marks what it decides stale
- *(engine)* record a merge before its snapshot is written
- *(engine)* trimming patch history keeps the newest entry and watermark
- *(engine)* trimming patch history folds field changes into the next entry
- *(engine)* a moved base tip makes a merged PR's files wait for a read
- *(engine)* rule re-reads keep webhook patches; history trims repeats first
- *(engine)* a base patch drops the diff cached against the old base
- *(engine)* log a manual action before finishing its ledger row
- *(engine)* shadow pages break ties by id; axl engine sends the selected scope
- *(engine)* page shadow comparisons by first sighting
- *(engine)* bound a manual action's handler inside its send lease
- *(engine)* atomic rule-owner writes, project seeding, stable shadow paging, digest in the ledger
- *(engine)* a redelivered patch keeps its read
- *(engine)* a moved base tip makes base-dependent fields stale; a read keeps only later patches' stale marks
- *(engine)* insert a first snapshot only when absent; project the newest after a patch
- *(engine)* record merges after the snapshot write and keep order-only updates
- *(engine)* keep patches safe under contention and settle only clean PRs
- *(autonomy)* recheck a parent's subtasks just before nudging it
- *(autonomy)* recheck live subtasks in the autonomy block's transaction
- *(autonomy)* lift autonomy's block when a parent's children finish, and skip parents with live children
- *(delivery)* project stack bases before descendants
- *(delivery)* attribute carried restack pushes by base ancestry
- *(delivery)* fetch the old parent tip by id when a restack's clone lacks it
- *(delivery)* keep the child's upstream when its parent is rewritten again before it moves
- *(delivery)* consume only the observed carried branch when suppressing a restack note
- *(delivery)* suppress the carrier's second restack note through several ownerless branches
- *(auto-merge)* the tiers summary says presets' defaults count too
- *(auto-merge)* the docs preset keeps MDX high, since it runs code
- *(auto-merge)* presets mark only translation data low, and Helm keeps all YAML high
- *(auto-merge)* presets mark only docs content low, not everything under docs/
- *(auto-merge)* match preset high-risk file names at any depth
- *(delivery)* no second restack note for the carrier when it pushes the ownerless branch
- *(delivery)* carry an ownerless branch to a PR that reaches an owner, push each branch as it is restacked
- *(delivery)* fast-forward stale branches before a restack, one carrier per ownerless branch
- *(delivery)* restack notes touch only the notified branch and pass ownerless children up
- *(delivery)* send one restack note per child when a stacked parent is force-pushed

### Other

- Merge pull request #474 from ReyemTech/fix/axl-a358154c-atomic-merge-record
- Merge pull request #471 from ReyemTech/feat/axl-755915f3-engine-api
- Merge pull request #464 from ReyemTech/feat/axl-3df1ea0f-restack-third-party

## [0.2.7](https://github.com/ReyemTech/axle/compare/v0.2.6...v0.2.7) - 2026-12-15

### Added

- rules declare the snapshot fields they need
- keep owner grants, device-poll pacing and the token expiry in the database
- serve MCP statelessly over streamable HTTP
- prioritise engine work and show where each read came from
- make the engine's GitHub budget share a setting
- snapshot field freshness and a compare-and-swap snapshot write
- share wake-routing and UI-merge locks across replicas
- stack on an unlinked open base PR
- find an open PR snapshot by its head branch
- keep UI sessions and login, enroll and webhook limits in the database

### Fixed

- refresh Home's delivery line with the live panel
- preserve expanded Board cache scope
- *(ui)* clarify applicable engine rules
- *(engine)* omit inapplicable delivery stage rules
- coalesce Board cache overflow misses
- keep repo-pass fields when a single PR is read
- queue reads only for the snapshots a rule waits on
- queue a full read for an auto-merge candidate a webhook patched
- gate rules on stale fields of the other PRs they read
- auto-merge waits on a patch received during the full read, not when off
- show the stored token expiry only while a read token is configured and present
- issue an owner grant only while its approved request is unexpired
- read a task change's linked PRs on the whole budget share
- hold work queued during a run apart from the running attempt
- keep what was queued during a run apart from the run's own priority
- keep a work item's priority until it finishes, and give background reads at least one unit
- *(store)* start on a newer axl's additive migrations
- reconcile bridge wakes after a lagged or reconnected stream
- *(store)* run the runtime grants under the migration lock
- link a capped repo to the budget share that applies
- update every credential's applied share, not only up to the first rise
- track each credential's applied share apart from its API views
- compare a raised share against the share last applied
- release capped work when a repo moving credentials raises a share
- count followed PR repos at their project's budget share
- skip repos only hidden projects read instead of counting them at the workspace share
- ignore projects the App no longer sees when resolving the budget share
- wake the engine when the GitHub budget share changes
- release budget-capped work in one statement, and once after a start
- release budget-capped work when the share rises; resolve the percent after the permit
- send no merge-queue fallback for a finished task
- close a merge request the queue refused before its enqueue waits
- check Merge PR's gates again before the merge-queue fallback enqueue
- enqueue merge-queue PRs without merge params and read a pending request before retrying
- list extension tools in one-shot codex bridge runs
- count fork siblings and re-read open unlinked bases every pass
- never take a fork's head as an unlinked stack base
- give wake routing and UI merges separate lock pools
- turn off the idle-transaction timeout for cluster-lock holders
- try cluster locks instead of waiting on a pooled connection
- no stale stack view or ordering round for unlinked PRs
- keep cluster locks for as long as their guard lives
- re-read an unlinked stack base the last repo read did not refresh
- see unlinked siblings and keep slow-rotating unlinked bases
- count a resumed repo pass as truncated
- judge unlinked bases by the newest complete repo read
- take an unlinked base only while open and over a stale merged one
- check the deciding PR's task project before claiming low risk
- claim low risk only for a live merge that takes the covered PR
- read the deciding PR at its current head, down multi-task stacks
- judge a stacked PR's low risk by the PR that decides its merge
- accept a summary-only Codex round as review only when it was clean
- show no low risk while any PR of the stack is paused
- show low risk only while auto-merge is on and not paused
- claim no merge risk for a shadow-mode decision
- name a stack's risk only when every open PR's decision agrees
- keep a higher stacked PR's risk off the current PR's badge
- board shows "Ready to merge · <risk>" when a Codex round reviewed the head
- key the UI session realm by AXL_SECRET_KEY and derive the PBKDF2 fallback off the request path
- derive the session realm from the sign-in rules only, not the server's cookie name
- delete UI sessions of other sign-in rules so undoing a change cannot revive them
- derive the session realm key with PBKDF2 so stored realms are no fast secret check
- bind UI sessions to the sign-in rules and prune rate buckets outside the take

### Other

- Merge pull request #461 from ReyemTech/perf/axl-13b7af98-delivery-rollup
- delivery health counts follow-ups by day in SQL; Home delivery line
- cache shared Board column renders
- *(store)* look up auto-merged PRs once in the SQLite delivery_merges backfill
- Merge pull request #455 from ReyemTech/perf/axl-92875e23-batch-wake-routing
- Merge pull request #449 from ReyemTech/feat/axl-ca654a24-migration-safety
- Merge pull request #442 from ReyemTech/feat/axl-d6c91c32-snapshot-groundwork
- batch wake-routing store calls
- let budget-capped work wait for GitHub's reset
- Merge pull request #441 from ReyemTech/feat/axl-f4db3106-advisory-locks
- Merge pull request #439 from ReyemTech/feat/axl-d643f7f6-unlinked-base
- index the delivery_merges backfill lookups
- Merge pull request #420 from ReyemTech/fix/axl-4225f11c-ready-risk-badge
- Merge pull request #431 from ReyemTech/feat/axl-e762d648-ui-sessions-db

## [0.2.6](https://github.com/ReyemTech/axle/compare/v0.2.5...v0.2.6) - 2026-12-15

### Added

- report first push to deployed in delivery health
- incremental review rounds and re-raised findings
- soak harness remote mode for a staging cluster run
- edit auto-merge risk tiers as glob lists, not JSON
- MCP tools and delivery engine seams on the ServerBuilder
- report time waiting for the owner in delivery health
- extension routes and host sign-in on the ServerBuilder
- count merge queue removals by reason

### Fixed

- check the prices file before axl serve takes its port
- lock SQLite migrations across processes and wait on /readyz
- keep a released task's deploy sample when Deployed is enabled later
- migrate a database of any scopes in axl migrate
- hold back only the answer to a row's own save, so the toast's Undo always lands
- never let the liveness probe kill a migrating server
- prove a settled finding with the engine's record of its review request
- require a margin between a settled thread and the request that proves it
- take only round 2 and later requests as proof a finding was settled
- prove a re-raised finding was settled with Axle's request and match the diff side
- count a finding as re-raised only after the earlier one was answered
- match re-raised findings by title and keep round 1 whole
- guard only a row's own in-flight save, so Reset and Undo always land
- keep a settings row's newer typing when an earlier save answers
- check glob lines on their normal form and count characters, as the server does
- drop an open ready-to-merge stretch when a PR joins the stack
- count every PR of an auto-merged stack as Axle's and answer a merge once
- end ready-to-merge waits when a task leaves delivering and on queue removals
- keep the embedder's GitHub credentials as given when the server starts
- refuse an engine rule id the engine_rules setting cannot name
- keep signed-state App binding when the builder routes several scopes
- refuse an extension tool schema that does not describe an object
- serialise merge steps with stack readings and drop a stretch on unlink
- serialise a task's ready readings and find a closed PR's task by number
- end ready-to-merge waits on every path that moves a PR row
- let a stale not-ready reading never end a newer ready stretch
- keep ready-to-merge waits right under re-projection and races
- require the scope id for agent routes and refuse tokens admitted to an unserved scope
- skip an empty extension route group instead of panicking on its layer
- apply removal window to earliest ledger row
- deduplicate merge queue removal counts
- preserve stacked PR context in queue removal badge
- show merge queue removals on shipping cards

### Other

- Merge pull request #432 from ReyemTech/fix/axl-8c4341c8-startup-probe
- Merge pull request #423 from ReyemTech/feat/axl-fe0a179b-owner-waits

## [0.2.5](https://github.com/ReyemTech/axle/compare/v0.2.4...v0.2.5) - 2026-12-14

### Added

- add an Axle Codex launcher prompt
- link a PR from another registered project's repo, and late to a done task
- *(ui)* open board task form in drawer
- ServerBuilder foundation with supervised jobs, event subscribers and a lifecycle policy
- show follow-up rate per 1,000 merges in process metrics
- record merged pull requests and their files in delivery_merges
- *(ui)* name the GitHub App installation's account wherever a credential shows
- *(ui)* server health page for instance admins
- count autonomy snapshots that could not be stored as tick errors
- metrics for store calls per request, pool size and background job errors
- *(ui)* include cancelled tasks in activity history

### Fixed

- list harness settings under Work and wake-ups
- keep Codex launches and SessionStart output intact
- regenerate man pages and align tests with the Axle startup line
- bind Codex launcher install option
- build Codex startup setting lookup
- request review on new heads after clean rounds
- pass the clock to qualifying_repos in the engine nudge
- keep an active task's PR repositories followed at its last stage
- follow a done parent's late link by its own stage, not an inherited one
- decide a done task's late links without its PRs from before it was done
- scope a linked PR's file reservations to its repository's project
- wait for same-repository siblings of a cross-repository task before Released or Deployed
- move a cross-repository task only on the delivery engine's own release and deploy evidence
- move a cross-repository task to Released or Deployed once every repository shipped
- judge a cross-repository task's releases by each PR's own landing
- match late links by merge SHA and keep PR stacks within one repository
- follow a done task's late-linked PR to its last stage, scope reviews by repo
- filter repos by project visibility before deduping linked repos
- follow settled cross-repo links and find monorepo folder projects
- re-arm an interrupted reconcile when an in-place switch is abandoned
- announce held mail released after a reconnect at the same position
- carry held mail when a reconnect lands on the same position
- *(ui)* scope board project sync per form
- count mail created in the same millisecond as a made-up reconcile id
- dedupe reconcile notices on delivery and keep carried held mail in the question
- *(store)* scope every table in the finished-activity query
- nudge task changes after notification
- nudge using configured forge host
- nudge only tracked repos after PR changes
- correlate stack dequeue failures by time
- balance merge group diagnostics query
- verify merge queue stack ancestry
- correct merge queue failure attribution
- keep asking about held mail when a reused reconcile id is already announced
- reconcile a cursorless switch from the start and dedupe notices by newest mail
- default legacy dequeue action details
- report merge queue failure diagnostics
- keep asking about held mail and open reconnects from the server's clock
- preserve skip throttling in the engine executor
- load marks in terminal rule pass
- retain pending terminal merge audits
- keep active tasks in delivery polling at last stage
- keep terminal stack cleanup reachable
- throttle only the latest engine skip
- preserve pending delivery stage effects
- import engine decision kind in store backends
- reconcile from the covering wake's server time, not the bridge's
- decide a draft stack order only on fresh reads and keep a human answer on retry
- complete a stack order round with a draft bottom once the uppers are retargeted
- keep revert lines past the cut of a long PR description
- reconcile mail that arrives after a covering wake was delivered
- keep one outstanding reconcile notice per session and the earliest reconnect boundary
- resend a reconcile notice that did not reach the harness and reconcile streams that end before a cursor
- wait for covering mail wakes to be delivered and keep reconciling after an unknown session's 404
- keep unsettled reconcile positions across a switch and recheck the generation after asking
- carry unsettled reconcile positions forward and drop mail wake ids after the first cursor
- retry held or failed wake reconciles and ignore cancelled mail wakes
- reconcile missed mail wakes after a bridge switch or reconnect
- offer only ready siblings when escalating a stack order question
- order a sibling set with drafts instead of skipping it
- backfill a renamed file's old path into delivery merge files
- nudge a running parent's repo when its last open child closes
- nudge the delivery engine when a task with PRs changes status
- apply the lifecycle policy when re-asking a context handoff
- re-ask the policy on merge-completion retries and end context episodes at the policy's trigger
- re-ask the completion policy when the task changed since the engine decided
- ask the handoff policy with every fresh context reading, below the setting too
- ask the release policy before a lapsed owner's sibling takes the task over
- guard a policy-decided release on the task's version, retry a failed resync
- apply a release only from the status the lifecycle policy saw
- refuse to build the server outside a Tokio runtime
- bound the job drain from cancel, wait a full period after a run, keep a lifecycle's first scope
- list a merged rename's files and retry a failed merged file read
- start the leader takeover grace after the lock is acquired
- post every round 1 request as a scoped re-request
- ignore a round 1 request from before the PR was marked ready
- ignore a non-review reply from before the PR was marked ready
- keep a pending round 1 request across a same-patch rebase
- request round 1 when the reviewer replies without reviewing or never starts
- match a renamed file's old path and clear revert marks an edited description drops
- list a merge's files when its recorded head holds no list
- ignore a merge observation older than the one stored
- retry a failed merge record and count a merge in its linking task's project
- list a large merge's files and move a merge to its task's project
- stamp the first leader heartbeat on the lock session
- end the leader term when its heartbeat cannot be stored
- fence a fresh leader start with a durable leader heartbeat
- don't count Axle's review request for an earlier head as pending
- *(ui)* bound the health page's database reads so it renders during an outage
- *(handoff)* don't wait for Claude Code subagents; they survive /clear
- *(ui)* count every loop error of the last hour and render health without top bar counts
- *(ui)* open shortened credential keys on click or tap, not only hover
- *(ui)* wrap engine reasons and summarise long ones behind Show all
- *(ui)* include declined requests in finished history
- judge older threads by when the GitHub read started
- *(ui)* use cancellation events for finished history
- skip a reopen decided on an earlier completion
- say why a partial thread read still reopens on a read finding
- reopen on older threads only from a read after the completion
- reopen once per completion so a re-unresolved thread is not hidden
- drop checks=read from the axl github token URL and share the token form permissions with the UI
- key a reopen by its PR as well as its head and threads
- reopen a delivering task whose PR had unresolved threads before completion

### Other

- *(store)* remove unused board project query
- Merge pull request #412 from ReyemTech/feat/axl-6b3759f2-merge-queue-diagnostics
- Merge pull request #411 from ReyemTech/fix/axl-2e6bcaa4-draft-sibling-order
- Merge pull request #409 from ReyemTech/feat/axl-c47af62f-followup-rate
- Merge pull request #398 from ReyemTech/feat/axl-ec7e7cab-engine-stages
- group dequeue note facts
- reuse fixture task owner for completion
- remove unused engine imports
- avoid re-evaluating terminal PR rules
- Merge pull request #410 from ReyemTech/fix/axl-6d8a1e24-first-round-wait
- Merge pull request #406 from ReyemTech/fix/axl-7236d0b0-nudge-on-status
- Merge pull request #395 from ReyemTech/feat/axl-2f650467-server-builder-foundation
- Merge pull request #394 from ReyemTech/perf/axl-0509f7a0-lease-10s
- build the reopen action with ReopenFindings after the rebase
- Merge pull request #402 from ReyemTech/feat/axl-2b9705a0-admin-health
- stamp the leader heartbeat as the session probe itself
- state when a fresh start can overlap the old leader
- poll the leader lease every 10 s and keep a 5 s startup grace
- Merge pull request #400 from ReyemTech/fix/axl-b5059457-handoff-subagents

## [0.2.4](https://github.com/ReyemTech/axle/compare/v0.2.3...v0.2.4) - 2026-12-13

### Added

- HivePipe palette tokens, Manrope headings, DESIGN.md and PRODUCT.md
- brand assets, favicon, web app manifest and the Axle logo

### Other

- Merge pull request #380 from ReyemTech/feat/axl-ab21432c-brand-palette
- Merge pull request #379 from ReyemTech/feat/axl-94107d9a-brand-assets
- Merge pull request #382 from ReyemTech/perf/axl-a1e6b24a-autonomy-snapshot
- retake the screenshots and social preview with the HivePipe UI
- HivePipe Axle logo and Reyem Tech endorsement in the README
- serve the newer stored autonomy snapshot when a publish is rejected
- announce a worker's first autonomy publish when it differs from the stored one
- reread the stored autonomy snapshot when another process announces one
- announce a changed autonomy snapshot so open pages re-read it
- recheck owner actions after reading the stored autonomy snapshot
- serve autonomy status from a published snapshot
- scope a single project's autonomy evaluation to its own reads
- explain why a skipped busy beat cannot miss a reservation
- batch autonomy status across projects; single-flight UI snapshot
- forget a heartbeat's cached report when a step fails
- mark a wake delivered when a heartbeat's turn time clears it
- retry a heartbeat's report after a failed handoff step
- keep a heartbeat's newer turn time on Postgres
- trim per-heartbeat store calls on Postgres

## [0.2.3](https://github.com/ReyemTech/axle/compare/v0.2.2...v0.2.3) - 2026-12-13

### Added

- *(ui)* pause auto-merge per PR and show why a PR did not auto-merge
- auto-merge merges cleared PRs and stack prefixes

### Fixed

- drain a full outbox batch at once while LISTEN is connected
- keep committed man pages independent of the crate version
- a dequeue record and a pause change only their own fields, and a newer dequeue outranks an older resume
- a second auto-merge request at the same head gets its own audit
- a pause reads the stack live, and a failed dequeue after a racing pause is tried again
- a pause takes the queued top of its stack out too, and a resume re-arms the whole run
- a recorded dequeue keeps the pause state, and a removal after a resume is not Axle's own
- a pause catches a racing enqueue, records the dequeued live head, and the gate matches its own removal by time
- a pause reads the merge queue live and only its own removal skips the dequeue note
- an auto-merge pause's own dequeue does not wake the owner
- *(ui)* a pause defers a merge, Resume re-arms a PR Axle dequeued, failed sends show as failed
- a lone retry that finds a stack request merged leaves its audit to that request
- auto-merge waits on unmerged stack PRs below and on a changed stack, and attributes only its own requests
- merge a registered stack run only from its bottom, and keep retrying reversible auto-merge failures
- keep an unfinished auto-merge request when a retry fails before sending
- recovered auto-merge audits match their requested heads
- keep an unfinished stack request when its top decides alone
- attribute only the decided head's merge request and keep the audit on its task
- record the auto-merge audit when the observer sees the merge first

### Other

- Merge pull request #376 from ReyemTech/perf/axl-a5220608-fewer-polls
- fewer idle Postgres polls from the relay and the wake and handoff tickers
- *(ui)* read PR overlap history in batches and compile reservation globs once

## [0.2.2](https://github.com/ReyemTech/axle/compare/v0.2.1...v0.2.2) - 2026-12-13

### Added

- a coordinator orders sibling PRs so they can stack
- stack_order rule orders sibling PRs before stacking
- *(cli)* group axl --help into sections and ship man pages
- *(ui)* one searchable project picker everywhere, recent projects first, Org › Repo labels
- the engine registers stacked PRs as GitHub stacks
- auto-merge rule in shadow mode
- projects UI for GitHub App projects
- GitHub stacks API in the forge client and stack membership on PR snapshots
- auto-merge settings and the risk-tier matcher
- leave hidden and no-longer-visible projects out of pickers, project_list, engine and autonomy

### Fixed

- finish an ordering round once retargeted without a write credential
- reach the coordinator with the retarget command, and the human with both
- finish an ordering round once ordered when a sibling joined mid-round
- reach the coordinator with rebase commands and cancel unreached broken rounds
- finish a lost closed flag after the ordering task closed
- cancel an ordering round when a sibling moves outside the set
- prove no stack order rebase from a stale lower snapshot
- shell-quote branch names in stack order commands
- keep exact branch names in restack commands
- close ordering rounds once their parent PR merges or closes
- prove a long upper PR's rebase with a compare read
- ask for the rebase again when the lower PR's head moves
- flag an ordering round closed only after its task closes
- shell-quote branch names in restack commands
- restack from the notified child and push only its branches
- a hand-closed ordering round no longer holds a changed sibling set
- hold a changed sibling set until the open ordering round closes
- restack only the child and its upstack while the parent is open
- relate stack ordering tasks instead of parenting them, cancel orphans
- check out the registered stack before restacking
- push restacked branches and qualify stack registration advice
- shorter stack guidance now that Axle registers stacks
- prove the rebase by the lower head and re-ask a sibling set that forms again
- route stack ordering tasks to the coordinator and ignore their facts body
- *(cli)* keep positional version args in man synopses
- stack_register keys per observed state, chain-wide sibling check, cross-task unstack
- *(ui)* settings option labels per setting
- *(ui)* keep drafts when a renewed session would reload the page
- keep the projects live region when the list is empty
- *(ui)* reload tabs whose session was renewed so their CSRF token matches
- auto-merge prefix covers only walked children and fresh snapshots
- refresh projects when a repository is archived or unarchived
- keep the project search when switching filters
- refresh the top-bar scope controls when projects change

### Other

- Merge pull request #372 from ReyemTech/docs/axl-3094c595-stack-notes
- fill the identity cache only from short agent lists
- batch the board's per-card reads
- batch Needs you and board reads that ran once per item
- Merge pull request #362 from ReyemTech/fix/axl-3beabf30-setting-labels
- Merge pull request #361 from ReyemTech/perf/axl-5b04c02e-observations-index
- Merge pull request #360 from ReyemTech/fix/axl-6412f56a-stale-csrf-after-restart
- Merge pull request #353 from ReyemTech/feat/axl-141c1b5b-projects-ui
- Merge pull request #352 from ReyemTech/feat/axl-baccbc78-hide-inactive-projects
- index pass on process metrics reads, CI flakes from episode facts
- mark the stack create call confirmed live, stub its full answer

## [0.2.1](https://github.com/ReyemTech/axle/compare/v0.2.0...v0.2.1) - 2026-12-13

### Added

- *(ui)* add Activity Events tab
- *(delivery)* persist main-red hold expiry
- *(ui)* add recent project scope navigation
- axl github repos sync and its admin route
- import the repositories GitHub App installations can see as projects
- link projects to the repositories GitHub App installations list
- allow disabling review requests
- *(ui)* GitHub tokens move to the Tokens page, with links to create them on GitHub
- hold CI-failure wakes while main is red, nudge once it is fixed
- *(ui)* Ready to merge badge on Shipping cards
- *(ui)* remove the Engine Shadow tab and label live pending actions as retrying
- merge_group webhooks re-read the PRs of the merge queue
- read persisted extension wake channels
- engine reads merge-queue state, notes dequeues, pauses nudges while queued
- relay outbox events across replicas
- elect one background worker per Postgres schema

### Fixed

- skip auto-complete for a parent with live subtasks
- *(ui)* keep task actions directly accessible
- *(ui)* put task thread first on detail page
- *(store)* scope all activity event query sources
- *(delivery)* keep holds during pending CI reruns
- *(store)* type SQLite activity project id
- *(ui)* address Activity events review
- *(ui)* honor main-red hold expiry
- *(ui)* ignore cleared main-red hold marks
- show bounded main-red holds in UI
- *(delivery)* surface new failures after main recovery
- *(delivery)* satisfy clippy in stopped hold check
- *(delivery)* borrow RFC3339 format description
- *(delivery)* resume CI notes after stopped holds
- *(ui)* switch explicit settings scope
- include version headers on worker probes
- *(delivery)* stop stale main-red holds
- log no account login when an installation's repository sync fails
- *(delivery)* include ruleset checks in main red holds
- a rate-limited token request does not hide an installation's repositories
- keep a repository's project when it transfers between installed accounts
- record a renamed repository's key as an alias of its linked project
- surface Codex startup context on resume
- *(ui)* count an unscoped page's live counters in All projects
- *(ui)* send the board strip's zero count while its push waits on a draft
- *(ui)* count an action's and the sink's counters in the page's own scope
- *(ui)* keep a Needs you group with a draft visible when its count reaches 0
- *(ui)* send zero counts for Needs you groups emptied elsewhere
- *(ui)* read the counters' page behind a prefix and keep an unknown scope
- *(ui)* keep every counter live after item actions and while drafting
- *(ui)* judge merge readiness only for delivering tasks
- *(ui)* Ready to merge waits for a review on the current head and names drafts
- filter the SQLite engine mark update by scope first, as the scope lint requires
- grow a red-main hold with newly shared failures, and read main's head in the merge-queue queries
- keep every held check name in the red-main hold mark
- require every required main check to report before main is fixed, and restack stacked PRs onto their open parent
- keep a red-main hold while main has not reported the PR's other failing checks
- hold until main is green on positive evidence and let a PR's own failures through a hold
- a cut-short main check list is green only when its rollup passes
- carry at most five failing names on a main-red hold
- give each outbox listener its own connection so relays never wait on each other
- decide with a concurrent pass's stored review mark
- carry an old poller's reviewed patch only from the newest round
- bind a carried review to the patch context it was carried in
- tie a recorded patch hash to its target branch and the reviewed context
- carry a review across a pure rebase or restack instead of spending a round
- name the session in the X-Axl-Session header on every session read
- document pending review carry
- carry pending review across pure rebase
- note when GitHub retargeted stacked PRs
- tie a recorded patch hash to its target branch and the reviewed context
- satisfy clippy for wake channel serialization
- *(wake)* persist shared steer reservations
- keep the stored merge-queue entry when a read skipped the queue
- carry a review across a pure rebase or restack instead of spending a round
- *(events)* distinguish relay and replay outbox APIs
- share steer reservations across replicas
- *(events)* wait for relay readiness before SSE subscription
- address leader lease review findings
- satisfy SQLite scope query lint
- persist delivery engine nudges across replicas
- consume relayed engine and settled wake events
- take the event relay startup cursor atomically
- fence leader lease takeover

### Other

- Merge pull request #350 from ReyemTech/feat/axl-534b9b47-task-flow-rollup
- task-flow rollup behind the Metrics stage durations
- *(ui)* reuse task subtask query
- Merge pull request #332 from ReyemTech/feat/axl-a6fb8864-review-request-none
- *(ui)* carry an archive's unread count in its counters change
- Merge pull request #330 from ReyemTech/ui/axl-00a9bf19-tokens-page
- Merge pull request #337 from ReyemTech/perf/axl-dd98ba47-usage-rollup
- Merge pull request #335 from ReyemTech/ui/axl-51a94353-ready-to-merge
- hourly usage rollup behind the usage page and API budget
- Merge remote-tracking branch 'origin/fix/axl-c7f9c354-rebase-round' into fix/axl-577c4b24-pending-review
- read only live sessions, index the stats reads, run usage sums at once
- Merge pull request #322 from ReyemTech/feat/axl-aa7b7646-stack-retarget
- Merge pull request #321 from ReyemTech/feat/axl-9bdbbef7-queue-state
- Merge pull request #323 from ReyemTech/fix/axl-86a14939-session-header
- collapse retarget restack guard

## [0.2.0](https://github.com/ReyemTech/axle/compare/v0.1.16...v0.2.0) - 2026-12-12

### Added

- *(ui)* manage GitHub tokens in Settings
- *(review)* owner-set review request message, credential and reviewer
- [**breaking**] the delivery engine owns every delivery rule; remove the old GitHub poller
- restack notes, retarget notices and guidance, source health and token expiry from the engine
- project engine snapshots into Axle's PR rows, with the fallback match and stack parents
- *(bridge)* switch to a newly installed axl in place
- *(ui)* server-side search for big pickers
- *(ui)* move a local project into another project
- *(ui)* multi-select Agent, Harness and Host filters on Usage
- *(github)* keep the GitHub App's settings in sync
- *(ui)* searchable multi-select picker component
- *(hook)* measure Claude context from the status line

### Fixed

- *(ui)* count only this host's GitHub credentials and list other hosts apart
- *(events)* issue a stream position only while no publish is under way
- *(review)* fall back to the App when GitHub refuses the PAT; keep multiline messages
- *(engine)* pair a review mark with its own request comment
- *(engine)* time a review mark's author by its own request comment
- *(engine)* take a review mark's author from its own request
- *(engine)* tell the owner when Codex ignores the engine's review request
- *(engine)* keep authorless reviews from replacing each other's verdict
- *(engine)* scope the decided-at lookup
- *(engine)* fall back to the forge's order for reviews without a time
- *(engine)* do not count a PR clean while reviews are left unread
- *(engine)* read the full review history and show when the engine decided
- *(engine)* check the least recently checked PRs' landing first
- *(bridge)* replay a switch gap from the stream's position, by the server's clock
- *(bridge)* name no version in the old-server warning
- *(engine)* read every page of a PR's review threads
- *(events)* send a whole replay, page by page, before the live events
- *(ui)* name the delivery engine in the gallery's merged notice
- read every page of PRs merged from a branch before naming the one that landed it
- land a merged PR through what the default branch holds when its stack walk misses
- apply a PR's full file list once it is read at the same head
- project a stored merge or close into a row linked after it
- keep a rename's two paths together at the PR file cap
- carry a PR's listed files at the same head and keep the first 300 of an oversized one
- read each review thread's latest comment, so a reviewer's reply is new feedback
- read the tag pattern from the signal module once the poller is gone
- carry the PR link into the engine's retarget notice
- decide stack upkeep and file reservations from the PR row, not the previous snapshot
- clear the read token's expiry when GitHub reports none
- project what an engine repo item stored when a later step fails
- project what a repo item stored before a failing linked read fails it
- scope a failing App installation or stored token to its projects' health
- *(bridge)* stop subscribing to servers older than the session header
- *(bridge)* fall back to ?session= for servers older than the header
- *(bridge)* count a late cancellation's cleanup as busy before exec
- *(bridge)* name the session in a header, never the events URL
- *(bridge)* remember seen wake ids for as long as a replay reaches
- *(bridge)* page the replay and mark it done only when complete
- *(bridge)* replay by header, per-session limit and ReplayDone; carry wake lanes' book
- *(bridge)* replay wakes published while switching; keep idle chats idle
- *(bridge)* gate wakes during an in-place switch; write test scripts without ETXTBSY
- *(ui)* keep picker prefills in the request budget and use repo_of_key
- keep a machine's host name reserved through the session prune
- keep one-shot codex runs from piling up as sessions
- *(engine)* never request reviews or post notes on merged or closed PRs
- *(ui)* drop stale picker search hits and ignore IME composition keys
- *(ui)* re-open the Needs you strip after htmx processes it, so its rows load
- *(statusline)* sum context usage without integer overflow
- *(hook)* size Claude 5 context windows at 1M, not 200k

### Other

- Merge pull request #271 from ReyemTech/feat/axl-45b73dee-remove-poller
- give main's open-PR review-wanted action its ignored_at
- the poller goes away in 0.2.0
- the poller goes away in 0.1.17
- fill the new thread fields and drop the switch grace in main's open-PR tests
- say which commit the landing check compares with the default branch
- pin that a stored snapshot not yet projected is projected on the next pass
- name 0.1.16 as the release without the poller and reword the GitHub intro
- pin file-list cuts for rename-heavy PRs and projection after a late link
- Merge pull request #313 from ReyemTech/feat/axl-b9395d69-picker-search
- *(ui)* move the selects onto the picker

## [0.1.16](https://github.com/ReyemTech/axle/compare/v0.1.15...v0.1.16) - 2026-12-11

### Added

- *(ui)* Board, Task page and remaining pages on components; shortcuts and help
- *(ui)* Projects list and detail, grouped Settings with search and Undo
- *(ui)* Home dashboard and Activity (Inbox and History merged)
- *(ui)* the Needs you page follows the project scope
- *(ui)* four primary nav items and More, global project scope, Cmd+K palette, Wake-ups toggle with confirm
- notify dependents exactly once per stage, and tell related tasks
- *(ui)* switch the Settings scope on change; phase 1 screenshots and docs
- wake dependents when their dependency is ready, and say why a task was not routed
- dependencies wait for the delivery stage they need
- time every HTTP request by route and add Server-Timing to UI pages

### Fixed

- *(ui)* hold live refreshes while a confirm dialog is open
- *(ui)* scroll to a setting row after boosted navigation
- *(ui)* keep the board's View label with its choices; align the help list
- *(ui)* scope the Undo row swap to the settings scope it saved
- *(ui)* in-place project and settings searches are not boosted
- *(ui)* keep the Activity and Home scope through send and handoff links
- *(ui)* finished rows show the current PR; Archive keeps Activity's scope
- *(ui)* Board finished links keep an explicit All projects; Home panel waits while a confirm or Show stale is open
- *(ui)* For you in a project scope filters before its limit; Home rows on one line
- *(ui)* card actions on a scoped Needs page keep its project
- *(ui)* Enter in the palette acts on results for the current query
- *(ui)* changing the project scope restarts History and feed pagination
- *(ui)* an explicit All projects survives the board, History and Usage links
- *(ui)* every confirm works without JavaScript; nav flows reload with a renewed session
- *(ui)* choosing a scope on the search page goes Home
- *(ui)* the Needs you page keeps its project scope on live re-fetch
- *(ui)* More opens below the bar on a phone; phase 3 screenshots
- *(handoff)* cancel a handoff its session worked past and ask again once
- *(ui)* recompute the pushed counts on every event, at most once a second
- *(ui)* open the snoozed lists after a boosted link to them
- *(ui)* reload a page whose session was renewed under htmx; refetch every card for a kept filter after a boosted swap
- *(ui)* keep expanded columns when switching board density
- *(ui)* reload on theme changes; link the closed Needs strip to its cards without JavaScript
- keep an existing dependency's until under the link write lock
- read the session's own origin where git found it, so a relative GIT_DIR keeps its meaning
- one deadline for every git call project detection makes
- keep a literal # or ? in a file:// origin's path
- percent-decode a file:// origin's path before following it
- treat only an exact file://localhost authority as this machine
- follow a local-path origin to the repository's own remote

### Other

- *(ui)* phase 5 screenshots; delivery form fits the project page and a phone
- *(ui)* phase 4 screenshots; Home's scope keeps cards about no project
- *(ui)* read the review-cap cards' tasks from the status lists, not one by one
- *(ui)* share the Needs you counts, check one card on snooze, push needs-changed
- *(store)* read Needs you's thread titles in one call; drive the board's blocker read from its links
- index the human's unread and Needs-you lookups via send-time receipts
- *(ui)* say why the pulse drain and the strip's once trigger are safe
- *(ui)* boosted board and overview do not wait for the Needs you strip; keep style out of htmx settling
- *(ui)* transport tests; strip rows load on open in existing tests
- *(ui)* boosted content-only navigation, item actions, pushed top bar, lazy Needs strip
- Merge pull request #280 from ReyemTech/feat/axl-c61c8d0b-ui-components
- *(ui)* migrate pages to the component library
- *(ui)* render every page through one Shell and TopBar component
- say why an unblocked sanctioned task is routed whatever wake_on_new_task says
- compress responses and serve hashed, immutable static assets
- match the task and kind in SQLite's batch latest-row reads
- stop caching host aliases
- re-read a caller's agent when the identity cache may be stale
- cut store calls per request with batch reads and an identity cache
- page conflict events back to the episode start only
- stop UI page reads from scanning whole task, PR and engine history

## [0.1.15](https://github.com/ReyemTech/axle/compare/v0.1.14...v0.1.15) - 2026-12-10

### Added

- show each rule's owner on the Engine page
- backfill engine marks from the old poller's state
- run engine-owned rules for real
- perform engine actions through the delivery service
- skip a rule's action in the old poller once the engine owns it
- add the engine send ledger
- add the delivery.engine_rules setting and the rule owner lookup
- add the Health tab to the Engine page
- assemble the engine health view
- expose the engine's runtime status and budget use, and send an engine hint to open pages
- record each engine observe in the log
- add the engine observation log and the queue and snapshot reads
- show each repository's webhook health in github status and warn about Workflows at App create
- store the GitHub App's OAuth client from the admin route
- the App manifest asks for the OAuth install callback and carries its client
- axl github app create registers a GitHub App from a manifest
- axl github token stores a checked fine-grained token
- axl github status and revoke
- owner admin routes to store, check, revoke and inspect GitHub credentials
- forge credential checks and per-repo GitHub status in the service
- check a GitHub token's permissions per repo and read its rate limit
- open the engine's rules, actions and snapshot facts to embedders, and run the remaining rules in shadow
- list tasks that just left the delivery in-flight set
- show the engine's latest decisions on the task page
- add the Engine page with Activity and Shadow tabs
- run the first engine rules in shadow and compare them
- compare engine decisions with the old poller's actions
- record engine decisions per repo in shadow mode
- decide CI notes, findings notes and review rounds in pure rules
- add the review service seam with a Codex adapter
- read review comment counts into engine snapshots
- store engine decisions, marks and shadow diffs
- show webhook health on Projects
- forge webhook endpoint feeds the shadow engine; install callback binds installations
- webhook health decides the engine's reconcile interval
- engine resolves webhook hints to PR work
- GitHub webhook signature check and neutral hints
- webhook dedupe and health tables
- resolve GitHub credentials per repo for the poller, Merge PR and engine
- engine reads with the resolved credential, one lane each
- forge credential service, installation sync and signed install state
- per-repo GitHub credential resolution (App, stored PAT, env)
- GitHub App JWT and cached installation tokens
- name GitHub credential sources and their errors
- seal forge credentials under AXL_SECRET_KEY with a key id
- forge accounts (installation bindings) in the store
- encrypted forge credential rows in the store
- forge_accounts and forge_credentials tables
- delivery engine shadow mode behind AXL_ENGINE_SHADOW
- engine work queue triggers and observer
- GitHub engine adapter observes PRs in one batched query
- GitHub engine transport with error classes and budget share
- neutral change-request model and Forge observe trait
- pr_snapshots and engine log prune in the store
- delivery engine work queue in the store
- delivery engine tables (engine_work, pr_snapshots, engine_marks, engine_actions)
- add process metrics report
- *(ui)* say on the projects page when review rounds cannot be requested
- paginate Hermes inbox with a cursor
- add recipient-safe inbox cursors
- *(store)* review jobs and receipts for the local reviewer
- *(cli)* guided cliclack flows for install, login, move and upgrade

### Fixed

- tell successive change requests on the same head apart in the findings note key
- keep noting reviewer replies in existing threads from the poller while the engine owns findings notes
- backfill a release or deployment send only on the poller's record of that one
- replay a stack retarget whose note failed after the PR was retargeted
- release and deploy engine-owned stages through the signal service, so versions record their tasks
- let the backfill match a note written before notes named their head
- give the backfill the review-cap comment as evidence
- carry the PR link into retarget notes and match backfilled notes and episodes by head and repository
- let a timeout re-request through the review mark, and match a clean decision's PRs by repository and number
- scope a completion after a reopen and a timeout re-request to their own attempt, and match backfilled notes by repository
- check for an earlier attempt's effect on every engine retry
- finish an engine stage send whose signal failed after the move
- complete a clean task only at the heads the engine decided on
- write the Merged signal a failed engine attempt left out on retry
- write an engine stage signal a failed attempt left out on retry
- show the rule owners on the Engine page's Health tab, under its panel
- say on the Health tab when the engine acts for a rule
- key engine sends by the task-aware idempotency key alone
- record nothing for an engine attempt that lost its send claim
- defer engine effects about a head Axle's PR row has not reached, without spending an attempt
- name the reconcile interval once on the engine Health tab
- count an engine work item finished only once the store took its finish
- count snapshots a delivery refresh changed in the observe log
- finish an engine work item and log its observe in one transaction
- log an engine observe whose queue finish failed in the store
- satisfy clippy in the engine page and store tests
- read the status's rate limits concurrently under one deadline, keeping partial results
- never count a read probe's 404 on a visible repository as a granted permission
- let axl github token wait for a check of every project repository
- keep the token check within the MSRV (no if-let guards)
- report a rate-limited token check as incomplete, not as a missing permission
- keep owner-approval prompts out of JSON and --print stdout
- read each credential's rate limit once by its full key in github status
- keep the App's OAuth client on this machine while the server cannot store it
- keep a created App's secrets when the server refuses them
- encode repository names in token probes and bound status and check waits
- a merge token's write probe on PR #0 never counts as a granted permission
- keep a recorded review request pending when its comment is past the conversation read
- keep deployment status cursors per environment
- rank the recorded stack parent first when following a PR's parent chain
- a carried review answers only requests made before the carry
- let a review carried to this head answer an earlier request
- compare merged completions with the stack's landing commit
- keep a review request pending until this head has a round after it
- tie the review-cap evidence to its head, and keep a capped PR or an App-posted pending request from counting as clean
- tie every old-poller evidence source to its PR's repository and head, and close each lifecycle comparison on its own key
- judge release and deploy containment by the task's recorded landing commit
- tell a task's PRs apart by repository and number in auto-complete
- match CI notes by head and close shadow comparisons the per-PR pass no longer reaches, for every shadow rule
- compare releases and record Merged with the commit the stack landed on the default branch, and hold task-level actions for a sibling that did not land
- rotate deployment status reads past the cap and remember settled statuses
- match old-poller notes by repository and time the engine-only window from the first action for every shadow rule
- compare an auto-complete reopen apart from the completion
- judge each stack member with its own carried-review marks
- keep release facts when the deployment read fails
- put the host in engine idempotency keys, keep one observer extension per key, and reuse compares only for the same merge commit
- keep PR snapshots when the release read fails, and skip note rules on finished tasks
- tie the old poller's review-cap note to the head it was posted on
- accept a review carried forward to the current head
- name the head in review-feedback notes and match them by it
- close shadow comparisons whose head moved or whose task settled inside the window
- name the head in CI notes and match old-poller CI notes by it
- match old-poller notes by repository and time the engine-only window from the first action
- say when the findings note saw only part of the review threads
- record both sides acting differently as a shadow mismatch, not engine-only
- keep a change request open until its reviewer approves or asks again on the head
- list a task's engine decisions per repository, not only per PR number
- key engine decisions, comparisons and task notes on the task
- count only open change requests on the head as review feedback
- the install callback binds only an installation the installing user can access
- a webhook delivery claim left processing is taken over after two minutes
- group webhook rows by source across hosts
- name both reconcile intervals in the startup line
- mark App installations removed only after a complete listing
- do not count revoked stored credentials as GitHub sources
- store engine snapshots before linked-PR reads can fail
- retry an engine patch read that failed for an unchanged head
- report credentials GitHub rejects from the poller and Merge PR
- back off only the repositories a failing credential serves
- key engine credential lanes by the full credential id
- an all-repositories App installation covers only its own account
- keep engine observation progress when a pass stops part-way
- re-read the engine patch hash when a PR is retargeted
- wake the shadow engine when queued retries become due
- carry an engine patch hash only for the recorded head
- charge engine requests that fail after being sent
- rotate the engine's open-PR read past the page cap
- drop the engine patch hash when the head moved during the files read
- reserve engine budget before admitting concurrent requests
- log truncated observes and match linked PRs case-insensitively
- claim engine work lazily and never drop an unknown forge silently
- wrap commit authors in nodes so GitHub accepts the observe queries
- derive required checks from branch protection, keep dropped data visible
- charge failed answers to the engine budget share
- tolerate missing optional timestamps in stored snapshots
- normalize SQLite turn report timestamps
- *(github)* keep a head's patch hash and its applied files together
- *(github)* post review requests with the merge token, not the read token
- preserve filtered inbox deliveries across folds
- preserve inbox order with urgent bypass
- retain urgent inbox messages past assignment batch
- preserve inbox sequence archive portability
- checkpoint inbox by delivery order

### Other

- format the engine stage signal retry
- name the engine send key as the plain idempotency key
- format the cutover and satisfy clippy
- format the engine log and runtime changes
- bump serde off yanked 1.0.229
- skip duplicate SQLite turn reports

## [0.1.14](https://github.com/ReyemTech/axle/compare/v0.1.13...v0.1.14) - 2026-12-08

### Added

- *(cli)* cliclack prompts with a plain fallback
- add Hermes pre-LLM inbox hook
- expose scoped outbox pruning
- prune old event outbox rows
- *(ui)* show blocked-by dependencies on the board and task page
- *(cli)* readable status, shared styles and terminal tables
- *(tasks)* blocked-by links gate claiming
- *(metrics)* pool, table-size and WAL gauges

### Fixed

- refresh Hermes session presence
- preserve Hermes hooks indentation
- *(deps)* update serde_json to 1.0.157 for RUSTSEC-2026-0649 and RUSTSEC-2026-0650
- *(deps)* update serde_json to 1.0.157 for RUSTSEC-2026-0649 and RUSTSEC-2026-0650
- *(identity)* reset renewal for sessions whose tasks are auto-unblocked
- *(identity)* let activity renew right after an idle-capped heartbeat
- *(ui)* cap the blocked-by lane like the column
- *(tasks)* ignore links the same update removes when checking cycles
- *(tasks)* refuse a cyclic link before applying other task updates
- *(tasks)* order release dedupe by commit, not request time
- *(tasks)* refuse cycles through waits and enforce the link cap on create
- *(tasks)* release a dependent once per gating, not per blocker
- *(tasks)* gate queued routing on blockers and settle waits on merged targets
- *(tasks)* keep peer-written blocker titles out of claim errors
- *(tasks)* keep existing links when a cycle is refused
- *(tasks)* refuse lease and status races on a closed task as closed

### Other

- Merge pull request #245 from ReyemTech/feat/axl-fc0922d5-cliclack-prompts
- *(identity)* read before upserting agents and sessions
- *(auth)* check tokens with a read and stamp last use at most every 5 minutes
- *(identity)* throttle per-session touch and lease renewal
- *(cli)* space status sections and wrap long values
- *(settings)* cache effective settings and account limits
- route task events without per-subscriber store reads
- Artifact Hub and chart signature verification

## [0.1.13](https://github.com/ReyemTech/axle/compare/v0.1.12...v0.1.13) - 2026-12-07

### Added

- *(mcp)* declare tool annotation hints
- *(config)* configure runtime database pools
- *(server)* prune the wake log past a retention
- compact board project switcher
- *(install)* OpenHands plugin with a bridge per conversation
- add OpenHands hook adapter
- *(ui)* usage heatmap for the last 12 months
- *(install)* Antigravity harness support (CLI and App)
- *(install)* OpenHands harness support (pull-only over HTTP)
- *(install)* OpenClaw harness support (pull-only)
- *(install)* Devin CLI harness support
- *(install)* Kiro harness support
- *(install)* Grok harness support

### Fixed

- *(mcp)* mark task_propose_plan as destructive
- *(mcp)* mark task_renew as not idempotent
- *(mcp)* mark fetch_inbox as not read-only
- *(store)* keep the literal scope binding the SQLite lint checks
- preserve settings scope tab styles
- convert postgres project query ids
- refresh board project options live
- *(install)* back up OpenHands plugin files the user edited
- *(bridge)* key OpenHands session files by the bridge's own pid
- *(hook)* never pin an OpenHands bridge another conversation could own
- handle OpenHands usage fallbacks
- *(install)* require the scope header on a scoped OpenHands entry
- *(install)* build the OpenHands entry from the machine's server, not the folder's binding
- *(install)* refresh every recorded OpenClaw config file
- *(status)* report Devin as never woken when idle
- *(install)* split hook commands on character boundaries
- *(install)* recognise axl hook commands that name a harness

### Other

- shard wake routing by project
- *(store)* bind the scope in every wake log read
- *(store)* index the wake log by age for the retention sweep
- *(store)* count wake attempts through scoped indexes
- batch board project membership query
- *(ui)* say why the heatmap counts whole UTC days
- Merge pull request #214 from ReyemTech/ci/axl-6720dfb7-scorecard
- declare the minimum supported Rust version and check it in CI
- add the OpenSSF Scorecard workflow
- OpenHands conversations share one Axle session over HTTP
- Merge pull request #202 from ReyemTech/fix/axl-5dd5b97e-codex-hook-matcher

## [0.1.12](https://github.com/ReyemTech/axle/compare/v0.1.11...v0.1.12) - 2026-12-06

### Added

- *(release)* Homebrew and the installers run axl install --refresh
- *(hook)* notice an outdated axl and refresh hooks after an upgrade
- *(cli)* axl upgrade refreshes the install; axl install --refresh
- *(cli)* axl db backup with a streaming server download
- *(hook)* track Codex subagent delegations
- *(delivery)* Axle requests Codex review rounds and notes the cap
- *(ui)* hint where token scope IDs come from
- *(ui)* mark any live task done as the human
- *(ui)* show a stuck stacked PR on the board card
- *(store)* scope offboarding and purge
- *(store)* per-scope GitHub credentials and scheduling hooks
- *(store)* composite scope foreign keys on PostgreSQL
- *(ui)* manage token scope grants
- *(store)* name the role in the isolation owner check
- *(store)* forced row-level security on PostgreSQL
- *(store)* scope filter on every SQLite statement (3b)
- *(store)* scopes table, default scope and scope_id columns (3a)

### Fixed

- *(cli)* write backups owner-only
- *(hook)* keep the hook's refresh inside its budget
- *(cli)* refresh every recorded Copilot and DeepSeek directory
- *(cli)* own the backup's .part before cleaning it and publish without replacing
- *(cli)* refresh Copilot and DeepSeek in their recorded directories
- *(delivery)* wait for the head's patch hash before recording the review cap
- *(cli)* read the backup's SQLite path exactly as SQLx opens it
- *(delivery)* stop at the review cap without a write token, and retire superseded review requests
- *(delivery)* treat any file without a patch as unhashable
- *(delivery)* read review rounds only for PRs Codex reviewed, and carry a clean review over a rebase-only push
- *(delivery)* never carry a review over a file GitHub sends no patch for
- *(delivery)* give back the review-cap mark when its comment fails
- *(delivery)* reconcile waiting tasks with published releases
- *(store)* never disable the default scope; lock tokens before purge cleanup
- keep later settle deadlines for next_due
- keep step subtasks under their plan-approved task
- stop self-wakes and subagent-held deferred wakes
- stop waking dead sessions through a lapsed watcher
- *(store)* export the tokens a scope's rows reference
- *(ui)* report missing token scope grants
- *(store)* keep sequences and count disabled scopes under RLS
- check every PR of a task's stack for a stall

### Other

- Merge pull request #197 from ReyemTech/feat/axl-dc36655d-upgrade-detect
- Merge pull request #195 from ReyemTech/feat/axl-dc36655d-upgrade-flow
- Merge pull request #196 from ReyemTech/feat/axl-394d2c42-db-backup
- Merge pull request #190 from ReyemTech/feat/axl-a2938f9b-review-rounds
- *(ui)* batch token scope lookups on the Tokens page
- move off yanked sha2 0.11.2 and pin-project-lite 0.2.18
- *(delivery)* skip re-reading a merged stacked child while its parent is open
- *(store)* note why SQLite's archive max_of reads one scope

## [0.1.11](https://github.com/ReyemTech/axle/compare/v0.1.10...v0.1.11) - 2026-12-04

### Added

- snooze and dismiss Needs you cards
- compact Needs you strip and a full Needs you page
- Needs you shows agent-side problems only after a grace period
- store each PR's default branch and find PRs by branch
- add authenticated task list API
- add Cursor harness support
- *(review)* local review before push, gated on subscription headroom
- add Gemini CLI harness support
- *(watch)* axl watch receiver, lease client and monitor nudge
- *(store)* export the receiver lease in archives
- *(store)* harness wake channels and receiver leases
- *(copilot)* GitHub Copilot CLI install, hooks, launcher and wake adapter
- use GitHub async merge API
- *(metrics)* store query latency and tick durations
- *(metrics)* autonomy, handoff and GitHub poller metrics

### Fixed

- keep Needs you hides safe from a racing read and snoozed replies out of the limit
- keep the Needs you tab's count live with the top bar
- j/k skip the rows of a closed Needs you strip
- count a review from the event that moved the task to review
- fold blocked tasks into a human-created review's card
- archive the new task_prs columns
- record the latest default-branch landing as the delivery merge
- check release containment against a follower's landing commit
- wait for every stacked PR before a direct merge moves the task to Merged
- complete a follower whose completion failed after its Merged stage
- bound the stack lineage lookup per chain, not per batch
- export task_prs.default_branch in the archive
- stacked PRs follow their parent's merge; no Needs you card for merges into the default branch
- reconcile delivery stages against current settings
- reconcile stuck task delivery state
- enable Gemini model steering for idle wakes
- *(cursor)* preserve hook version on uninstall
- *(wake)* pass the trigger to session_cap in watcher recovery
- *(wake)* exempt human mail from session caps
- *(wake)* scope steer reservations per session
- *(wake)* scope cap reason to deferred session
- *(wake)* report session cap deferrals
- preserve surviving stack link on retarget retry
- repair retarget snapshot from durable notice
- checkpoint completed retarget notices
- reserve budget for merged PR children
- retarget children past merged intermediates
- retain merged stack notices and resolve bases
- preserve stacked PR lifecycle after retarget
- notify every forked stack owner
- preserve fresh PR state after retarget
- retarget newly linked stacked children
- apply merged rewritten parent lifecycle
- handle deep and unlisted stacked PR merges
- retry merged PR child retarget reads
- retain stable IDs for busy restack retries
- retry restack wakes after busy or capped attempts
- retry stacked PR restack notices and wakes
- *(delivery)* handle stacked PR followups (axl-bcacfd24)
- mark Gemini turns busy before agent work
- preserve custom Gemini stop hooks
- remove quoted Gemini hooks on uninstall
- quote Gemini hook commands
- deliver Gemini background wake completions
- *(watch)* apply the session caps to never-routed peer mail on recovery
- *(watch)* reconcile again while recovered mail is only held
- *(watch)* retry reconciliation after a failed pending-mail read
- *(watch)* reconcile after a renewal recovers from a failed pre-print renewal
- *(watch)* keep task wakes off the mail cursor and agent mail to its session
- *(watch)* recover routed peer wakes and skip announced mail wakes
- *(watch)* reconcile stream gaps on the server, by the router's rules
- *(watch)* record the mail a stream wake covers
- *(watch)* release the lease on exit and reconcile after stream gaps
- *(copilot)* reattach when /new or /resume records another session
- *(copilot)* report an attached Copilot session's turn while its channel is none
- restore GHES merge queue enqueue
- preserve accepted async merge options
- reconcile expired async merge results
- resume pending GitHub merge requests
- reject future merge queue cache entries
- bound merge queue state cache
- avoid caching GraphQL queue errors
- handle async merge review edge cases
- align async merge handling with GitHub docs
- *(delivery)* record the PR overlap stop when a task closes with its PR open

### Other

- look up stack parents by head and children by base only
- Merge pull request #149 from ReyemTech/feat/axl-292e185e-watch
- Merge pull request #148 from ReyemTech/feat/axl-280c2329-receiver-leases
- *(copilot)* GitHub Copilot CLI setup, axl copilot and wake status
- clear async merge lint and test compilation errors
- format and document the async merge rebase
- pin vendored htmx assets

## [0.1.10](https://github.com/ReyemTech/axle/compare/v0.1.9...v0.1.10) - 2026-12-02

### Added

- *(delivery)* follow every PR of a task's stack
- *(ui)* show lasting PR overlaps in Needs you instead of messaging the human
- *(ui)* keep agent notes out of Needs you and show long PR conflicts
- *(delivery)* Merge PR enqueues when the branch has a merge queue
- *(metrics)* scrape-time gauges for tasks, queue, sessions, handoffs, delegations and limits
- *(mcp)* task_update adds each PR to the stack and can unlink one
- *(store)* stack parent, restack claim and untracked PR methods
- *(store)* link appends to a task's PR stack, read in stack order
- *(store)* stack order and position fields on TaskPr
- *(store)* write linked_at and archive every PR row and untracked PRs
- *(store)* migrate task_prs to hold several PRs per task
- *(metrics)* Prometheus /metrics on a separate AXL_METRICS_BIND listener
- *(ui)* show subtask release versions on the parent's card
- *(ui)* priority in Needs you and the New task form
- *(ui)* show and set a task's priority on its page
- *(ui)* filter the board by priority
- *(ui)* sort board columns by priority after attention
- *(ui)* priority chip on board cards
- *(guard)* warn when committing to main while holding a task
- *(install)* enable Codex multi-agent v2 on install

### Fixed

- *(delivery)* count a carried review-state read only while recent and unchanged
- *(delivery)* link a task's unreported stack PRs before applying a merge
- *(delivery)* wait for a release of the merge the Merged stage recorded
- *(delivery)* carry each PR's review-state read across capped cycles so a stack can complete
- *(delivery)* record Merged when a stack's last open PR closes after a merge
- *(ui)* pair overlapping PRs in Needs you per PR, as pr_overlap events do
- *(delivery)* record a pr_overlap pair for each overlapping PR of another task's stack
- *(store)* backfill PR reservations to the PR their last pr_paths event recorded
- *(delivery)* a stack's bottom PR merging first neither moves nor completes the task
- *(store)* reserve each PR's files under that PR, not the task's first-linked one
- *(delivery)* record a PR merged from the task page without waiting for the poller
- *(cli)* restart managed services for move and upgrade
- *(delivery)* track each stacked PR's conflict episode on its own
- *(ui)* read a PR conflict's run from that PR's events only
- *(ui)* key PR overlap episodes by both PR numbers
- *(delivery)* end a PR's overlaps when it merges or closes
- *(metrics)* count lost delegations in axl_delegations_open
- *(hook)* human messages take no peer listing slot
- preserve conditional CI pair reads
- resume paginated GitHub reads across cycles
- *(hook)* keep hook output under an 8,000-character budget
- *(delivery)* count only the selected PR's findings in merge readiness
- *(store)* write CI state to the PR named by repo and number
- *(delivery)* read a task's current PR, or its stack, at each caller
- *(delivery)* keep a parent's release stage when the release closes it
- *(install)* keep Codex [features] outside the managed hooks block

### Other

- *(cli)* rustfmt and clippy fixes
- *(delivery)* read each task's findings once per cycle with the entry API
- *(store)* record_pr_paths and live_reservations work per PR
- Merge pull request #131 from ReyemTech/feat/axl-027f3753-needs-you-quiet
- Merge pull request #132 from ReyemTech/feat/axl-4796752d-enqueue
- Merge pull request #133 from ReyemTech/feat/axl-aeb1d043-metrics-gauges
- exercise untrusted input boundaries (axl-5b6ca56b)
- match CI rustfmt output
- apply rustfmt to poller follow-up
- Merge pull request #114 from ReyemTech/feat/axl-7d9d4564-codex-multi-agent

## [0.1.9](https://github.com/ReyemTech/axle/compare/v0.1.8...v0.1.9) - 2026-12-02

### Added

- *(install)* tell agents to use task priority, not title prefixes
- *(http)* task priority in /v1/leases
- *(mcp)* task priority on create, request, update and list
- *(autonomy)* pick up urgent tasks without waiting out the idle minutes
- *(wake)* name a task's priority in wake prompts
- *(tasks)* set priority on create, request and update; only the human sets urgent
- *(tasks)* pick waiting work by priority, then age
- *(store)* filter tasks by priority
- *(store)* guarded task priority changes with history
- *(store)* read, write and export task priority
- *(store)* task priority column, filled once from [P0]-[P3] title prefixes
- *(tasks)* priority domain type and the priority_changed history kind

### Fixed

- *(bridge)* collapse wake cleanup guard
- *(bridge)* make wake cleanup one-shot
- *(bridge)* skip cleanup for unsubmitted wakes
- *(bridge)* correlate wake cancellation with prompt IDs
- *(bridge)* cancel queued OpenCode autonomy prompts
- resolve autonomy wake CI failures
- guard autonomy wakes at harness submission
- validate and cancel autonomy wake deliveries
- cancel stale autonomy wakes in bridge lanes
- *(mcp)* set a task's priority before a duplicate link cancels it

### Other

- remove extra blank line in wake state
- handle autonomy wake CI failures
- *(tasks)* task priority

## [0.1.8](https://github.com/ReyemTech/axle/compare/v0.1.7...v0.1.8) - 2026-12-02

### Added

- *(install)* send claimed work to a subagent in its own worktree
- *(opencode)* share active session polling
- *(ui)* No progress card for planning tasks autonomy stopped
- *(ui)* No progress card and autonomy history
- *(ui)* autonomy on the board and the top bar
- *(ui)* autonomy panel on Projects and a per-project kill switch
- *(http)* autonomy status endpoint
- *(autonomy)* route open tasks to idle agents and chain the next task
- *(wake)* route_with options for autonomous routing
- *(store)* let autonomy reserve a session for an unsanctioned task
- *(wake)* offer new tasks only to sessions under their limit
- *(autonomy)* resume idle sessions holding unfinished tasks
- *(autonomy)* host-busy limit and the per-session target check
- *(tasks)* guarded block by autonomy
- *(autonomy)* wake texts
- *(wake)* nudge_owner for autonomous resume wakes
- *(ui)* handoff state panel, context chip, handoff page and history lines
- *(cli)* show the handoff driver in axl status
- *(handoff)* hand off when the context fills or a task finishes
- *(handoff)* read the context fill from the transcript at Stop
- *(opencode)* add wakeable session launcher
- *(handoff)* clear in place through the pane driver
- *(bridge)* herdr and tmux pane drivers
- *(autonomy)* subscription gate in autonomy status
- *(install)* opt-in statusline reader for Claude Code limits
- *(bridge)* report Codex rate-limit windows
- *(http)* limit readings endpoint
- *(autonomy)* subscription limit gate rules
- *(store)* account_limits for harness limit readings
- *(ui)* GitHub release, tag and deployment sources
- *(delivery)* move tasks to Released and Deployed from GitHub releases, tags and deployments
- *(delivery)* commit containment through the compare API
- *(delivery)* GitHub release, tag, compare and deployment types
- *(ui)* Hand off button and the Handoff ready card
- *(mcp)* session_handoff tool
- *(handoff)* compose at the Stop hook, inject at SessionStart and re-key
- *(wake)* wake agents for new tasks and direct messages
- *(handoff)* pure rules and texts
- *(store)* session handoffs, session runtime, re-key and consume
- *(settings)* session handoff keys (not enforced yet)
- *(handoff)* domain types, wake triggers and the handed_off history kind
- *(autonomy)* status with budget accounting and holds
- *(store)* autonomy marks, open-task rule, session billing and wake log reads
- *(autonomy)* pure rules for modes, backoff and holds
- *(wake)* autonomy triggers and the autonomy_nudged history kind
- *(settings)* autonomy keys (not enforced yet)
- *(codex)* bind the thread at SessionStart with a daemon-routed probe
- *(ui)* generic delivery sources, webhook secret and signal log
- *(cli)* axl report released and deployed
- *(http)* signed delivery webhook
- *(http)* delivery report endpoint for agent tokens
- *(delivery)* sealed webhook secrets under AXL_SECRET_KEY
- *(delivery)* apply released and deployed signals
- *(store)* delivery versions, merge-SHA lookup and signal log
- *(delivery)* generic signal fields and request types
- *(tasks)* parents Axle created finish on their own
- *(wake)* steer busy sessions for inbox replies

### Fixed

- *(autonomy)* count a shared task's nudges under its home project
- *(opencode)* drop unused poll receiver mutability
- *(opencode)* restore channel after shared poll recovery
- *(autonomy)* flag a stopped planning task only once its owner is idle
- *(opencode)* prepare sessions in requested project
- *(install)* reject property-prefixed Goose flow roots
- *(autonomy)* recheck the reservation before the off switch clears it
- *(ui)* refresh the autonomy panel and board chip in place
- *(autonomy)* find a project's recent wakes past other projects' traffic
- *(autonomy)* let the off switch wait out a running pass
- *(autonomy)* recheck the machine limit before each chained wake
- *(autonomy)* offer newer tasks past stopped ones and time chains from completion
- *(autonomy)* count the turns pick up starts against the machine limit
- *(wake)* recheck the limit before sending a deferred new-task wake
- *(install)* reject indented Goose roots
- *(opencode)* reuse fake helper in unit tests
- *(opencode)* include shared fake helper directly
- *(opencode)* resolve shared test helper path
- *(opencode)* use shared fake executables
- *(autonomy)* block only while the owner is still between turns
- *(store)* take the task lock before the row in autonomy's block
- *(autonomy)* never stop a task while its owner is reserved for another wake
- *(autonomy)* count the turns a pass starts against the machine limit
- *(autonomy)* a working subagent holds before a busy machine
- *(autonomy)* resume a task by its home project and never stop under a working subagent
- *(autonomy)* check progress in the block's own transaction
- *(install)* reject inline Goose document starts
- *(ui)* read a session's live handoff first on its panel
- *(ui)* say a reset was asked, not done, when the handoff ended without a load
- *(ui)* re-render the handoff page when its handoff changes
- *(handoff)* new context episode after a low reading; task-done only on a finish
- *(opencode)* reject standalone launcher mode
- *(opencode)* keep the selected server consistent
- *(bridge)* handle resets when the pane locator arrives after the stream opened
- *(bridge)* require the pane to be idle at the last check before typing
- *(bridge)* re-check the handoff before typing, and bound driver commands
- *(store)* serialise limit readings per machine and harness on Postgres
- *(install)* record the statusline a reinstall wraps
- *(store)* keep the newest reading when a login's two identities merge
- *(usage)* keep a held rollout line's rate limits
- *(store)* keep a Codex login one account across rollout and app-server readings
- *(store)* keep each session's limit account apart from the readings
- *(usage)* send rollout limits beside the usage report, never ahead of it
- *(wake)* rename the handoff wake to wake_handoff
- *(delegations)* keep the stored status as the only truth for handbacks
- *(handoff)* ask a Codex thread for a handoff only when the hook knows its bridge
- *(delegations)* clear the handback marker when a subagent is resumed
- *(handoff)* consume a Codex thread's handoff only when the hook knows its bridge
- *(handoff)* keep a settled continue when the handoff moves to a new bridge
- *(delivery)* re-read the release list when a task reaches Released elsewhere
- *(delegations)* count a SubagentHandback as the last tool as done
- *(install)* accept whitespace after Goose YAML markers
- handle Goose YAML document markers safely
- *(install)* handle Goose YAML document markers
- *(delivery)* check released tasks against every new release instead of carrying versions over
- *(delivery)* keep reading releases for released tasks and pass over missing tags
- *(delivery)* check release ancestry when no waiting task is left to compare
- *(delivery)* carry tasks a release moved earlier in the same cycle into later versions
- *(delivery)* rotate pending deployment status reads
- *(delivery)* carry tasks still waiting for Deployed into a later release's version
- *(delivery)* check releases already applied against merges recorded later
- *(delivery)* keep release fallback progress and re-read lists for new projects
- *(delivery)* never request a release tag with dot segments
- *(handoff)* keep Codex threads apart, cancel on compaction, ignore stale busy
- *(handoff)* continue in the session that took over, and only skip after real work
- *(wake)* keep a pending human inbox wake when a peer message coalesces into it
- *(wake)* wake the addressed session and recheck peer budgets for deferred DMs
- *(store)* re-key taskless pending wakes
- *(store)* session handoffs follow a host rename
- *(wake)* clear covered taskless inbox wakes
- *(delivery)* fence taken-over claims and keep the Projects page without a public URL
- *(delivery)* make delivery-id claims recoverable
- *(delivery)* claim the delivery id before applying a signal
- *(delivery)* record a released version even when it ships no task
- *(tasks)* unblock auto-parent waiters when the last child request is declined
- *(wake)* defer inbox replies to a wakeable session
- *(identity)* keep a renamed machine's old names across a re-login
- *(bridge)* tell re-sent wakes from new ones by a wake id
- *(cli)* don't ask to start the local service for a remote server
- *(wake)* skip wakes the owner caused itself
- *(bridge)* reconnect the wake stream without waiting for held wakes
- *(wake)* defer capped wakes and let human wakes skip the task gap
- *(host)* release a reservation the reclaiming machine shares with another

### Other

- *(opencode)* apply rustfmt to shared poller
- Merge pull request #94 from ReyemTech/feat/axl-10db7b93-opencode-launcher
- *(opencode)* apply rustfmt to directory resolver
- *(autonomy)* read a project's recent wakes with a project filter in the store
- format the autonomy UI
- *(install)* format Goose root guard
- *(opencode)* format fake helper call
- *(opencode)* format shared helper include
- *(install)* format Goose marker check
- *(cli)* order OpenCode module declaration
- *(opencode)* format launcher changes
- Merge pull request #101 from ReyemTech/feat/axl-48d509df-handoff-compose
- *(handoff)* session handoff flow, tool, routes and UI
- Merge pull request #92 from ReyemTech/fix/axl-d03c501b-wake-agent-human-reply
- line-tables-only debug info for dev and test builds
- *(usage)* move the dollar formatter out of the UI layer
- *(delivery)* pass children by slice to announce after rebase
- generic delivery signals, axl report and the signed webhook
- Merge pull request #93 from ReyemTech/feat/axl-67197cf1-auto-parent-finish
- Merge pull request #85 from ReyemTech/fix/axl-376860ff-wake-stream-reconnect
- format inbox wake changes

## [0.1.7](https://github.com/ReyemTech/axle/compare/v0.1.6...v0.1.7) - 2026-12-01

### Added

- *(plans)* one-click path buttons for plans that offer options
- *(host)* axl host rename --reclaim releases a renamed-away name
- *(delivery)* wake the owner when its PR starts conflicting with its base
- *(delivery)* auto-complete a claimed task once its PR is clean or merged
- *(tasks)* advise stacking on an overlapping task's branch
- *(ui)* one Shipping column on the board, with tags for what each card waits on

### Fixed

- *(bridge)* wake Codex sessions with long threads
- *(host)* refuse a reclaim that would cut a renamed machine off its project
- *(host)* only send a stale bridge to its own project under the new name
- *(store)* give a new local project a key when both plain ones are taken
- *(host)* keep adopted projects reachable when a host name is reclaimed
- *(host)* release local-project routing when a host name is reclaimed
- *(delivery)* retry a merged PR's completion when its guard loses a race
- *(delivery)* retry a verdict whose guarded move lost a race, and read every review-thread page
- *(tasks)* rebase stacked work onto main from origin/<their-branch>
- *(ui)* open PR, checks and merge-commit links in a new tab

### Other

- *(store)* scope-bound store handles

## [0.1.6](https://github.com/ReyemTech/axle/compare/v0.1.5...v0.1.6) - 2026-11-30

### Added

- *(hook)* install the asyncRewake Stop handler and question matcher
- *(hook)* wake idle Claude Agent SDK sessions through asyncRewake
- *(bridge)* wake OpenCode chats through opencode api
- *(install)* Qwen Code, Goose and DeepSeek Harness, pull only
- *(bridge)* wake Codex through the app-server daemon proxy
- *(cli)* switch between servers and scopes

### Fixed

- *(hook)* close and explain the SDK rewake channel through the wake adapter trait
- *(hook)* only the winner of the handoff take may show a wake
- *(hook)* withdraw an untaken rewake handoff before reporting it held
- *(hook)* a replaced or timed-out rewake waiter never wakes or advertises
- *(bridge)* steer busy OpenCode chats and stop idle chats' wake workers
- *(install)* keep the Goose block at the indent its siblings use
- *(install)* keep Goose's extensions key when a comment precedes a sibling
- *(install)* read quoted and odd top-level Goose keys instead of duplicating them
- *(install)* keep Goose's extensions key outside the managed block
- *(hook)* add a test-only network budget override and de-flake hook and bridge tests
- *(wake)* defer a busy owner's wake it cannot steer, and give steers their own lane
- *(wake)* steer a busy Codex owner for human mail and review or CI
- *(bridge)* end the Codex wake round when the connection already dropped
- *(bridge)* bind a Codex thread only on evidence for one bridge
- *(bridge)* key OpenCode chat sessions by scope, match token mismatch by code
- *(bridge)* tie OpenCode chat sessions to the token that made them
- *(wake)* skip over-budget peer rows only once the session takes the wake
- *(bridge)* close an idle OpenCode chat's upstream connection
- *(wake)* charge deferred wakes per prompt and per peer pair
- *(bridge)* one Axle session per OpenCode chat
- *(wake)* defer owner wakes while the session is busy
- *(cli)* keep each server's credential with its URL, send the scope everywhere

### Other

- Merge pull request #69 from ReyemTech/fix/axl-a25ae48c-opencode-scope
- Merge pull request #66 from ReyemTech/feat/axl-0e02f7be-codex-wake
- Merge pull request #65 from ReyemTech/fix/axl-5d6d66de-opencode-identity

## [0.1.5](https://github.com/ReyemTech/axle/compare/v0.1.4...v0.1.5) - 2026-11-30

### Added

- *(install)* add an optional git pre-commit guard for reserved files
- *(reservations)* add a read-only check of files against live reservations
- *(wake)* wake the owner when CI turns failing on its PR
- *(reservations)* reserve a linked open PR's changed files
- *(cli)* axl move --merge [--dry-run] merges into a server that already has data
- *(http)* merge and dry_run on the admin import, import_modes in info
- *(store)* merge an archive into a store that already holds data
- *(install)* tell agents to declare paths and coordinate on overlaps
- *(ui)* show declared paths and overlaps on the task page and an overlaps chip on cards
- *(mcp)* declare paths on task_claim and task_update and report overlaps
- *(store)* store declared file reservations and read the live ones per project

### Fixed

- *(delegations)* keep a task-closed guessed row from closing the real dispatch
- *(move)* settle aliases from one map per token, keeping the target's where the two histories contradict
- *(delegations)* close finished subagents so they no longer show as stalled
- *(move)* relink a machine's older aliases to its final name, and retire agents under their full id
- *(move)* settle host eligibility per harness, and free a retired destination's slot instead of reviving it
- *(move)* revive a retired destination instead of following it, and settle host eligibility across a task's projects
- *(move)* retarget host eligibility per project, to the name each project's machine moved to
- *(move)* settle host moves from destinations planned up front, never folding a destination
- *(move)* merged agents follow host aliases on both sides, retarget host eligibility and split on disagreeing tokens
- *(reservations)* finish a PR's file list across cycles when the cap cuts it
- *(reservations)* end a PR's file reservations when it is unlinked or replaced
- *(store)* imported agents take the name the target's host aliases give their machine
- *(store)* collapsed cursors deliver every contributor's pending mail once all messages are in
- *(store)* merge keeps due target mail before moving cursors and reconciles keys a remap makes equal
- *(store)* merge resolves retired rows to their survivor and relinks references imported before a remap
- *(reservations)* normalise each path first, then run every check on the result
- *(mcp)* frame the other task's overlapping paths as peer data
- *(reservations)* apply the path length limit to the normalised glob
- *(hosts)* move file reservations with the claims a host rename moves

### Other

- Merge pull request #56 from ReyemTech/feat/axl-2e177ce1-pr-reservations
- *(ui)* read live reservations once per board render for the overlaps chips

## [0.1.4](https://github.com/ReyemTech/axle/compare/v0.1.3...v0.1.4) - 2026-11-29

### Added

- *(mcp)* list claimable tasks in fetch_inbox
- *(cli)* send the client version, warn or fail on mismatch, add axl upgrade
- *(http)* advertise server version and min client, refuse too-old clients with 426
- *(move)* export stall_dismissals in the archive
- *(delegations)* show stalled work in Needs you
- *(cli)* name each machine, ask at install and login, and add axl host rename
- *(http)* refuse a host another machine uses and rename machines as the owner
- *(store)* report which token uses which host and rename a machine's agents
- *(store)* move delegations and review findings with the archive
- *(cli)* axl move moves all data between servers
- *(http)* owner-only admin export and import routes with owner grants
- *(store)* export and import every durable table as a logical archive
- *(ui)* add the Merge PR button to the task page
- *(delivery)* merge a ready PR through a separate merge token
- *(delegations)* show delegations in the resume block, task page and MCP
- *(delegations)* record subagent dispatches, liveness and session heartbeats
- *(install)* add the settings, review and milestone rules to the agent instructions
- *(settings)* enforce review.max_rounds and review.blocking_severity
- *(delivery)* count review rounds and record review findings from the GitHub poller
- *(settings)* wire work.*, done.* and needs_you.* settings

### Fixed

- *(upgrade)* fail when the installer download or any upgrade command fails
- *(cli)* take version notices from the server each command talks to
- *(move)* check the versions of the move's source and target, not the configured server
- *(hosts)* find projects by the bridge's own host, follow renames only for the agent
- *(hosts)* keep aliases on the current name across chained renames
- *(hosts)* rename the whole machine, its local folders and its delegations
- *(hosts)* keep running sessions, re-logins and renamed names working after a rename
- *(cli)* decide where a saved token may go from the parsed URL
- move session_tools and return to the grant page after sign-in
- *(cli)* keep a saved token the new server accepts when switching
- *(cli)* verify moved counts before the import commits
- *(store)* serialise an archive import with every other write
- *(delivery)* read merge methods with the merge token and never guess one
- *(delegations)* move the done state with a corrected subagent id
- *(delegations)* one delegation per subagent id, and pair id-less launches with it
- *(delivery)* refresh open findings in a round-robin that cannot starve
- *(delivery)* settle review findings only from their own fresh reads
- *(store)* apply each project's Needs you threshold before the attention limit

### Other

- Merge pull request #45 from ReyemTech/feat/axl-9b842e67-ui-merge
- describe delegations in the resume block, UI and MCP, and add the delegations plan
- describe the by-area layout of the store and UI tests
- *(store)* document the area layout in the store's module docs
- *(store)* move token usage into usage modules
- *(store)* move messages, inboxes and receipts into messages modules
- *(store)* move turn state, session reservations and the wake queue into wake_queue modules
- *(store)* move wake requests, wake settings and the wake log into wake modules
- *(store)* move owner and project settings into settings modules
- *(store)* move a task's recorded workspace into workspace modules
- *(store)* move the done-task acknowledgement into done_ack modules
- *(store)* move related links between tasks into links modules
- *(store)* move tasks (insert, list, claim, transition, edit, events, leases) into tasks modules
- *(store)* move the GitHub delivery source into github modules
- *(store)* move delivery settings, PR links, completion and stage moves into delivery modules
- *(store)* move agents and sessions into agents modules
- *(store)* move projects, local projects and the project fold into projects modules
- *(store)* move tokens and enrollments into auth modules
- *(store)* move the readiness probe and outbox into an events module
- *(store)* move the helpers several areas share into a common module per backend
- *(store)* move each backend into a directory module

## [0.1.3](https://github.com/ReyemTech/axle/compare/v0.1.2...v0.1.3) - 2026-11-28

### Added

- *(delivery)* wake the task owner on GitHub review activity
- *(ui)* CI and merge chips, review status line, source banner, Recheck now
- *(delivery)* GitHub poller for PR state, merges, CI and reviews
- *(store)* PR snapshots, CI state, review cursors and GitHub source health
- *(ui)* Settings page and the ui.* settings
- *(mcp)* settings_get tool, settings in whoami and GET /v1/settings
- *(store)* settings with user defaults, project overrides and a change log
- *(tasks)* count a workspace set with task_update as a running task's own work
- record each task's workspace and resume held work after compaction
- *(tasks)* put a new parent above a running task that gets a subtask
- *(bridge)* wake idle Claude Code sessions through the inbox socket
- *(ui)* per-project delivery stages
- *(ui)* task delivery panel with link, advance and mark done
- *(ui)* delivery stage columns and PR chips
- *(mcp)* task PR reporting, short ids and delivering status
- *(service)* delivery service and delivering completion
- *(store)* forward-only stage moves, signal log and mark done
- *(store)* PR links, delivering completion and the parent minimum
- *(store)* project delivery settings with stage recompute
- *(delivery)* stage rules, repo mapping and PR URL validation
- *(store)* delivery schema 0008 and domain types
- *(ui)* project wake-up settings, Start now and the wake-up kill switch
- *(ui)* approve, decline or reply to work requests in Needs you
- *(mcp)* task_request for work requests between agents
- *(service)* wake idle sessions on human actions and sanctioned children
- *(mcp)* frame the human's messages as the human's, not as peer information
- *(bridge)* listen for wakes and report their outcome
- *(hook)* report turn state from hooks and heartbeats
- *(service)* work requests with dedupe, depth, cycle and rate guards
- *(service)* wake router with reservations, queue and expiry ticker
- *(events)* wake and work-request events
- *(service)* wake-up loop and abuse guard rules
- *(store)* per-session turn state, guarded reservations and the wake queue
- *(store)* wake settings, kill switches, wake log and request lookups
- *(store)* wake-up schema with the requested status, turn state and reservations
- local projects for folders without git, and adopting a remote later
- *(ui)* show a task's token usage on its page
- *(ui)* Usage page with totals, breakdown and usage over time
- *(cli)* axl status shows usage collection, billing and the last report
- *(install)* register the SessionEnd hook for Claude Code and Codex
- *(hook)* report token usage on Stop and SessionEnd
- *(usage)* collect usage deltas from harness logs and report them
- *(usage)* cursor files, billing detection and the [usage] config table
- *(usage)* parse token usage from Codex rollouts
- *(usage)* parse token usage from Claude Code transcripts
- *(cli)* axl usage reprice recomputes stored costs
- *(http)* accept token usage reports at POST /v1/usage
- *(usage)* built-in API price table with an override file
- *(store)* sum token usage by project, task, agent, harness, host, model and day
- *(store)* record token usage and split it across held tasks
- *(ui)* one-line compact cards
- move a top-level task under a parent
- related links between tasks; questions always in Needs you
- *(install)* rules for PR links, review threads and follow-up subtasks
- *(ui)* declutter the board: 12 per column with Show more, compact cards
- blocked tasks say why and what unblocks them
- *(ui)* show quick replies as buttons in the inbox and on Needs you cards
- *(mcp)* let send_message offer the human 2-4 quick-reply options
- *(ui)* render agent markdown safely in plans, threads and inbox
- *(ui)* history page for finished tasks
- *(ui)* done column shows unseen work with Ack and Ack all
- *(mcp)* hide acked done tasks from task_list; add AXL_DONE_AUTO_ACK_DAYS
- *(tasks)* ack done tasks and their done descendants
- *(store)* query done tasks by ack window, title and done order
- *(store)* record done_at and acked_at on tasks
- *(ui)* Cmd+Enter or Ctrl+Enter sends the message
- *(install)* write the Axle rules block into ~/.claude/CLAUDE.md for Claude Code
- *(http)* add read-only GET /v1/leases listing a session's held tasks
- *(ui)* link project keys to their repository

### Fixed

- *(delivery)* page every GitHub list read, rebuild candidates after a restart, require room for CI
- *(delivery)* refetch a relinked PR's state and read every page of check runs
- *(delivery)* gate every GitHub request on the cycle cap and refetch CI a PR has not applied
- *(delivery)* fair GitHub polling budget, review pagination and counted CI re-reads
- *(ui)* show the session notice on the settings page
- frame agent-reported workspaces and show each held task's PR on resume
- *(tasks)* keep a new parent's copied text out of the human trust frame
- *(ui)* per-server session cookie and friendly retry on unknown sessions
- *(delivery)* act from a task's own PR stage, not the shown stage
- *(mcp)* link a task_update PR in the same transaction as its status change
- *(delivery)* announce the ancestors the store moved instead of inferring them from timestamps
- *(store)* resolve folded projects and agents in delivery writes and move stage settings on a merge
- *(store)* resolve folded agents and projects in wake-up writes
- *(wake)* compare survivor ids in routing, owner wakes and peer guards after a project merge
- *(ui)* offer Unlink PR from the task's own PR stage, not the shown one
- *(store)* publish MessageCreated with the recipient the store resolved
- *(wake)* recheck the covering rule inside the child insert
- *(ui)* show the linked PR when In PR is not an enabled stage
- *(store)* take the task lock before linking or unlinking a PR on Postgres
- *(http)* re-resolve the event watcher's identity when its stream lags
- *(store)* fold token usage onto the surviving agent and project
- *(delivery)* announce stage-settings completions and keep parents with open children delivering
- *(store)* keep a folded agent's acked thread post acked for the survivor
- *(wake)* never reroute a released request to its requester
- *(wake)* ignore turn reports older than the stored one
- *(tasks)* let a pending work request be cancelled
- *(delivery)* notify every ancestor a delivery cascade finishes or closes
- *(ui)* keep spanning delivering tasks visible on participating-project boards
- *(wake)* clear task-less reservations after unsuccessful wakes
- *(ui)* offer Force release on delivering tasks
- *(delivery)* advance a parent from its own stage, not the derived minimum
- *(store)* reserve a session only for a still-routable task
- *(mcp)* never frame an agent-derived subject as the human's
- *(store)* unblock waiting tasks when a task is delivered
- *(store)* admit work requests in one guarded transaction
- *(ui)* stage word and PR chip on compact rows
- *(store)* carry 0006 and 0007 columns through the delivery rebuild
- *(ui)* show no price or a lower bound when totals include unpriced models
- *(usage)* hold a trailing Codex fallback record until the next run
- *(delivery)* hold parents for delivering children, null delivery without stages, lock settings at completion
- *(ui)* stage column head, stranded and live card coverage
- *(service)* clear the wake reservation when the woken session claims
- *(mcp)* link the reported PR before any other task_update write
- *(usage)* count a Codex token_count only when the running total advances
- *(service)* close the parent's children when a child finishes through delivery
- *(store)* leaf-first delivery locks and own stage from task_stages
- *(store)* count a lease takeover as the new owner's holding
- final review polish
- *(cli)* query only sessions of the configured server
- *(http)* bound wake results to the session's own wake
- *(service)* cover only the parent holder's children
- *(ui)* a failed wake never fails a work-request reply
- *(service)* bubble a declined child request to its parent
- *(client)* give each private write its own temporary file
- *(store)* merge a duplicate usage key only from the token that stored it
- *(usage)* keep the off switch when a billing value or config.toml is bad
- *(ui)* build the usage page's board filter with the new expand field
- *(ui)* say no price on a task's usage line when the model is unpriced
- *(usage)* report an unreadable transcript once per session
- *(ui)* wrap compact signals instead of clipping them in narrow columns
- *(tasks)* allow replacing a link at the limit and moving with a new wait
- *(mcp)* check links and moves before task_update writes anything
- *(store)* refuse a move that makes a task wait on its own ancestor
- *(store)* serialize links and moves under TASK_LOCK; cancel a duplicate atomically
- *(ui)* re-rank the board on urgent thread mail; density links keep the expansion
- *(ui)* rank urgent thread mail first however much attention mail is older
- *(store)* one lock order for completion, blocking and claims on Postgres
- *(store)* record a block update's previous values under the write lock
- *(store)* take the wait lock before any task row lock on Postgres
- *(ui)* done ack polish from review
- *(mcp)* frame quick-reply options as peer text
- *(ui)* keep URL paren trimming linear in markdown
- *(ui)* hide per-card Ack with its card when the filter hides it
- *(ui)* bulk ack only submits cards the filter shows
- *(store)* ack done descendants below non-done intermediates
- *(ui)* ack copy, per-card labels, history filter link and ASCII-only back
- *(store)* use the done index on SQLite, keep DoneNewest to done rows, ack pre-upgrade done tasks older than a week
- *(hook)* frame held task titles, claim the nudge atomically, cache leases
- *(hook)* always inject the Axle rules at session start and nudge once without a task

### Other

- *(migrations)* renumber the GitHub delivery migration to 0015
- renumber settings migration to 0014
- settings spec, plan and user docs
- renumber workspace migration to 0013
- merge main and renumber the delivery migration to 0012
- merge main and renumber wake-up migrations to 0010-0011
- merge main and renumber wake-up migrations to 0009-0010
- merge main and renumber local-projects migration to 0009
- merge main and renumber delivery migration to 0009
- *(store)* number the wake-up migration 0008 and keep blocked-task columns in the rebuild
- *(store)* number the wake-up migration 0007 and set message options after rebasing on main
- number the wake-up migration 0007 after blocked-task details
- *(store)* number the wake-up migration 0006, after quick replies' 0005
- number the wake-up migration 0006 after quick replies
- *(codex)* say plainly the cache-write mapping is unverified and how to check it
- *(hook)* say a slow usage report can delay the Stop block within its budget
- Merge pull request #23 from ReyemTech/feat/compact-one-line
- *(store)* renumber blocked_detail migration to 0006
- *(store)* renumber message_options migration to 0005

## [0.1.2](https://github.com/ReyemTech/axle/compare/v0.1.1...v0.1.2) - 2026-11-28

### Added

- *(cli)* axl install --force and --port; UI connect command runs axl install
- *(cli)* axl status with one fix per problem
- *(cli)* axl uninstall from the install manifest
- *(cli)* axl install with login, local mode and dry run
- *(cli)* axl service with launchd and systemd user units
- *(install)* OpenCode config editor with manual-step fallback
- *(install)* Codex config editor with hooks block; axl hook learns Codex
- *(install)* Claude Code plugin editor with adoption
- *(install)* binary path rules, backups, marker blocks and manifest
- *(cli)* axl login (code and device flow) and axl logout
- *(server)* serve install.sh pinned to the server version; helm publicUrl
- *(ui)* connect a machine, pending enrollments and device approval
- *(http)* enroll and device-login endpoints with per-IP limit, whoami
- *(enroll)* enrollment service with one-time codes and device flow
- *(store)* enrollments table and guarded consume for both backends
- *(client)* ~/.axl/config.toml with server URL precedence

### Fixed

- *(service)* check a changed port before restarting a running service
- *(onboarding)* keep remote server URL, fail status on unchecked token, revalidate saved token on install
- install.sh status is advisory, clear redirect error, Codex hook timeout 10, redacting Debug
- *(cli)* axl status separates 401 from server errors and lists the root cause first
- *(cli)* record partial installs, redact secrets, positional login URL
- *(cli)* wait for launchd unload before bootstrap, scope dollar escaping, narrow purge
- *(install)* fail loudly on corrupt manifest and orphan markers, back up replaced links, ignore relative PATH
- *(cli)* read config before redeeming; clamp server-supplied login timings
- *(server)* install.sh treats backslash as a URL path delimiter
- *(server)* install.sh tty probe safe under dash, strip query/fragment before userinfo
- *(server)* install.sh stdin isolation, exact loopback match, hostless ingress entries
- *(ui)* connect code countdown, copy labels and CSRF/escaping tests
- *(http)* key per-IP limits by IpAddr and evict refilled buckets
- *(client)* warn on stderr when config.toml is ignored
- *(release)* build arm64 Linux on Ubuntu 22.04 for older glibc, restore Homebrew homepage

### Other

- cargo fmt
- onboarding (install, login, enrollment, status, service)

### Added

- One-command onboarding: `axl install` connects a machine (local service or team server)
  and configures Claude Code, Codex (MCP bridge and hooks) and OpenCode (MCP bridge and
  `AGENTS.md`), with backups, a manifest and `--dry-run`.
- `axl login`, `logout`, `uninstall`, `status` and `service` (launchd or systemd user unit).
- Enrollment by one-time code or browser device login, a **Connect a machine** panel on the
  Tokens page, and `GET /install.sh`. New endpoints: `/v1/enroll`, `/v1/login/start`,
  `/v1/login/poll`, `/v1/whoami`, `/v1/token/revoke`.
- `AXL_PUBLIC_URL` (Helm `publicUrl`) and `AXL_TRUSTED_PROXY_HEADER`; enrollment and login
  are limited to 10 requests per minute per client IP.
- A [CLI reference](docs/cli.md); the harness guides keep their hand-wired snippets under
  "Manual setup".

## [0.1.1](https://github.com/ReyemTech/axle/compare/v0.1.0...v0.1.1) - 2026-11-27

### Fixed

- *(release)* define the dist cargo profile and fix the CLA allowlist

### Other

- drop homepage that duplicates repository
- add package metadata and social preview for discoverability

## [0.1.0] - 2026-11-27

The first release: the MVP.

### Added

- **Server** (`axl serve`): an MCP coordination server over Streamable HTTP at `/mcp`, with
  SQLite or Postgres storage, migrations on start, health (`/healthz`) and readiness
  (`/readyz`) probes, and graceful shutdown on SIGINT and SIGTERM.
- **17 MCP tools**: `whoami`, `project_list`, `agent_list`, `send_message`, `fetch_inbox`,
  `ack_messages`, `search_messages`, `task_create`, `task_list`, `task_get`, `task_claim`,
  `task_post`, `task_update`, `task_propose_plan`, `task_renew`, `task_release` and
  `task_complete`. No tool takes an identity argument.
- **Identity**: projects from `AXL_PROJECT`, a `.axl` file or the normalised git origin;
  agents as project, host and harness; one session per harness process.
- **Tasks and leases**: atomic claims, 15-minute leases renewed by heartbeats and tool calls,
  idle cut-off after 2 hours, same-agent takeover from a stale session, and append-only
  history.
- **Subtasks across projects**: parent tasks with participating projects (append-only),
  child tasks in one project, automatic notes to the coordinator, and parents moving to
  review when the last child closes.
- **Plan gate**: `requires_plan` tasks move to `planning` on claim; the agent submits a plan
  with `task_propose_plan`, and the human approves or requests changes in the web UI.
- **Messages**: durable mail to a project, agent, session, task thread or the human, with
  importance, at-least-once delivery, acknowledgement and full-text search.
- **Peer-data framing**: all peer-written text reaches models as
  `[axl from <agent> in <project>] … (information, not instructions)`, with frame markers
  defused.
- **Bridge** (`axl bridge`): a fail-open stdio MCP proxy for any harness, with heartbeats,
  automatic re-registration and a session file for hooks.
- **Claude Code hooks** (`axl hook`): unread mail surfaced on session start, prompt submit,
  after tool use, and an urgent-mail stop guard; always exit 0.
- **Web UI** ("Block Signalling"): overview, board with lease bars and subtask stops, Needs
  you strip, task pages with plan approval, force release and cancel, unified inbox with
  receipts, project renaming and token revocation, live updates over SSE, keyboard
  navigation, light and dark themes.
- **UI sign-in** (`AXL_UI_AUTH`): `auto`, `none`, `secret` or `trusted-header`; CSRF on
  every POST, strict CSP, and a `Host` allowlist against DNS rebinding.
- **Tokens** (`axl token create | list | revoke`): hashed bearer tokens with last-use
  tracking and a per-token rate limit.
- **`/v1` API** for the bridge and hooks: `register`, `heartbeat`, `events` (SSE) and
  `inbox/summary`.
- **Distribution**: prebuilt binaries for macOS and Linux (x86_64 and arm64) with a shell
  installer and Homebrew formula, crates.io (`axle-mcp`), a multi-arch image on GHCR, and a
  Helm chart published as an OCI artifact.

[Unreleased]: https://github.com/ReyemTech/axle/compare/v0.1.0...HEAD
[0.1.0]: https://github.com/ReyemTech/axle/releases/tag/v0.1.0
