---
name: verify-wake-wait-tla
description: "Model-check HER's Mimic wake scheduling, policy reads, snapshot receipts, wait leases and first-wake lifecycle with TLA+. Use when changing admission, transcription settlement, session rotation, handover, manual wakes, timer claims, launch rollback or wait ownership."
---

# Verify Mimic wakes and wait leases (TLA+)

Checks one conversation at the points where an earlier settings read, queued wake, transcript or waiting handler can outlive its authority. The model keeps the requested safety rules even where the Rust branches appear to violate them.

## Plain-language property and harm

- **PolicyProofCurrent** requires a reader to discard a marker consumed by another reader or writer so an outdated policy cannot authorize recording an input.
- **WakeAuthorityCurrent** requires current access, session, mode and applicable message limit or sleep deadline so a stale request cannot expose extra messages or wake a conversation unexpectedly.
- **DenialPreservesReceipts** requires a refused replacement to leave the previous receipt intact so unread messages cannot be skipped or credited twice.
- **SingleCurrentWait** requires one current owner at most, immediate retirement of an old agent and matching observation evidence so a replaced wait cannot block a new caller or end the wrong turn.
- **FreshBootstrap** keeps late voice input, queued requests and old summaries with their original session so a replacement keeps its first wake and receives no stale context.
- **LaunchSettlementClean** requires a failed launch to undo its wake count and first-contact flags and a settled launch to leave no repair behind so an unsent wake cannot suppress or distort the next one.

## Tool choice

Use **TLA+ / TLC** via `/statechart` to explore the order of reads, gate acquisitions, token changes and handler returns. Supply these files to `/statechart` and keep generated charts, traces and scratch mutations outside this repository.

- Spec `.agents/skills/verify-wake-wait-tla/model/MimicWakeWaitLease.tla`
- Config `.agents/skills/verify-wake-wait-tla/model/MimicWakeWaitLease.cfg`
- View `.agents/skills/verify-wake-wait-tla/model/MimicWakeWaitLease.view.mjs`

## Coverage record

- **Sync commit:** `34a298c8`
- **Baseline:** Full `TypeOK` exploration: 2,005 generated, 922 distinct, depth 10, `NoDeadlock: PASS`, `TypeOK: PASS`. Via `/statechart`: the generated bug-path chart draws 23 states and 19 arrows (over the chart budget). `PolicyProofCurrent` passes; 5 strict invariants fail on `34a298c8` code:
  - `DenialPreservesReceipts` (2 steps): `ReadOffer` → `ExpireOffer` clears the prior receipt before reporting expiry.
  - `WakeAuthorityCurrent` (3 steps): `ReadOffer` → `EditPolicy` → `GrantOffer` offers two messages under the reduced limit using the earlier front-end configuration.
  - `SingleCurrentWait` (3 steps): `ReserveAgent` → `Rotate` → `AgentWait` places the rotated-out original agent in the wait map, awaiting release.
  - `LaunchSettlementClean` (4 steps): `FireDue` → `ClaimWake` → `FailPreparation` → `Rollback` restores the wake count but leaves `reachOutPending` set.
  - `FreshBootstrap` (8 steps): `BeginRead` → `VerifyRead` → `RecordVoice` → `RecheckVoice` → `EditPolicy` → `PatchVoice` → `CheckFirst` → `ClaimFirst` marks the first wake used after access withdrawal.
- **Reachability:** 84/84 declared enum, boolean, set and counter probes reachable (52 via transitions, 32 satisfied in `Init`, 0 unreachable).
- **Mutation results:** `PolicyProofCurrent` caught (3 steps). Already-failing invariants are non-vacuous by their baseline traces; scratch mutations also produced distinct new witnesses for `WakeAuthorityCurrent` (3 steps via `ClaimWake`) and `FreshBootstrap` (3 steps via `TakeManual`), while `DenialPreservesReceipts` (2 steps), `SingleCurrentWait` (3 steps) and `LaunchSettlementClean` (4 steps) hit the shorter baseline bug first.

