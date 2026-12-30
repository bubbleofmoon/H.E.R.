---
name: verify-wake-wait-tla
description: "Check HER Mimic policy reads, bootstrap admission, wake scheduling, snapshot receipts, wait leases and launch rollback with TLA+ when changing these Rust paths."
---

# Verify Mimic wakes and wait leases

Sync commit: 458fa401

Use TLA+ and TLC via `/statechart` to explore one conversation across settings changes, token rotation and handler returns. Supply `model/MimicWakeWaitLease.tla`, `model/MimicWakeWaitLease.cfg` and `model/MimicWakeWaitLease.view.mjs` together. Keep generated charts, evidence and scratch variants outside the repository. The Rust contracts are in `docs/agents/social-state.md` and `docs/agents/prompts-modes.md`.

## Strict properties and witness review

Measured baseline at `458fa401` (WSL TLC 2.19, `CHECK_DEADLOCK TRUE`): strict run stopped on `DenialPreservesReceipts` (565 generated, 490 distinct, depth 4). Full-graph `TypeOK`-only exploration: 7,560 generated, 3,880 distinct, depth 12, `NoDeadlock` pass, 36/36 non-`Done` `Next` actions fired plus `Done` stuttering (741 transitions), 0 unfired. Holding rules: `TypeOK`, `PolicyProofCurrent`, `WakeAuthorityCurrent`, `FreshBootstrap`, `NoDeadlock`. Isolated single-line mutations on holding rules: 3/3 caught, 0 missed (`PolicyProofCurrent`, `WakeAuthorityCurrent`, `FreshBootstrap`).

- **PolicyProofCurrent** (holds) protects every verified read from a consumed or invalidated marker. A peer finishing first forces the other reader to discard its copy. A stale proof could otherwise authorize an input or a wake.
- **WakeAuthorityCurrent** (holds, fixed at `458fa401`) checks participation, mode, pause, original token, timeout deadline and snapshot revision and limit where applicable. The stale front-end witness is **blocked**. A limit change before `BeginRead` yields one message. A change during the read invalidates it. After `VerifyRead` the gate excludes writers. A schedule claim checks current policy before marking a reminder done. Dispatch separately checks the token.
- **DenialPreservesReceipts** (breaks, 3 steps: `BeginRead -> VerifyRead -> ExpireOffer`) requires the previous physical slot `{1}` on both refusal paths. An access or token denial leaves the slot intact. Expiry after clearing loses it. A lost slot can affect read accounting, but an expired or wrong-epoch grant alone cannot authorize reads.
- **SingleCurrentWait** (breaks, 3 steps: `ReserveAgent -> Rotate -> AgentWait`) requires a single current owner, immediate retirement of the old agent, matching live evidence and an authorized observation. Map insertion can follow rotation. Also, a successor can acquire the map while the previous witness is still live. A stale slot can block an operator even when a later write would be rejected.
- **FreshBootstrap** (holds, fixed at `458fa401`) protects the first wake, queued generation and handover of the replacement session. The late voice witness is **blocked**. After `PatchVoice`, withdrawal fails fresh participation and a reset fails the token or admission checks. Neither can consume the new session's first wake. The production caller uses `claim_inbound_wake`. The wrapper `claim_first_wake` is test-only.
- **LaunchSettlementClean** (breaks, 6 steps: `FireDue -> BeginRead -> VerifyRead -> ClaimWake -> FailPreparation -> Rollback` for `proactiveCheck`) requires counted launches, no outstanding repair after settlement and restoration of the count and first-contact flags after rollback. The contact flag survives. A first manual wake can likewise leave bootstrap used because queueing already set it. The strict requirement goes beyond claim-time accounting.

## Covered files and functions

Numbers are definition lines or selected execution ranges at `458fa401`.

