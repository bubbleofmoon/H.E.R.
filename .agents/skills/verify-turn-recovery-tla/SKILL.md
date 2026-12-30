---
name: verify-turn-recovery-tla
description: "Model-check HER turn recovery, Harness evidence, replay authority, outbox settlement and paused-turn resolution with TLA+. Use when changing recovery decisions, ledger claims or inbound hand-back."
---

# Verify turn recovery and send-outbox settlement

One interrupted turn owns one inbound receipt. Check whether restart can replay an effect, lose a confirmed send, override a finalization claim or use stale permission.

## Tool choice

Use TLA+ and TLC through `/statechart` to explore the gaps between evidence reads, durable decisions and journal hand-back. The files relative to this skill are `model/TurnRecoveryOutbox.tla`, `model/TurnRecoveryOutbox.cfg` and `model/TurnRecoveryOutbox.view.mjs`. Keep generated output and mutation copies in scratch outside the checkout.

## Coverage record

Sync commit: 458fa401

Measured baseline at `458fa401` (WSL TLC 2.19, deadlock detection on): 9,195 states generated, 6,101 distinct states, depth 11, `NoDeadlock` pass, 8/8 strict properties hold (`TypeOK`, `NoBlindReplayOnEffects`, `ConfirmedDeliveryNeverLost`, `FinalizationClaimPreserved`, `UnresolvedRetryRequiresConfirm`, `AttemptCrashNeverResumesWithoutConfirm`, `ReplayAuthority`, `NoDeadlock`). The previous pre-fix claimed-retry violation of `FinalizationClaimPreserved` remains fixed. Full-graph `TypeOK` coverage: 23/23 non-`Done` `Next` actions fired plus `Done` stuttering (2,064 transitions), 0 unfired. Isolated single-line mutations: 7/7 caught, 0 missed (`TypeOK`, `NoBlindReplayOnEffects`, `ConfirmedDeliveryNeverLost`, `FinalizationClaimPreserved`, `UnresolvedRetryRequiresConfirm`, `AttemptCrashNeverResumesWithoutConfirm`, `ReplayAuthority`).

### Covered files and functions

Numbers are declaration lines at the sync commit. The last two bullets describe pass boundaries around the modeled turn.

- `her/src/send_outbox.rs` — `ItemState` 89, `resendable` 115, `needs_verification` 120.
- `her/src/turn_recovery.rs` — `auto_abandon_at` 25, `resolve` 41, `owner_command` 267, `send_state` 390, `decide` 431, `preserve_finalization_claim` 437, `decide_evidence` 452, `validity` 486, `settle` 525, `hand_back` 538, `close_interrupted_harness` 555, `wake_claim_for_rearm` 567, `is_expired_timeout_before_admission` 599, `retire_expired_timeout_if_needed` 604, `rearm_reserved2_if_needed` 623, `apply_at` 701.
- `her/src/turn_recovery.rs` — `Pass::sends_of` 911, `verify_replay` 922, `reconcile_harness` 939, `revoke_cancel_requested` 1006, `reconcile_non_harness` 1022, `reconcile_at` 1026, `resolutions` 1048, `report_stuck_resumed` 1177, `finished_with_cache` 1211.
- `her/src/turn_ledger.rs` — `epoch_ended_since` 1708, `State::is_open` 2603, `is_final` 2608, `Turn::finalization_note` 2673, `finalization_claim` 2690, `Recorder::begin_record_checked` 3024, `end_checked` 3183, `unknown` 3287, `try_resolve_paused` 3393.
- `her/src/harness/store.rs` — `Store::live_sessions` 932, `has_unsettled_tools` 1072, `has_tool_runs` 1086, `status` 1106. `her/src/harness.rs` — `resolve_interrupted` 2194, `resolve_interrupted_with` 2207.
- `her/src/social_state.rs` — `service_covers` 621, `mimic_admitted` 634, `participation_admitted` 640, `current_policy_now` 1039, `selected_policy_now` 1046, `mode_checked` 1094. `her/src/chat.rs` — `allowed_in_mode` 105.
- `her/src/turn_recovery.rs` — `release_held` 1085, `orphans` 1124, `rearm_startup_terminal_sleeps` 1336, `reconcile_startup_turns` 1588, `run_recovery_pass` 1620. `her/src/turn_ledger.rs` — `ledger_covers_at` 1761, `has_ended_hold` 1825, `record_held_checked` 1866, `requeue_held_if_unchanged` 1904.
- `her/src/harness/store.rs` — `unfinished_for_access` 906, `revocation_sessions` 955, `settle_global_reset` 2320. `her/src/social_state.rs` — `validate_admission_now` 921. `her/src/live_bridge.rs` — `replay_admitted` 262.

## Decision order and bounds