### Covered files and functions

Line references are for the sync commit. The contract references are `docs/agents/social-state.md` (state, access, resets and waits) and `docs/agents/prompts-modes.md` (initial prompts, Mimic admission, snapshots, budgets and participation modes).

- `her/src/conversation_state.rs` — `PendingWakeRollback` (292–301), `WakeLifecycleState::{record_wake_time, remove_wake_time, bootstrap_sent, set_bootstrap_sent, pending_wake_rollback, set_pending_wake_rollback, reach_out_pending, set_reach_out_pending}` (759–941), `Conversation::{new_with_config, generation, rotate_token}` (1052–1079, 1153–1173), `SocialDocument::rotate_all_tokens` (1454–1462), `ConversationState::{update_document, update_document_locked}` (1605–1625), `acquire_after`, `acquire_social_state_lock`, `PolicyRead::{begin, try_finish}` (1806–1951).
- `her/src/social_state.rs` — `access_allowed`, `inbound_admitted` (580–629), `capture_learning_revision`, `capture_admission_with_epoch`, `validate_admission_now` (796–905), `set_mode_isolated_locked` (1046–1141), `rotate_if_epoch` (1396–1413), `probe_observation_wait` (1709–1742), `inbound_credentials`, `record_mimic_incoming_admitted` (1943–1972, 2039–2113), `patch_reserved2_incoming_transcript_with_record` (2224–2268), `claim_first_wake`, `queue_admin_wake`, `take_admin_wake` (2490–2655), `reset_projection`, `reset_session` (2697–2701, 2773–2824), `revoke_key_with`, `reconcile_policies`, `finish_access_change_with` (3580–3678, 3888–3925).
- `her/src/config_tx.rs` — `commit_page_config` (285–322) and `commit_access_lists` (924–1012) publish settings under the gate and separate access publication from session retirement.
- `her/src/reserved2.rs` — `Hub::{handle_with_config, evaluate_inbound_wake, settle_stt_item}` (1466–1596, 1702–1764, 2040–2169), `Hub::pump_timers` (1093–1118) and `Hub::tick` (2247–2288, 2881–2929, 3041–3245, 3329–3392) cover transcript return, manual dequeue, ready work, claim, preparation error and task launch.
- `her/src/session.rs` — `Driver::pump` (243–270) emits an eligible proactive wake.
- `her/src/wake.rs` — `WakeScheduler::{schedule_wake, proactive_should_fire, fire_due, admit_wake}` (407–470, 648–683, 768–852) supply the idle, admitted timer and manual branches.
- `her/src/console_schedule.rs` — `set_sleep` (419–452) replaces the queued finite deadline.
- `her/src/wake_sm.rs` — `RuntimeWakeStore::{for_mode, update_for_claim}` (373–375, 406–433), `WakeCoordinator::{rollback_or_defer, drain_pending_rollbacks, drain_for_key}` (582–680), `claim_wake`, `claim_wake_for_deadline`, `claim_wake_inner` (683–792), `rollback_wake_inner` (878–949) and the satisfied branch of `record_pre_sleep_wait_outcome` (1272–1285).
- `her/src/console_front.rs` — `load_front_config`, `admit_selected_request`, `handle_http_request` (1444–1508, 2474–2484) capture and forward the request configuration.
- `her/src/console.rs` — `route_with_caller` (7779–7781, 8221–8227), `handle_social_config_post_tx` (3644–3651, 3843), `captured_turn_budget` (3357–3388), `handle_wait_post` (2647–2714, 2838–2880, 2988–3061, 3190–3192), `social_projection_write_denial_doc`, `social_projection_agent_denial_doc` (2166–2207, 7604–7625), `WaitLease::{try_acquire, publish, still_current}` and `Drop::drop` for `WaitLease` (3242–3333).
- `her/src/console_agent.rs` — `wake_snapshot` (21–68) checks the caller's configuration and live document, then clears, builds, checks expiry and grants.
- `her/src/wake_snapshot.rs` — `epoch_of_conv`, `receipts_of_epoch`, `clear_snapshot_grant`, `grant_snapshot`, `build_wake_snapshot_conv` (49–51, 71–88, 122–148, 372–455) separate the stored snapshot prefix from usable receipts.
- `her/src/turn_engine.rs` — `handover_summary` (62–82) accepts a historic Harness summary only for its destination generation.

