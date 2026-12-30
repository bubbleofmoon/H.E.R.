---
name: verify-turn-recovery-tla
description: "Model-check HER's turn recovery and send-outbox settlement invariants with TLA+. Use whenever editing `her/src/turn_recovery.rs`, `her/src/send_outbox.rs`, or `her/src/turn_ledger.rs` reconciliation, pause/resolve, or crash-recovery boundaries."
---

# Verify turn recovery and send-outbox settlement (TLA+)

Checks every crash, restart-reconciliation, and operator-resolution interleaving for a single conversation turn against the safety rules of `turn_recovery`, `send_outbox`, and `turn_ledger`.

## Plain-language property and harm

- **No blind replay:** a turn that crashed after starting a send attempt, recording a tool call, losing outbox readability, or recording a finalization claim is never automatically replayed; doing so would duplicate QQ messages or re-run side effects.
- **Confirmed delivery preserved:** once the outbox records `confirmed`, the record stays confirmed and recovery never marks the turn `resumed` or `abandoned`.
- **Finalization claim preserved:** once `cancel-requested` or `completion-observed` is durable and effects are settled, reconciliation resolves to that terminal outcome (never `resumed` or `abandoned`).
- **Unresolved retry requires confirmation:** an operator cannot retry a `send-unresolved` paused turn without explicit confirmation (`confirm: true`).

## Tool choice

Uses **TLA+ / TLC** via the pstack `/statechart` skill because the core risk is crash/restart step ordering across durable stores (`send-outbox.jsonl`, `inbound.db`, `conversations.db`), where finite-state model checking exhaustively explores every interleaving. Run `/statechart` on:

- Spec: `.agents/skills/verify-turn-recovery-tla/model/TurnRecoveryOutbox.tla`
- Config: `.agents/skills/verify-turn-recovery-tla/model/TurnRecoveryOutbox.cfg`
- View: `.agents/skills/verify-turn-recovery-tla/model/TurnRecoveryOutbox.view.mjs`

Always direct `/statechart` output to a scratch directory outside this repository so generated charts and reports never pollute the checkout.

## Coverage record

- **Sync commit:** `her/verify-skills` (post-`2536fcec` interrogate fixes)
- **Baseline model-check result at sync commit:**
  - `TypeOK`, `NoBlindReplayOnEffects`, `ConfirmedDeliveryNeverLost`, `FinalizationClaimPreserved`, `UnresolvedRetryRequiresConfirm`, `AttemptCrashNeverResumesWithoutConfirm`, and deadlock freedom hold across all 4,301 distinct reachable states (6,642 generated, depth 11) via `/statechart`.
  - Reachability check confirms all four `pauseReason` values, the pre-fix claimed retry settling via `ApplyResolutionHandled` (`legacyClaimed = TRUE`), and the crash gap between `Recorder::applied()` and `hand_back()` (`ApplyResolutionReplay` -> `CrashBetweenApplyAndHandBack`, leaving an approved retry settled as `handled`).
  - Pre-fix `FinalizationClaimPreserved` counterexample (6 states: `StartAttempt` -> `RecordCancelClaim` -> `Crash` with `outboxWritable = FALSE` -> `ReconcilePauseUnresolved` -> `OperatorResolveRetry`) is fixed by rejecting `retry` when `finalization_claim()` is present in `turn_recovery::resolve`, `turn_recovery::owner_command`, and `turn_ledger::try_resolve_paused`, plus guarding `resolutions()` replay for pre-fix claimed retries (`legacyClaimed = TRUE`).
  - Mutation checks catch deliberate faults:
    - Dropping `claim = "none"` from `ApplyResolutionReplay` violates `FinalizationClaimPreserved` on the `legacyClaimed` path (2 steps).
    - Dropping `claim = "none"` from `OperatorResolveRetry` violates `FinalizationClaimPreserved`.
    - Dropping `SendState = "none"` from `ReconcileResume` violates `NoBlindReplayOnEffects`.
    - Dropping `(pauseReason = "send-unresolved" => retryConfirmed)` from `OperatorResolveRetry` violates `UnresolvedRetryRequiresConfirm`.
- **Covered files and functions:**
  - `her/src/send_outbox.rs`: `ItemState`, `resendable`, `needs_verification`
  - `her/src/turn_recovery.rs`: `send_state`, `decide`, `preserve_finalization_claim`, `decide_evidence`, `reconcile_harness`, `apply_at`, `resolve`, `resolutions`
  - `her/src/turn_ledger.rs`: turn state transitions (`open`, `paused`, `resumed`, `abandoned`, `completed`, `failed`, `cancelled`, `resolved`)

## Scope, bounds, and assumptions

- **In scope:** one conversation turn across `turnKind` (`mimic_harness` | `chat_harness` | `historic_dsh`), one outbox batch item (`none` -> `attempted` -> `confirmed` | `not_committed` | `unknown`), one harness tool state (`none` | settled | unsettled), readable vs unreadable outbox at restart, finalization claim (`none` | `cancel_requested` | `cancel_observation_sleep` | `completion_observed`, including `completion_observed` preserving `failed` after settled tool or send effects), validity bit, `voided` flag, crash before ledger commit, crash at `HER_FAULT_EXIT_AFTER_RESUMED`, pre-fix persisted claimed retry (`legacyClaimed = TRUE`), and split operator resolution (`OperatorConfirmRetry`, `OperatorResolveRetry` / `OperatorResolveAbandon` into `phase = "resolving"`, `ApplyResolutionReplay` into `phase = "handoff"`, then `HandBackInbound` or `CrashBetweenApplyAndHandBack`, or `ApplyResolutionHandled`).
- **Out of scope:** multi-turn/multi-batch attribution (`retained_send`), pre-attempt outbox `intent` (a crash before `attempted` folds to `Settled` and is collapsed into the pre-attempt phase), missing conversation-store rows or persisted terminal Harness store rows inside `reconcile_harness`, `observationSleep` wake-timer rearming, SQLite lock/WAL contention, OS crash mid-`fsync`, and concurrent mode switches.
- **One indivisible step** in the model corresponds to one durable append/commit (`append_record`, `end_reconciled`, `unknown`, `try_resolve_paused`, or `settle_events`).

## Reading results and distinguishing bugs from model drift

Use `/statechart` to run the model and inspect the generated report and Mermaid chart.

- **Exit 0:** all invariants hold across the bounded state space.
- **Exit 1 (counterexample):** read the shortest path in the `/statechart` report in plain words, then compare each step against the covered Rust functions above:
  - If the Rust code permits that exact sequence of steps, it is a **real bug** — report the counterexample verbatim and do not weaken the invariant or model.
  - If the Rust code forbids one of the steps (e.g., an added guard or renamed transition since the sync commit), update the model to match the code honestly and rerun `/statechart`.

## Keeping the sync commit honest

Before advancing the **Sync commit** above, confirm every covered Rust function matches the TLA+ actions and guards, and verify the model catches a deliberate scratch mutation (for example, removing the `SendState \in {"unresolved", "unreadable"}` guard in `ReconcilePauseUnresolved` or removing `retryConfirmed` gating in `OperatorResolveRetry`).