1. Start after a successful ledger begin. One recorded attempt can have one tool and one outbox item. `submitted` means an attempt exists. Acceptance is separate on the missing-row path. `outboxWritable` denotes readability at restart. Attempted and unknown need verification. A confirmed or refused item is settled. Pending, cancelled and superseded single-item batches have the same settled classification. No batch is distinct from a settled batch.
2. `Crash` samples restart evidence. Unreadable or unresolved sends pause before the Harness read. An unreadable wake mode, store failure, unsettled tool or stored delivery pause also yields `send-unresolved`. For a missing row only a Mimic wake with no accepted attempt and no send can proceed. Expiry before admission cancels it. A present ordinary chat row pauses even with terminal evidence. A Mimic completion, observation sleep or cancellation supplies a terminal verdict. Running and failed rows without effects are retry candidates. Settled effects make them failures. Submitted historic DSH work without a claim pauses as retired.
3. Pauses retain their reason. On proven outcomes the first effective claim wins. Observation sleep completes, ordinary cancellation cancels and completion preserves proven failure. `apply_at` rereads the nonfinal turn and reapplies claims. `end_checked` rejects stale or incompatible reconciliation. The model fixes the effective claim for the pass.
4. Only a proposed automatic resume reaches `VerifyReplay`. In Rust (`her/src/turn_recovery.rs:488–511`), it matches wake identity (reserved or claimed) to current Mimic mode, requires participation under both the pass settings and the freshly normalized settings in the current mode including service coverage, then checks a matching epoch and any recorded session. `TurnRecoveryOutbox.tla` abstracts those field comparisons by sampling the `VerifyReplay` authorization outcome directly (`admitted`, `denied`, `unavailable`). A mismatch abandons. Storage or availability errors leave the ledger open and receipt interrupted for a later read. The earlier wake mode probe has its own pause path.
5. `rotationRequested` records intent. Pause rotation is best effort. Required cancellation rotation, wake repair and ledger writes must succeed before the dependent hand-back or settlement. Model failed prerequisites as stuttering. Collapse successful close, rollback and rearm steps into the corresponding verdict. The wake lookup stops at an epoch or confirmation change. Detailed timer repair and multi-item attribution belong in separate models.
6. Resolution distinguishes the paused decision, applied marker and hand-back. Claim checks apply at decision and again to legacy retries. Epoch end voids retry. An unavailable epoch read leaves the decision unapplied. Expiry uses the abandon branch. `resolutions` checks epoch and claims independently of the automatic replay policy check.

**Pass boundary.** Pending restore, migration, reset or history recovery can delay the pass. Access inventory and global reset settlement can block recovery before the turn row is read. Checked begin and held publication reject stale reset counts. Guarded held publication can defer on contention or roll back on Stop. Release requires no blocker or unapplied resolution, settled events, admission and an unchanged held set. Orphans wait for open startup work, exclude owned events, honor ended holds and require ledger coverage plus admission and mode checks. Unavailable selection defers. These other receipts, competing writers, historical CLI attempts, inconsistent pre-attempt batches and arbitrary imported pause reasons are outside this single-turn model.

**Size budget.** Target at most 25,000 distinct states. There are at most 123 live combinations. At most 65 Harness combinations branch over up to 12 read outcomes each. The other 58 combinations have at most two. Each crash outcome has at most 19 states including the crash, with separate branches for pause, terminal and automatic replay. The two legacy claims add four states. This gives a conservative ceiling of 17,151. Repeated deferral adds no counter.

## Reading results

- `NoBlindReplayOnEffects` protects automatic hand-back against recorded tools, batches, unreadable evidence and claims. Operator retries of interrupted chat and retired DSH are separate decisions.
- `ConfirmedDeliveryNeverLost` keeps confirmation durable and forbids resume or abandonment of a confirmed send.
- `FinalizationClaimPreserved` checks compatible outcomes and prohibits replay even for a legacy persisted claimed retry.
- `UnresolvedRetryRequiresConfirm` checks the decision. `AttemptCrashNeverResumesWithoutConfirm` checks actual hand-back after an attempted or unknown send.
- `ReplayAuthority` checks admission on resume, denial on abandonment and unchanged records on deferral. `TypeOK` checks the domains.

Inspect both crash gaps even on a clean safety run. A crash after the resumed ledger write leaves an interrupted receipt for reporting. A crash after `applied()` but before `hand_back` lets `finished_with_cache` settle the retry as handled without replay. Neither safety check promises eventual delivery.

## Scratch mutations

Use a fresh scratch copy per pair and isolate the named invariant with its dependencies. Each line below the property name is an exact `find -> replace` pair. Split once on ` -> ` and preserve indentation. The attempted-send mutation can also trip the blind-replay check. Compare each witness with the Rust ordering before changing the model. Keep the checked-in checks strict.

~~~text
TypeOK
  /\ phase' = "crashed" ->   /\ phase' = "lost"

NoBlindReplayOnEffects
  ELSE IF ~hasTools /\ SendState = "none" THEN "resume" ->   ELSE IF SendState = "none" THEN "resume"

ConfirmedDeliveryNeverLost
  /\ outbox' = "confirmed" ->   /\ outbox' = "none"

FinalizationClaimPreserved
  /\ claim = "none"  \* also block persisted claimed retries ->   /\ TRUE

UnresolvedRetryRequiresConfirm
  /\ (pauseReason = "send-unresolved" => retryConfirmed) ->   /\ TRUE

AttemptCrashNeverResumesWithoutConfirm
  ELSE IF outbox \in {"attempted", "unknown"} THEN "unresolved" ->   ELSE IF outbox \in {"attempted", "unknown"} THEN "none"

ReplayAuthority
  /\ authority = "admitted" ->   /\ authority \in {"admitted", "unavailable"}
~~~