## Scope, bounds, and assumptions

**One indivisible step** is a visible decision or a critical section over the modeled fields. The model splits off-lock work from the next protected write. Intermediate operations with no modeled observer are folded together. `Done` stutters at a terminal outcome or the stated end of a bounded path. A retry boundary says nothing about eventual success.

- **One conversation.** Start at one of six real entry points in `Init` — admitted input, manual request, due timer, snapshot retry, messages wait or an existing saved repair. Each path starts in Mimic with a nonempty token, access granted, social features enabled and no pause or mute. The cases share the same writer actions. They do not run two hub ticks in parallel.
- **One settings change and one token change.** `EditPolicy` changes `p1` to `p2` by denying this explicitly listed conversation or reducing the inline unread limit from two to one. The deny case permits an intervening call before `RevokeSession`. `Rotate` represents token replacement or a successful switch to chat only. Ordinary rotation keeps stored fields, while revocation clears the first-wake flag and historic summary. `ResetSession` replaces the projection on the voice and wait paths. `VisibleHandover` projects the generation check on a valid historic Harness record. There is no new handover writer in this slice.
- **One inbound preflight.** `BeginRead`, `PeerFinishes`, `VerifyRead` and `RetryRead` model one shared marker and a competing successful reader. `MarkerMatches` reconstructs whether the original bytes survived from the only modeled invalidators. Every modeled settings or session writer truncates the marker. Rust compares bytes and the configuration stamp, without comparing the conversation token in `try_finish`. A verified reader keeps the gate through publication in `RecordVoice`. A lost marker ends at the next read attempt. Learning eligibility is separate from Mimic participation. `capture_admission_with_epoch` binds its optional generation only for visual input.
- **One transcribed message.** Follow a newly stored, idle, unmuted voice message with a matching sequence and inbound identity. Bind the transcription to the token sampled at submission. Sample tick settings at `RecheckVoice`, check that token again at `PatchVoice`, then separate the mode and pending read in `CheckFirst` from the gated pending check in `ClaimFirst`. Stop at the first-wake write. A reset can occur between these decisions.
- **One dispatch.** `QueueManual` binds one request to the original generation and marks an unused first wake immediately. The tick sampled an allowed, idle driver. `TakeManual` removes a matching request or discards a stale generation. A changed mode leaves it queued. `FireDue` projects the successful scheduling path with quota available, an eligible proactive target or an active finite timeout. `EditSleep` moves that deadline. `ClaimWake` checks live access, mode, expected token and applicable deadline under one gate. A permitted revision change can succeed on fresh settings. The proof value `claimed` records that decision, separate from inbound verification.
- **One preparation outcome.** Freeze external writes after the dispatch decision. `Launch` stops at task creation. `FailPreparation` covers a post-claim error such as a failed wake-log write. `counted` represents this claim's time and count contribution. Assume matching last wake time, no later claim and a non-retiring rollback. `DeferRollback` saves a failed write in the coordinator map. `Rollback` covers immediate success, a later successful drain or a pre-existing durable mention repair. The stored field is `pendingWakeRollback`. No production path examined here creates a durable record on deferral.
- **One snapshot replacement.** `ReadOffer` samples the front-end configuration. An authenticated request names an open turn with a captured budget, two buffered unread messages and an earlier grant for the first. The handler takes the gate later. `GrantOffer`, `DenyOffer` and `ExpireOffer` distinguish successful publication, access or token refusal before clearing, and expiry after clearing. `receipts` is the physical snapshot slot for the original token. Old or expired grants cannot authorize reads. Independent tool receipts, concurrent receipt readers and acknowledgement are outside this bound.
- **Two wait calls.** `ReserveAgent` spends a budget slot before `AgentWait` inserts a generation. At most one uninserted agent request per epoch is retained. `ConsoleWait` may replace only an operator wait. The sequence indexes request generations, the running set tracks handlers and the owner set represents the one map slot. `PublishWait` writes a live messages witness. `Probe` reads it with the token check. `Observe` stops at the gated quiet-result decision. `Superseded` and `RefuseWait` project the return and successful cleanup, preserving a successor's map entry and witness. The former reports takeover and the latter includes a token mismatch at poll or write. Assume sufficient budget, successful reads and live witness files. The bound omits lock interleavings inside cleanup and between the last ownership check and file replacement.
- **Out of scope.** Repeated mode changes, multi-key scheduling, busy-driver batching, probability and rate arithmetic, crash durability, lock timeouts, ledger recovery, real-time progress, tool delivery and network effects.