- `her/src/conversation_state.rs` — `PolicyRead::begin` 2195–2221, `PolicyRead::try_finish` 2225–2264, `acquire_after` 2119–2129, `ConversationState::update_wake_locked` 1622–1645, `ConversationState::update_document` 1687 and `ConversationState::update_document_locked` 1696.
- `her/src/conversation_state.rs` — `Conversation::new_with_config` 1080, `generation` 1195, `matches_token` 1199, `rotate_token` 1211, `SocialDocument::rotate_all_tokens` 1509, `replace_all_with_reset` 1519 and `apply_token_rotation_for_repair` 1754. `WakeLifecycleState` methods `record_wake_time` 768, `remove_wake_time` 786, `bootstrap_sent` 818, `set_bootstrap_sent` 822, `pending_wake_rollback` 884, `set_pending_wake_rollback` 890, `reach_out_pending` 958 and `set_reach_out_pending` 962.
- `her/src/social_state.rs` — `inbound_admitted` 628, `mimic_admitted` 634, `participation_admitted` 640, `capture_admission_with_epoch` 840, `check_pending_access` 888, `access_admission` 913, `validate_admission_now` 921–959, `ModeStamp::eq` 962, `selected_policy_now` 1046 and `acquire_wake_policy` 1054–1080.
- `her/src/social_state.rs` — `inbound_credentials` 2191, `record_mimic_incoming_admitted` 2294, `patch_reserved2_incoming_transcript_with_record` 2481, `claim_inbound_wake` 2759–2801, `queue_admin_wake` 2803–2889 and `take_admin_wake` 2891–2934.
- `her/src/social_state.rs` — `set_mode_isolated_locked` 1148, `set_paused` 1404, `rotate_if_epoch` 1571, `rotate_if_epoch_inner` 1588, `probe_observation_wait` 1932–1965, `reset_projection` 2968, `reset_session` 3023 (ledger and publication 3072–3103) and `finish_access_change_with` 3775.
- `her/src/social_state/access.rs` — `invalidate_epoch` 369–377. `her/src/social_state/global_reset.rs` — `replacement` 186–209. `her/src/turn_ledger.rs` — `record_session_reset` 1315, `reset_count_in_tx` 1626, `reset_count` 1650, `try_reset_count` 1654 and `reset_count_for_wake` 1658.
- `her/src/config_tx.rs` — `commit_page_config` 286 and `commit_access_lists` 930 (publication and subsequent retirement 982–1019). `her/src/turn_engine.rs` — `handover_summary` 63–82.
- `her/src/reserved2.rs` — `Hub::handle_with_config` 1265 (record 1489, submit 1613), `Hub::settle_stt_item` 2076–2199 and `Hub::evaluate_inbound_wake` 1725 (claim 1742–1756, bootstrap 1797–1800).
- `her/src/reserved2.rs` — `Hub::pump_timers` 1099, `Hub::sync_schedule` 1140 (immediate policy and queue 1183–1205), `Hub::tick` 2276 (snapshot and STT 2277–2320, manual and timer 2917–2945, ready and deadline 2952–3009, drain and claim 3072–3141, rollback 3214–3249, spawn 3363).
- `her/src/schedule.rs` — `ScheduleStore::claim_due_with` 1352–1408. `her/src/session.rs` — `Driver::pump` 243. `her/src/wake.rs` — `WakeScheduler::schedule_wake` 407, `proactive_should_fire` 648, `fire_due` 768 and `admit_wake` 833. `her/src/console_schedule.rs` — `set_sleep` 422–457.
- `her/src/wake_sm.rs` — `RuntimeWakeStore::for_mode` 375, `WakeStateStore::update_for_claim` for `RuntimeWakeStore` 407–426, `WakeCoordinator::rollback_or_defer` 575, `drain_pending_rollbacks` 602, `drain_for_key` 647, `claim_wake` 676, `claim_wake_for_deadline` 686, `claim_wake_inner` 705–785, `rollback_wake_inner` 871–942 and `record_pre_sleep_wait_outcome` 1290.
- `her/src/console_agent.rs` — `wake_snapshot` 21–69 (policy 28–36, evidence-only 43–47, turn 48–52, clear 53, build 54, expiry 59, grant 66). `her/src/wake_snapshot.rs` — `epoch_of_conv` 49, `receipts_of_epoch` 71–88, `clear_snapshot_grant` 122, `grant_snapshot` 131 and `build_wake_snapshot_conv` 372–455.
- `her/src/console.rs` — `handle_wait_post` 2774 (budget 2820–2840, lease 2966–2970, token 2983–2988, result 3115–3188), `WaitLease::try_acquire` 3399, `WaitLease::publish` 3411, `WaitLease::still_current` 3431, `Drop::drop` for `WaitLease` 3438, `wait_usage` 3468 and `captured_turn_budget` 3484. Authorization uses `social_projection_request_doc` 7786, `social_projection_write_denial_doc` 2293 and `social_projection_agent_denial_doc` 7743.

