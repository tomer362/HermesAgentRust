# Background review depth parity

Upstream reference: `NousResearch/hermes-agent@403e21026342e4fb5856fee10926213e10b9e678`
(read-only checkout at `/Users/rachelbernadsky/tmp/hermes-agent-upstream`).

Upstream sources inspected: `agent/background_review.py` (input budget, tool whitelist,
reasoning-effort routing/notice, notification summaries, fork creation), `agent/turn_finalizer.py`,
`agent/review_signals.py`, `gateway/run_turn_runner.py`, `tui_gateway/agent_factory.py`,
`hermes_cli/config_defaults.py`, `locales/en.yaml`, `tools/file_tools.py`,
`tools/skill_manager_guards.py`, `agent/memory_tool.py`, and upstream tests
`tests/agent/test_background_review*.py`, `test_memory_review_grounding.py`,
`tests/tools/test_skill_manager_tool.py`, `tests/tools/test_file_read_guards.py`.

This slice extends the existing post-turn review port in
`crates/gateway/src/background_review.rs` without changing memory/skill write gates or
existing cadence/routing behavior. Memory-provider surfaces are covered in
`docs/parity/MEMORY_PROVIDERS_PARITY.md`.

## Implemented

- **Read-before-write through `read_file`**: review forks can read profile/configured/external
  and trusted project skill files via `read_file` (absolute paths or profile/skill-root relative
  paths), using `SkillsTool`'s catalog, no-follow traversal and `read_file`'s bounded page
  renderer. Complete full-file reads (`offset == 1`, not truncated, not binary, no error)
  register the matching `skill_manage` read key; partial/offset reads do not. Non-skill profile
  files (`.env`, `config.yaml`, etc.) remain unreachable from the review workspace.
- **`auxiliary.background_review.max_input_tokens`**: parsed in `AuxiliaryTaskSettings` and
  `ReviewConfig`; `turn_runtime` enforces an aggregate input-token cap via
  `TurnLimits.max_input_tokens` and `TurnError::InputBudget` before the next provider call,
  counting provider-reported input/cache tokens across retries and tool iterations. Resolution
  mirrors upstream: explicit `>0` wins, `<=0` disables, unset/malformed derives 75% of the
  resolved review context window (config override or known model table), capped at 600k with a
  120k fallback when unknown. Budget-stopped reviews still record usage and summarize committed
  writes.
- **`auxiliary.background_review.extra_tools`**: parsed as trimmed/deduplicated names and
  admitted to the review dispatch whitelist with external effect classification; listed in the
  review prompt and deny message. Without a host-supplied parent-tool handler, invocation fails
  closed with a clear error (advertising/whitelisting only, as upstream's dispatch-side list).
- **`reasoning_effort` parity**: routed review forks apply
  `auxiliary.background_review.reasoning_effort` (invalid values warn once and fall back to the
  routed provider default); same-model forks keep the parent's reasoning config for prompt-cache
  parity and emit a one-time warning when the key is set. Unresolvable review routes warn once.
- **Notifications and outbound delivery**: `display.memory_notifications` accepts
  `off|on|verbose` with boolean normalization and `display.platforms.<platform>.memory_notifications`
  overrides (`ReviewConfig::notification_mode_for`). `off` suppresses the summary while the
  review still runs/writes; `verbose` adds memory op previews and patched-skill old/new previews
  matching upstream labels. `Reviewer::with_platform`/`with_notifier` (panics isolated) deliver
  summaries to injected sinks; gateway turns wire the notifier to the session's
  `PlatformMessenger` via `send_notification` when a chat context is present. CLI output stays on
  stderr as before.
- **Config metadata**: `AuxiliaryTaskSettings` now exposes `max_input_tokens`,
  `reasoning_effort_raw` and `extra_tools` for callers that share the task parser.
- **Idle deferral scheduling** (`crates/gateway/src/review_idle_queue.rs`,
  `crates/config/src/review.rs`, `Reviewer`): `auxiliary.background_review.defer`
  (`auto` default / `never`, garbage falls back auto) and `defer_max_age_s` (default 30 min,
  non-positive/malformed falls back) are parsed. `ReviewIdleQueue<T>` coalesces one pending
  snapshot per session (newest payload wins, original enqueue age kept), tracks nested live
  turns/quiet-since, pops the oldest aged-out item regardless of idleness, else dispatches
  only after `IDLE_SETTLE_S` quiet + injected server-idle probe; discard is ownership-token
  scoped and preemption requeue has a bounded attempt cap. `Reviewer::with_idle_deferral`
  queues auto reviews when the injected managed-local predicate says true, emits a
  `deferred` lifecycle event, exposes `note_turn_started/finished`, `pending_deferred_reviews`
  and `poll_deferred` (re-checks the enabled gate at dispatch). The clock, idle probe and
  managed-local predicate are injectable; default hosts remain immediate-spawn because no
  managed local endpoint exists in this port.

## Tests

- `crates/gateway/src/background_review.rs`: input-budget resolution; routed vs same-model
  reasoning-effort tuning/warnings; extra-tools whitelist/prompt/deny; off/on/verbose summary
  formatting; `read_file` full/partial/non-skill profile behavior through `skill_manage` patch.
- `crates/runtime/tests/model_budget.rs`: aggregate input-budget stop preserves durable tool
  history without a third provider call; disabled budget remains unbounded.
- `crates/cli/tests/background_review.rs`: `display.memory_notifications` off/verbose end-to-end
  against a loopback provider.
- `crates/config/src/{auxiliary_config,review}.rs`: new task fields and notification mode parsing.
- `crates/gateway/src/review_idle_queue.rs`: deterministic queue tests (coalescing/age,
  quiet settle, idle probe, aged-out dispatch while busy/live, nested turns, explicit
  `/refine` never defers, preemption requeue cap).
- `crates/gateway/src/background_review.rs`: Reviewer deferral until idle/age-out,
  `deferred` lifecycle events, dispatch re-checking the enabled gate.

## Gaps

- Managed-local endpoint detection (`review_targets_managed_local` supervisor netloc/slots
  probe), the production background dispatcher thread and preempted-review requeue wiring are
  host seams (`with_idle_deferral`/`poll_deferred`) rather than a managed local runtime
  integration; `/refine` remains unported.
- `extra_tools` admits and prompts names but does not forward the parent's live tool dispatcher
  into the fork; hosts must supply a handler seam in a follow-up.
- Curator ownership/pin/lock delete guards remain bounded to the existing background delete
  refusal/consolidation staging.
- The input budget counts provider-reported usage only; adapters that report no usage do not
  advance it (same conservative behavior as existing usage accounting).
