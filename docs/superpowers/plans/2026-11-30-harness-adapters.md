# Harness adapters Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:executing-plans to implement
> this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Axle supports every harness Concord supports. For each one that means:
- an installer;
- an identity source that keeps separate chats separate;
- delivery during a busy turn wherever the harness allows it;
- an idle wake wherever a mechanism is verified;
- otherwise a fail-closed fallback to pull at the next turn, shown in `axl status`.

**Architecture:** A generalised two-part `WakeAdapter`:
- a factory with a version `Gate`;
- a long-lived `WakeSession` with `probe`, `start`, `steer` and `closed`, reporting turn
  and read events through a sink.

Around it: a per-channel `wake.json` union, a receiver lease for monitor adapters,
per-request identity in the bridge, a static support catalog, and an `Installer` trait with
one file per harness.

**Spec:** [`docs/superpowers/specs/2026-11-30-harness-adapters-design.md`](../specs/2026-11-30-harness-adapters-design.md).
**Research:** [`docs/superpowers/specs/2026-11-30-harness-adapters-research.md`](../specs/2026-11-30-harness-adapters-research.md).

## Global Constraints

**Branches and PRs.** One PR per task, branch `feat/<axl-short-id>-<slug>`. At most 2
harness builds run at once.

**Merge order.**
- Task 1a merges before any task that uses the new trait (tasks 3, 4, 5, 6, 9).
- Tasks 2, 7 and 8 need only the `Installer` trait from Task 1a.
- Task 6's shared PR merges before its per-harness PRs.
- Task 1b merges whenever the scoped-storage queue reaches it. No other task waits on it.
  Until it lands, tasks 5 and 6 report `wake: none`.

**Store.**
- Only Task 1b touches `src/store/` or `migrations/`, with one migration
  `YYYYMMDDHHMM_harness_channels.sql` in both directories, stamped when written.
- It queues behind the scoped-storage PRs and is stacked with `gh stack`. Rebase only the
  head of the queue.
- Task 1a's receiver lease is in memory on the server (single replica).
- New store methods follow AGENTS.md and get `store_matrix!` tests.

**Steering.**
- Only human mail, and review or CI wakes on a task the session owns, may steer.
- The server sets `steer_ok` from the trigger. Peer mail waits for the turn to end.

**Pull-only harnesses.**
- Hermes, OpenClaw and DeepSeek run one MCP process for every chat and give no per-request
  id.
- They are never merged into one session and never woken.
- `axl status` shows them as "pull only", with a note to revisit.

**File layout.**
- One file per harness: `src/install/<harness>.rs`, `src/bridge/adapters/<harness>.rs`,
  `src/hook/format/<harness>.rs` (when needed), `docs/harnesses/<harness>.md`,
  `tests/install_<harness>.rs`, `tests/adapter_<harness>.rs`.
- Shared modules change only in Task 1 and Task 6's shared PR.

**Hooks and adapters.**
- Fail open. A hook never blocks or loops a harness. An adapter failure means `wake: none`
  and pull.
- Fail closed on versions. An unknown version, a failed probe, or "method not found" turns
  the channel off and never makes Axle guess.

**Identity and secrets.**
- Identity is never a tool argument.
- Native session ids are hashed before leaving `~/.axl/sessions/`.
- Tokens stay in 0600 files and are redacted in `Debug`.

**Installers.**
- Timestamped backups, manifest entries and adoption of hand-made entries.
- `NeedsManual` with the snippet when a file cannot be parsed.
- Uninstall removes only what the manifest lists.
- Any change to a harness's own behaviour, such as Codex remote control, needs an explicit
  yes or a flag.

**Docs, commits, merging.**
- User docs (`docs/harnesses/*.md`, `docs/cli.md`, `docs/configuration.md`) change in the
  same PR.
- Conventional commits. No AI or tool attribution.
- The owner merges.

**Verification.** Each harness PR records one manual live smoke test: an idle session wakes
within 5 s, 3 out of 3 times, or the PR says why it cannot.

## Review Focus

1. **Fail closed.** No path starts or steers a turn on a harness whose gate is not
   `Supported`, or under an embedding host that owns the writer
   (`gate_unsupported_means_none`, `codex_refuses_under_conductor`).
2. **No double delivery.** The receiver lease has exactly one winner, in memory (1a,
   `memory_lease_one_winner`) and in the store (1b, `claim_receiver_one_winner`). A steer
   that loses a race starts at most once.
3. **Steer only where the owner allowed it.** Peer mail never steers
   (`steer_refused_for_peer_mail`).