## Scope and assumptions

One step is an observable decision or a protected operation. Seven independent entries share writers. There is one key, one original token `e1`, at most one generation change, one settings edit or pause, and one possible finite deadline change. Start in Mimic with social features enabled, full participation and no mute. `p2` either reduces the unread limit from two to one, withdraws the grant, removes service coverage or disables social features. Access publication can precede token retirement. A switch to chat only rotates the token. With no switch back, mode equality suffices for the original mode stamp. `VisibleHandover` filters an existing Harness summary by destination generation.

- **Policy reads.** `BeginRead` samples outside the gate. `sample` records the effects of monotone writers so `MarkerMatches` can represent marker invalidation. Rust compares bytes and the configuration stamp. A peer can consume the same bytes. `VerifyRead` keeps the gate through use. A lost proof ends at the retry boundary or leaves an immediate reminder due. Assume valid credentials, readable stores and no independent browser grant expiry.
- **Voice.** Follow one stamped idle message with matching sequence and inbound identity. Fold successful storage and submission under the original token into `RecordVoice`. `RecheckVoice` samples tick settings and checks pending access, mode, reset root and count, token and pause. Model withdrawal before retirement as pending access repair. The transcript patch and subsequent reread each check the token. `ClaimFirst` rechecks the hub and admission mode stamps, enablement, grant and service coverage, expected token, pause, reset epoch and ledger count before marking bootstrap. `ResetSession` includes a ledger commit followed by failed projection publication, so the count can change alone. `GlobalReset` replaces the root and removes the original token. Stop at the first claim or stale settlement.
- **Dispatch.** Start manual queueing at a successful authorized write. The tick observed an idle admitted driver. Changed mode leaves the request queued. Other refusals consume the head. `SyncSchedule` covers one due one-shot with immediate policy acquisition. It can mark the item done before a separate token-checked dispatch. Timer cases assume quota and an eligible proactive target or an active finite deadline. `EditSleep` replaces that deadline. Follow ordinary counted dispatch with a known expected token after successful access admission and repair drain. The separate `wakeReminder` branch is outside this slice.
- **Settlement.** Freeze writers after claim. Stop at task creation or fail preparation after the count write. Assume matching last wake time, no later claim and no token retirement. A failed undo enters the coordinator cache. `Rollback` covers immediate undo, successful drain or an existing durable mention repair. Deferral alone creates no durable record.
- **Snapshot.** Use a normal replacement with a matching open turn, captured budget, two fitting unread messages, enabled inline delivery and an existing grant for sequence 1. The handler ignores its incoming configuration. A verified fresh read supplies both permission and packet limits. `receipts` tracks the physical snapshot slot. Tool receipts, concurrent readers, acknowledgement, null packets and the evidence-only route are excluded.
- **Wait.** Two messages calls at most, one pending agent reservation per token, sufficient budget and a live turn. Operator calls have passed the initial document check. Budget reservation, process map insertion, witness publication, polling and result are distinct. `Probe` filters the live marker by token. `Observe` stops at the protected quiet result. Cleanup removes only matching ownership and evidence. Assume successful cleanup and omit interleavings inside the final file replacement.
- **Other bounds.** No overlapping ticks, repeated policy cycles, busy batching, quota arithmetic, crash recovery, real-time progress, network or tool delivery. The view labels the read sample, live policy, token, reset evidence, receipts, ownership and settlement flags. Use raw states when inspecting a trace.

## Exploration and reachability

Keep all six strict checks and `TypeOK` in the committed configuration. Use a separate scratch exploration with `TypeOK` and deadlock checking to completion. Run each strict property independently so an earlier failure cannot hide the others. Record generated and distinct states, depth, `NoDeadlock`, reached values and shortest traces. Reject incomplete runs and any exploration above 25,000 distinct states.

