# Gateway approval transport, authority and live waiter binding

Bounded extension on branch `feat/gateway-approval-buttons` from `dev/port` (`a788004`),
compared with upstream `403e21026342e4fb5856fee10926213e10b9e678` (`approval/gate`,
`approval/gateway_wait.py`, `approval/context.py`, `gateway/approval_actor.py`,
`gateway/run_turn_runner_approval_*.py`, `gateway/platforms/base_exec_approval.py`).

## Implemented

- **Shared approval registry and authority (`crates/gateway/src/approval.rs`)**
  - One process-local `ApprovalRegistry` now serves streamed API runs (`/v1/runs`,
    `/v1/chat/completions`, `/api/sessions/{id}/chat/stream`, `/v1/responses`) and messaging
    turns. API runs keep the owning auth scope, retention and `NotFound`/`NotActive`/`NotPending`
    `Resolution` contract; messaging entries are indexed by gateway session key in FIFO order.
  - `ApprovalAuthority` models the `gateway/approval_actor.py` subset used by this port:
    requester, `approvals.approvers` (`["*"]` default open to admitted chat members; narrowed
    `[]`/id list limits to requester, listed approvers and admins), requester/admins-only refusal
    wording, and `admitted` handling.
  - Shared waiter state supports first-writer-wins resolution, exact `request_id` or oldest /
    `resolve_all` selection, per-session clear, timeout, cancellation, dropped-waiter withdrawal
    and shutdown clear. All waits are async with fake-clock-compatible tokio timers and no sleeps.
  - `PendingApproval` snapshots carry the session/run identity, tool/command/description, offered
    scopes (`once`/`session`/`always`), authority, platform/chat/thread context and sequence.

- **Messaging approval prompt (`MessagingApprovalPrompt`)**
  - Built per messaging turn in `GatewayRouter` with source authority, profile
    `approvals.timeout`, session key and turn cancel token; `TurnRequest.approval` carries it to
    `AgentTurnRunner`, which attaches `SessionApprovals` with the profile's permanent SQLite
    grants. Terminal, workspace write/patch, execute_code, computer-use and approval-gated plugin
    prompts flow through the same live registry.
  - Button-capable adapters receive an `ApprovalCard`; adapters without buttons use the shared
    typed `/approve` / `/approve session` / `/approve always` / `/deny` text fallback. A failed
    non-Forbidden card falls back once to text; a refused destination fails closed. `mode: off`
    and yolo bypasses remain ahead of prompting; buffered/unattended API turns still resolve from
    `approvals.unattended_mode` and fail closed without a trusted prompt.

- **Cards, buttons and reply text**
  - `Platform` gains `attach_approval_registry`, `renders_approval_buttons`, `send_approval`
    (numbered text default) and `retire_approval_card`.
  - Telegram (`ea:<choice>:<id>`), Discord (`hermes_approve_*`/`hermes_deny`) and Slack Block Kit
    cards bind the message to the pending `request_id`. Authorized taps resolve the exact live
    waiter, update/remove the card and record the interaction decision; actor refusals leave the
    request pending (Discord answers ephemerally; Slack posts an ephemeral thread-scoped refusal).
    Existing local-card behavior is preserved when no registry/request id is attached.
  - Native cards render `ApprovalCard::deadline_line` (`format_approval_deadline`); commands that
    cannot fit the Discord 2000-char or Slack 3000-char card cap get an explicit cut notice and a
    Deny-only button set. A resolved Discord click whose interaction edit fails falls back to a
    message PATCH that removes the buttons and still records the answer.
  - Router slash commands `/approve [all] [session|always]` and `/deny [all] [reason]` select and
    authorize the same pending entries, retire their cards with the decision notice, and reply
    with the upstream confirmation/no-pending/refusal text. Other admitted chat members are
    refused without resolving entries.
  - Timeout posts/edits the timeout notice, cancellation/interrupt/stop/reset/turn-end/shutdown
    withdraw pending entries and retire cards to a button-less terminal notice; dropped waiter
    futures withdraw fail-closed and retire their card best-effort.

- **API server wiring**
  - `api_server/approval.rs` is now the SSE transport over the shared registry; `SsePrompt`
    registers run-scoped entries and `/v1/runs/{run_id}/approval` resolves them through the same
    waiter state. Existing event choices, `approval.responded`, run status projection and
    `approval_not_active` / `approval_not_pending` refusals are preserved.

## Tests

- `crates/runtime/src/approval.rs` / `crates/runtime/tests/approval.rs`: existing approval
  decisions, plus prompt-managed timeout support (`manages_timeout`).
- `crates/gateway/src/approval.rs` unit tests: authority/config/timeout formatting; registry
  resolution, refusal, FIFO, resolve-all, clear and fake-clock timeout/cancel; messaging prompt
  card/text resolution, timeout retirement, cancellation retirement, forbidden delivery
  fail-closed, and `SessionApprovals` binding.
- `crates/gateway/src/router/tests.rs`: `/approve`/`/deny` actor authorization, all/scope/reason,
  no-pending replies, card retirement, stop/reset/busy-interrupt cancellation, and a
  messaging-turn approval end-to-end text resolution through `TurnRequest.approval`.
- `crates/gateway/src/{telegram,discord,slack}/tests.rs`: shared approval card button resolution,
  requester refusal, card update on resolution and retirement to a button-less notice.
- `crates/gateway/src/api_server/approval.rs`: run-scoped resolve-all/explicit-id compatibility.
- Existing API integration coverage (`crates/cli/tests/gateway_tools.rs`,
  `gateway_runs.rs`, `gateway_responses.rs`) passes unchanged against the shared registry.

## Remaining gaps

- Entries are process-local; durable pending approval projections, session-authority
  execution generations/epoch fencing, background-child approval leases, coalescing identical
  concurrent approvals, smart-approval/denial-breaker flows and approval plugin lifecycle hooks
  are not ported.
- `approval_actor` slash-policy admin lists and `approvers_only` peer-bot room semantics are not
  ported; authority checks the requester, `approvals.approvers` and explicit admin ids passed by
  callers.
- Telegram/Matrix reaction-based approvals, Telegram callback-data "outside chat" validation,
  `approvals.discord_prompt_timeout` UI timers and platform-specific long-command full-command
  pre-send remain bounded; cards reuse the existing truncated preview rendering (long commands are
  Deny-only with a cut notice).
- Slash-command confirmation callbacks still record locally outside this slice; only approvals
  (and the pre-existing clarify path) are bound to live gateways waiters.