4. **Read means evidence.** No read row is written without a `ReadEvidence`, and a test
   pins that time alone never marks a wake read (`read_needs_evidence`).
5. **Identity.** OpenCode chats behind one bridge get distinct sessions, and a request
   without metadata keeps today's session (`opencode_meta_splits_sessions`).
6. **Installers are reversible.** Each harness has a golden round trip: install, second
   install with no change, then uninstall back to the original bytes.
7. **Claude unchanged.** Existing wake and hook tests pass with only renames.

## Tasks

### Task 0 (PR 0): spec and plan — axl-aacd05e3

**Files:** the research report, the design spec, this file.

- [x] Research report (Codex daemon-proxy correction included).
- [x] Spec.
- [x] Plan.
- [x] Owner decisions recorded (steer scope, pull-only shared processes, step 1 split).
- [ ] Owner approval.

### Task 1a (PR 1a): `feat(bridge): generalised wake adapter and Codex daemon-proxy wake` — axl-0e02f7be

No store or migration change. The receiver lease is in memory.

**Files:**
- `src/bridge/wake.rs`, `src/bridge/session_file.rs`, `src/bridge/embedding.rs` (new),
  `src/bridge/adapters/{mod,claude,codex}.rs` (codex new);
- `src/bridge/codex_rpc.rs` (new; WebSocket JSON-RPC over child stdio or `unix://`/`ws://`);
- `src/install/{mod,support,parts,codex}.rs` (support, parts new);
- `src/hook/mod.rs` (session-start Codex record);
- `src/cli/{status,codex}.rs` (codex new);
- `src/domain.rs` (`WakeChannel` variants; only stored values the existing CHECK allows);
- `src/http/v1.rs` and `src/service/` (`attempt`, `steer_ok` from the trigger, `receipt`,
  `read`, `/v1/receiver`);
- `src/service/receiver.rs` (new; the in-memory lease);
- `docs/harnesses/codex.md`, `docs/cli.md`.

**Interfaces:**

```rust
#[async_trait] pub trait WakeAdapter { fn channel(&self) -> WakeChannel; fn gate(&self) -> &Gate;
    async fn open(&self, sink: AdapterSink) -> Result<Box<dyn WakeSession>, OpenError>; }
#[async_trait] pub trait WakeSession { async fn probe(&self) -> TurnProbe;
    async fn start(&self, d: &Delivery) -> Outcome; async fn steer(&self, d: &Delivery, t: &TurnRef) -> Outcome;
    async fn closed(&self); async fn close(self: Box<Self>); }
pub enum Gate { Supported { version: Version }, Unsupported { found: Option<Version>, minimum: Version }, ProbeFailed(String) }
pub enum TurnProbe { Busy(TurnRef), Idle, Unknown }
pub enum Outcome { Accepted { receipt: Option<String> }, Held(String), Refused(String), Failed(String) }
pub enum AdapterEvent { Turn { state: TurnState, exact: bool }, Read { attempt: WakeAttemptId, evidence: ReadEvidence }, Closed(String) }
pub enum ReadEvidence { ModelOutput, TurnCompleted, PromptContainsId, TranscriptEntry }
pub struct WakeFile { pub session_id: SessionId, pub channels: Vec<ChannelRecord> }
pub enum ChannelRecord { ClaudeSocket { socket, token }, CodexAppServer { thread_id, via: CodexVia },
                         CopilotUi { address, session_id }, OpencodeApi { server, session_id } }
pub enum CodexVia { Proxy, Url(String) }
pub fn embedding_host(env: &Env) -> Option<EmbeddingHost>;
pub struct HarnessSupport { harness, binary, minimum, identity, busy, idle, channel }
pub const SUPPORT: &[HarnessSupport];
pub trait Installer { fn harness(&self) -> Harness; fn detect(&self, home: &Path, path_env: Option<&OsStr>) -> Detection;
    fn plan_install(&self, cx: &InstallCtx) -> Result<InstallPlan, EditError>;
    fn plan_uninstall(&self, home: &Path, m: &Manifest) -> Result<Plan, EditError>;
    fn check(&self, home: &Path, m: &Manifest) -> InstallCheck; }
pub struct CodexRpc; impl CodexRpc { async fn proxy(bin: &Path) -> io::Result<Self>; async fn connect(url: &str) -> io::Result<Self>;
    async fn request(&self, method: &str, params: Value) -> Result<Value, RpcError>; fn notifications(&self) -> Receiver<Value>; }
fn steer_ok(trigger: &WakeTrigger, owns_task: bool) -> bool;  // human mail, or review/CI on an owned task
// service (in memory until Task 1b)
pub trait ReceiverLeases: Send + Sync { fn claim(&self, c: ClaimReceiver, now: Timestamp) -> ReceiverClaim;
    fn renew(&self, session: SessionId, receiver: &str, until: Timestamp) -> bool; fn live(&self, session: SessionId, now: Timestamp) -> bool; }
pub struct MemoryLeases;      // impl ReceiverLeases
// CLI
axl codex [args]…        axl install --codex-remote-control
```