The following conservative source bound holds (measured full-graph `TypeOK`: 3,880 distinct states). There are six policy cases including pause. Each read has at most four prior samples for a fixed policy and session, doubled for a timeout edit. Including both peer outcomes, idle and verified gives at most 10 read states or 18 with a deadline race.

- Voice has at most `6 × 7 × (2 × 10 + 6)` states across two reads, three intermediate phases and three exits. Snapshots have at most `6 × 4 × (10 + 4)`.
- Before ready, two manual reasons and one reminder have at most `3 × 6 × 4 × (10 + 3)` plus the two manual and two timer starts. From ready, five reasons, four session cases, two deadline cases and ten outcomes give at most `5 × 6 × 4 × 2 × (18 + 10)`. Allow two more states for saved repair.
- Waits have at most `6 × 5 × (4 + 3 × 3 × 5 + 9 × 13)`. With zero calls there are four possible reservation sets. With one call there are three callers, three reservation choices and at most five running, witness and observation combinations. With two calls, each caller pair permits at most 1, 2, 4 or 6 combinations for neither, first, second or both running. Only the latest running generation can own or record a result.

For `NoDeadlock`, a reader can always verify or discard. Each verified phase has a protected successor for either verdict. Preparation permits success or failure and every failure has an undo. A reserved caller can insert. A running handler can publish, observe, be refused or return superseded. With no handler or reservation, an operator can enter until the two-call bound. Only explicit terminal phases and exhausted waits use `Done`.

Check every phase and each literal, boolean polarity, counter value, receipt set, wait position and membership in `TypeOK`. Use these paths to locate missing probes.

- From `inbound`, let a peer finish or interleave any writer for `retry`. Otherwise verify, record, recheck, patch and reread. A fresh final read reaches `firstClaimed`. Rotate, reset or change policy before a check for `skipped`. Read after each edit to cover the sample fields.
- Both manual initial values reach `queued`. Dequeue under unchanged policy, token rotation, withdrawal or a mode switch for settled, discarded, blocked or retained work. A reminder reaches `scheduled` or `dueHeld`. Fire each accepted reason into `ready`. Withdrawal, pause, token rotation and deadline replacement respectively reach `refused`, `suspended`, `invalidated` and `rescheduled`. Claim and launch or fail, optionally defer, then roll back. `repair` starts with the durable flag set.
- From `request`, verify both permitted revisions and grant, deny after rotation or expire after clearing. For `waiting`, reserve on either side of rotation, insert either caller first, replace with an agent or replace an operator with an operator. Publish and observe at each index. Refuse the latest after rotation and release the superseded handler to exhaust both calls.

## Scratch mutations

Use a clean scratch copy per row. Replace one complete line exactly once, including the two leading spaces shown. Keep the property unchanged. Require the new witness to use the edited action. For the denial probe, omit `ExpireOffer` from scratch `Next` for both control and mutation runs so the shorter expiry failure cannot mask the new denial trace.

```text
PolicyProofCurrent (VerifyRead)
  /\ MarkerMatches ->   /\ sample = Stamp
WakeAuthorityCurrent (GrantOffer)
  /\ receipts' = IF sample.rev = "p1" THEN {1, 2} ELSE {1} ->   /\ receipts' = {1, 2}
DenialPreservesReceipts (DenyOffer)
  /\ receipts' = receipts ->   /\ receipts' = {}
SingleCurrentWait (Acquire)
  /\ owners' = {waitLen + 1} ->   /\ owners' = {}
FreshBootstrap (InboundCurrent)
  /\ resetEpoch = 0 /\ resetCount = 0 ->   /\ resetEpoch = 0
LaunchSettlementClean (Rollback)
  /\ counted' = FALSE ->   /\ counted' = counted
```

Expected triggers in order are a peer consuming the marker, a one-message limit, refusal before clearing, the first operator acquisition, a count-only reset after the transcript check and the initial durable repair. Compare the counterexample to Rust at the exact gate and write. Correct model drift without relaxing the requirement. Record a real discrepancy even when the implementation deliberately offers a weaker guarantee.