## Reading results and distinguishing bugs from model drift

Run `/statechart` and inspect the shortest trace against the functions above. At `34a298c8`, five of the six strict invariants fail in TLC:

- A front-end read followed by a limit change or withdrawal can still offer two messages before token retirement. The snapshot handler uses the earlier configuration. Scheduled claims independently reload current settings. There is no shared wake-policy reservation function.
- An ordinary access refusal preserves the old slot. An expired replacement clears it before returning an error. The strict receipt check includes this loss even when the old credit is already unusable.
- Rotation leaves the original map holder until a poll, refusal or takeover. The epoch check immediately invalidates old sleep evidence. A new wait can also take the map before replacing the earlier live witness. The strict ownership check tests both gaps. A stale map slot alone does not prove that an observation was saved.
- Withdrawal (`EditPolicy`, the 8-step shortest TLC witness) or reset (`ResetSession`) after the transcript patch can let the original input take the unused first wake. The final pending check lacks the expected token and live access guard. A later dispatch refusal cannot reverse that write.
- A failed first manual launch can leave the first wake marked used. A failed proactive launch can leave contact pending. Rollback restores the count and reason without restoring either flag. Compare this with the documented claim-time meaning of the first-wake flag when assessing user impact.

An exit of 0 covers only the bounded paths. On a counterexample, confirm the lock order, exact settings copy, original generation, observation point and error branch. If Rust allows the trace, report the behavior and the violated requirement even if the implementation intentionally uses a weaker guarantee. If a Rust guard forbids the trace, correct the abstraction and rerun. Keep the property intact. Distinguish a failed check from a parse error or an incomplete run.

## Keeping the sync commit honest

Before advancing the sync commit, compare every covered branch, lock boundary and field with the target revision. Run `/statechart` on the unchanged files first. Record the result, reachable literals and any shortest failing paths. If a failure stops exploration early, use a scratch copy for a full reachability pass and isolate each property for mutation checks. Never claim complete coverage from an interrupted run.

Apply one scratch fault at a time and require a new trace through the changed branch, even when the baseline already fails elsewhere.

- `PolicyProofCurrent` — drop `/\ ~peerWon` from `MarkerMatches`.
- `WakeAuthorityCurrent` — drop `/\ grant = "granted"` from `CanClaim`.
- `DenialPreservesReceipts` — move clearing before access refusal by changing the receipt line in `DenyOffer` to `/\ receipts' = {}`.
- `SingleCurrentWait` — drop `/\ Holder \in {"none", "console"}` from `ConsoleWait`.
- `FreshBootstrap` — bypass the stale-generation branch in `TakeManual` by replacing its phase assignment with `/\ phase' = "taken"`.
- `LaunchSettlementClean` — permit launch before draining a deferred undo by changing the guard in `Launch` to `/\ phase \in {"preparing", "deferred"}`.