**Tests:**
- [ ] `wake_file_reads_legacy_claude_shape`, `wake_file_union_round_trip`,
  `wake_file_ignores_other_session`.
- [ ] `gate_unsupported_means_none`, `gate_probe_failed_means_none`,
  `gate_newer_than_verified_is_supported`.
- [ ] `lifecycle_reopens_after_close`, `lifecycle_backs_off`, `lifecycle_panic_keeps_loop`.
- [ ] `mode_idle_starts`, `mode_busy_steers_when_allowed`, `mode_busy_holds_when_not_allowed`,
  `mode_unknown_starts`.
- [ ] `claude_adapter_unchanged_wire_lines` (the existing wire tests, moved).
- [ ] `codex_handshake_sends_experimental_api`, `codex_resume_then_start`,
  `codex_steer_uses_expected_turn`, `codex_stale_turn_falls_back_to_start_once`,
  `codex_turn_state_from_notifications`, `codex_method_not_found_closes_channel`.
- [ ] `codex_read_on_model_item_after_user_message`, `codex_read_on_completed_turn`,
  `codex_interrupted_turn_not_read`, `read_needs_evidence`.
- [ ] `codex_refuses_under_conductor`, `codex_refuses_under_t3`.
- [ ] `codex_launcher_forwards_only_config_flags`, `codex_launcher_prefers_unix_socket`.
- [ ] `install_codex_remote_control_needs_consent` (golden), `install_codex_round_trip`.
- [ ] `steer_ok_for_human_mail`, `steer_ok_for_review_on_owned_task`,
  `steer_refused_for_peer_mail`, `peer_mail_waits_for_turn_end`.
- [ ] `memory_lease_one_winner`, `memory_lease_renew_by_holder_only`,
  `memory_lease_takeover_with_replace`, `memory_lease_expires`,
  `memory_lease_empty_after_restart`.
- [ ] `status_harness_rows_text_and_json`, `status_pull_only_row_has_revisit_note`.
- [ ] Live smoke: a plain `codex resume` session, idle, wakes 3 out of 3 times; `axl codex`
  likewise.

### Task 1b (PR 1b): `feat(store): harness wake channels and receiver leases` — subtask of axl-0e02f7be

Queued behind scoped storage, stacked with `gh stack`.

**Files:**
- `migrations/{sqlite,postgres}/<stamp>_harness_channels.sql`;
- `src/store/{mod,wake}.rs`, `src/store/{sqlite,postgres}/{mod,wake}.rs`;
- `tests/common/pausing_store.rs`;
- `src/service/receiver.rs` (the store-backed `ReceiverLeases`; `MemoryLeases` removed).

**Interfaces:**

```rust
async fn claim_receiver(&self, c: ClaimReceiver) -> StoreResult<ReceiverClaim>;
async fn renew_receiver(&self, session: SessionId, receiver: &str, until: Timestamp) -> StoreResult<bool>;
pub struct StoreLeases;       // impl ReceiverLeases over Store
```

**Tests:**
- [ ] `claim_receiver_one_winner`, `renew_receiver_by_holder_only`,
  `receiver_takeover_with_replace`, `receiver_expires` (store_matrix).
- [ ] `migration_widens_wake_channel` (store_matrix_raw), with `tests/migrations.rs`
  passing.
- [ ] `copilot_ui_and_monitor_channels_stored` (store_matrix).
- [ ] The `memory_lease_*` behaviour tests from 1a pass against `StoreLeases`.

### Task 2 (PR 2): `fix(bridge): one session per OpenCode chat` — axl-5d6d66de

**Files:** `src/bridge/{mod,project}.rs`, `src/bridge/natives.rs` (new),
`src/install/support.rs` (row), `docs/harnesses/opencode.md`.

**Interfaces:**

```rust
pub enum SessionSource { Process, RequestMeta(&'static str) }
pub struct NativeMap; impl NativeMap { fn load(path: &Path) -> Self;
    fn session_for(&mut self, native: &str) -> (SessionId, bool /* new */); fn save(&self) -> io::Result<()>; }
fn request_native_id(req: &Value, key: &str) -> Option<String>;
```

**Tests:**
- [ ] `opencode_meta_splits_sessions`, `opencode_missing_meta_keeps_process_session`.
- [ ] `native_ids_hashed_outside_map`, `native_map_persists_across_restart`.
- [ ] `idle_native_session_stops_heartbeat`.
- [ ] Live smoke: two OpenCode chats show as two sessions in `axl status`.

### Task 3 (PR 3): `feat(bridge): OpenCode wake through opencode api` — axl-e1963d8e

**Files:** `src/bridge/adapters/opencode.rs` (new), `src/bridge/opencode_api.rs` (new),
`src/cli/opencode.rs` (new), `src/install/opencode.rs` (check),
`docs/harnesses/opencode.md`, `tests/adapter_opencode.rs`.

**Interfaces:**

```rust
pub type OpencodeRequest = Arc<dyn Fn(Method, &str, Option<String>) -> BoxFuture<'static, Result<String, ApiError>> + Send + Sync>;
pub fn opencode_api_runner(bin: PathBuf, server: Option<String>) -> OpencodeRequest;
pub struct OpencodeAdapter; pub struct OpencodeSession; // probe via GET /api/session/active
pub fn new_session_id() -> String;  // "ses_axl…"
async fn prepare_session(req: &OpencodeRequest, id: &str, dir: &Path, notice: &str) -> Result<(), ApiError>;
axl opencode [args]…
```

**Tests:**
- [ ] `opencode_start_queues`, `opencode_steer_when_active`,
  `opencode_probe_lists_active_as_busy`.
- [ ] `opencode_three_failed_polls_close`.
- [ ] `opencode_launcher_refuses_user_session_flags`,
  `opencode_launcher_prepares_session_and_synthetic`.
- [ ] `opencode_gate_below_2_0_none`.
- [ ] Live smoke: an idle `axl opencode` session wakes 3 out of 3 times.

### Task 4 (PR 4): `feat(hook): Claude Agent SDK hosts wake and pre-question drain` — axl-01953dd5

**Files:** `src/install/claude_code.rs` (hook entries), `src/hook/mod.rs`,
`src/hook/rewake.rs` (new), `src/cli/watch.rs` (`--rewake`, or reuse from Task 6),
`docs/harnesses/claude-code.md`.

**Interfaces:**

```rust
fn hosts_rewake(env: &Env) -> bool;            // CLAUDE_CODE_ENTRYPOINT ∈ {sdk-ts, sdk-py}
fn pre_question_drain(state: &DenyWindow, unread: &[Pointer]) -> Option<HookOutput>;  // once per 2 min
fn prompt_read_evidence(prompt: &str) -> Vec<WakeAttemptId>;
fn transcript_read_evidence(tail: &[u8], candidates: &[WakeAttemptId]) -> Vec<WakeAttemptId>;
axl watch --rewake       // exit 2 with the wake on stderr
```

**Tests:**
- [ ] `rewake_only_in_sdk_hosts`, `rewake_exits_2_with_wake`,
  `rewake_newer_waiter_supersedes_older`.
- [ ] `pre_question_denies_once_per_window`, `pre_question_silent_when_nothing_unread`,
  `pre_question_never_allows_with_updated_input`.
- [ ] `prompt_evidence_marks_read`, `transcript_evidence_needs_assistant_after`.
- [ ] Live smoke: Conductor and T3 Claude chats, idle, woken (or recorded as not woken).

### Task 5 (PR 5): `feat: GitHub Copilot CLI support` — axl-6b8ebd30

**Files:** `src/install/copilot.rs` (new), `src/hook/format/copilot.rs` (new),
`src/bridge/adapters/copilot.rs` (new), `src/bridge/copilot_rpc.rs` (new),
`src/cli/copilot.rs` (new), `src/install/{mod,support}.rs` (registry lines),
`docs/harnesses/copilot-cli.md`, `tests/{install,adapter}_copilot.rs`.

**Interfaces:**

```rust
pub fn encode_frame(msg: &Value) -> Vec<u8>; pub fn decode_frames(buf: &mut BytesMut) -> Result<Vec<Value>, FrameError>;
pub struct CopilotAdapter; pub struct CopilotSession; // connect → session.resume → session.send {mode}
axl copilot [args]…      // --ui-server --port <free>, exports AXL_COPILOT_SERVER
```

**Tests:**
- [ ] `copilot_frame_round_trip`, `copilot_frame_without_length_errors`.
- [ ] `copilot_resume_then_enqueue`, `copilot_steer_immediate`,
  `copilot_busy_from_session_events`.
- [ ] `copilot_below_1_0_100_starts_plain`.
- [ ] `install_copilot_round_trip`, `install_copilot_honours_copilot_home`,
  `install_copilot_invalid_json_needs_manual`.
- [ ] `claude_hook_silent_inside_copilot`.
- [ ] Live smoke: an idle `axl copilot` session wakes 3 out of 3 times; plain `copilot` gets
  hook delivery.

### Task 6 (PRs 6a–6e): `feat: monitor harnesses` — axl-4c05032c

**6a (shared):** `src/cli/watch.rs` (new), `src/bridge/receiver.rs` (new),
`src/hook/nudge.rs` (new).

```rust
axl watch [--once | --rewake] [--session-from-hook]
pub struct ReceiverClient; impl ReceiverClient { async fn claim(&self, replace: bool) -> Result<ReceiverClaim, Rejected>;
    async fn renew(&self) -> Result<bool, Rejected>; }
fn monitor_nudge(payload: &Value, receiver_live: bool, command: &str) -> Option<HookOutput>;  // command: watch_command(session, mode)
```

- [ ] `watch_once_prints_and_exits`, `watch_second_watcher_refused`,
  `watch_exits_when_parent_gone`, `watch_loses_takeover_silently`.
- [ ] `nudge_once_when_no_receiver`, `nudge_never_on_stop_hook_active`.

**6b Gemini, 6c Cursor, 6d Grok, 6e Antigravity:** each adds `src/install/<harness>.rs`,
`src/hook/format/<harness>.rs`, a support row, a doc page, and
`tests/install_<harness>.rs`. Gemini also adds `axl gemini [args]`.

- [ ] `install_<harness>_round_trip` for each of the four.
- [ ] `gemini_settings_inject_set`, `gemini_after_agent_denies_with_wake`,
  `gemini_launcher_gives_first_turn`.
- [ ] `cursor_stop_returns_followup_message`.
- [ ] `grok_plugin_install_trusted`.
- [ ] `antigravity_keeps_gemini_paths_apart`.
- [ ] Live smoke for each harness: an idle session with its watcher running wakes 3 out of
  3 times.

### Task 7 (PRs 7a–7c): `feat: Kiro, Devin and Hermes support` — axl-a7c258d6

**Files:** `src/install/{kiro,devin,hermes}.rs`, `src/hook/format/{kiro,devin}.rs`,
support rows, doc pages, `tests/install_{kiro,devin,hermes}.rs`. Hermes is pull only: MCP
entry and instructions, no hook.

- [ ] `install_kiro_round_trip`, `kiro_has_no_stop_hook`,
  `kiro_prompt_submit_adds_context`.
- [ ] `install_devin_round_trip`, `devin_prompt_submit_additional_context`.
- [ ] `install_hermes_round_trip`, `install_hermes_writes_no_hook`,
  `hermes_bridge_is_pull_only`.
- [ ] Live smoke: Kiro and Devin mail arrives at the next prompt. In Hermes, `fetch_inbox`
  reads mail, and two chats are never reported as one wakeable session.

### Task 8 (PR 8): `feat(install): Qwen, Goose and DeepSeek` — axl-bab2d512

**Files:** `src/install/{qwen,goose,deepseek}.rs`, support rows, doc pages,
`tests/install_{qwen,goose,deepseek}.rs`.

- [ ] `install_qwen_round_trip`, `install_goose_round_trip_warns_comments`,
  `install_deepseek_keeps_other_patches`, `install_deepseek_never_evaluates_js`.
- [ ] `status_pull_only_rows`, `deepseek_bridge_is_pull_only`.
- [ ] Live smoke for each: `fetch_inbox` reads mail inside a turn.

### Task 9 (PRs 9a–9b): `feat: OpenClaw and OpenHands` — axl-1d500a47

**Files:** `src/install/openclaw.rs`, `docs/harnesses/{openclaw,openhands}.md`,
`contrib/openhands/` (image recipe and tool), and the tests.

OpenClaw is pull only: an installer and a support row, with no receiver. The gateway
receiver is described in the research, for later.

- [ ] `install_openclaw_round_trip_backs_up_json5`, `openclaw_bridge_is_pull_only`.
- [ ] `openhands_conversation_sets_session` (contrib test, run by hand).
- [ ] Live smoke: an OpenClaw agent reads mail with `fetch_inbox`; an OpenHands
  conversation registers its own session.
