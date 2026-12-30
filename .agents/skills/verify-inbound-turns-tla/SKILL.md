---
name: verify-inbound-turns-tla
description: "Model-check HER inbound journal replay, gap recovery, conversation-store migration, live turn execution, wake deadline recovery, and unread delivery receipts with TLA+."
---

# Inbound work and live turn continuity

Sync commit: 6e2795e2

Choose the model at the first disputed boundary. Follow the same event key from journal receipt to turn ownership, then use the ledger, wake claim or offered sequence as the recovery evidence. The models are independent bounded safety checks. They make no fairness or eventual-delivery guarantee.

Use TLC 2.19 with the matching module and configuration under `model/`. Use /statechart with the matching view to inspect competing steps. Retain deadlock checking and all strict invariants in the baseline. Done represents a completed sample. In a trace, distinguish recorded observations and history variables from fields written by Rust.

Measured baseline at `6e2795e2` (WSL TLC 2.19, `CHECK_DEADLOCK TRUE`, all 6 models deadlock-free with 0 unfired `Next` actions; 32/32 isolated holding-invariant mutations caught, 0 missed):

| Model | Strict gen / dist / depth | Full `TypeOK` gen / dist / depth | `NoDeadlock` | `Next` coverage (excl. `Init`) | Holding | Broken (shortest steps) | Mutations |
| --- | --- | --- | --- | --- | --- | --- | --- |
| `InboundJournalReplay` | 86 / 62 / 7 | 6,620 / 3,562 / 51 | pass | 21/21 `Next` (18 distinct-producing; `Defer` 208, `RetireOrphan` 32; `Done` 312) | `TypeOK`, `DurableBeforeScheduling`, `StableIdentity`, `OrderedRecovery`, `OriginalAdmissionPreserved`, `NoDeadlock` | `TerminalRowsStayTerminal` (6), `RetentionProtectsLiveWork` (13) | 5/5 caught |
| `InboundGapRecovery` | 403 / 225 / 7 | 34,149 / 13,192 / 27 | pass | 18/18 `Next` (15 distinct-producing; `RecoverQueued` 398, `RetryNotice` 2,638; `Done` 262) | `TypeOK`, `NoBackfillWake`, `NoFalseClosure`, `RetryClaimsExclusive`, `GapEvidenceRetained`, `NoDeadlock` | `NoDuplicateHistory` (6) | 5/5 caught |
| `ConversationStoreMigration` | 639 / 338 / 6 | 3,927 / 1,679 / 15 | pass | 10/10 non-`Done` + `Done` (54) | `TypeOK`, `OneSchemaTransition`, `AtomicLegacyImport`, `NoEmptyReplacement`, `NoDeadlock` | `ConsistentInspection` (5), `AuthoritativeSourceSelection` (7) | 4/4 caught |
| `LiveTurnExecution` | 2,746 / 976 / 12 | 19,644 / 9,088 / 26 | pass | 33/33 non-`Done` + `Done` (4) | `TypeOK`, `ExclusiveActiveTurn`, `CancellationOwnsSettlement`, `SingleLiveTerminalDecision`, `FailureLineEligibility`, `NoDeadlock` | `AdmissionStillValid` (11), `NoPostStopWork` (14) | 5/5 caught |
| `WakeDeadlineRecovery` | 8,064 / 2,810 / 14 | 8,064 / 2,810 / 14 | pass | 14/14 non-`Done` + `Done` (136) | 8/8 hold | none | 7/7 caught |
| `UnreadDeliveryReceipts` | 3,086 / 1,210 / 17 | 3,086 / 1,210 / 17 | pass | 19/19 `Next` (17 distinct-producing; `RejectRead` 72; `Done` 104) | 7/7 hold | none | 6/6 caught |

A baseline counterexample can mask later failures. For diagnosis, check each named property separately in scratch with `TypeOK`. Do not weaken a property to meet the bound.

## InboundJournalReplay

Follow one conversation with three live inputs in sequence order, one duplicate of key 1, a busy retry, one requeue, a reconnect and one crash. Key 2 is minted once for an identifier-less message. Key 3 lacks the optional admission. Its denied learning sentinel and suppressed visual intake are represented by an empty grant. Key 1 can learn and use legacy media, key 2 can only learn. See `her/src/live_bridge.rs:2676–2771` for key restoration, capture failure and the held write.

Record commits before dispatch. A busy attempt can retry without scheduling. Once an attempt starts under the journal mutex the caller awaits its actual result even across the deadline. The model projects this onto its final transaction. A scan uses the earliest deferred sequence as a cutoff, then checks the queue head again. The worker marks processing after dispatch. A crash loses volatile queue state. The restart transaction interrupts processing, leaving received work replayable.

Only the successful inbox commit of a second mode publication is sampled. The mode file can publish first. Stamped orphans mismatch after the switch. Unstamped orphans use the no-reset legacy branch. A verified hand-back represents unexecuted input. The SQL also permits an explicit return of a provisionally handled hold, which is distinct from an ordinary duplicate. The age cut advances past both seven-day finished and thirty-day interrupted retention. The history sets survive pruning so both strict checks can detect loss.

The protected order covers received work in one queue. Independent conversations, overflow capacity, reset publication, the verdict on an existing turn and physical media processing are outside this model.

### Source anchors

- `her/src/inbound.rs` `event_key:268`, `run_retryable_with_budget:401`, `record_with_media_policy:565`, `requeue_unsubmitted:604`, `record_inner:1605`, `publish_mode_change:1724`, `mark_handled_inner:1748`, `transition_inner:1767`, `admitted_replayable_with_seq_inner:1809`, `recover_interrupted_inner:1851`, `settle_events_inner:2064`, `conversation_events_with_voice:2349`, `prune_inner:2635`
- `her/src/live_bridge.rs` `journal_key:194`, `replay_admitted:262`, `retry_history:399`, `split_admitted_preserving_order:497`, `preserve_deferred:526`, `reconnect_with_deferred:538`, `drain_next_batch_admitted:617`, `next_replay_admitted:812`, `replay_current:877`
- `her/src/social_state.rs` `capture_admission_with_epoch:840`, `validate_admission_now:921`
- `her/src/chat.rs` `dispatch:1880`, `worker_with_defer_counter:1973`
- `her/src/turn_recovery.rs` `hand_back:538`, `orphans:1124`

### Properties and harm

- `TypeOK` All keys, stages and permissions stay in their domains. Invalid rows could bypass replay checks.
- `DurableBeforeScheduling` Scheduling requires a committed live receipt. A crash could otherwise lose the input.
- `StableIdentity` Replay uses the stored key even without a message ID. Reminting breaks deduplication.
- `OrderedRecovery` No scheduled key passes a deferred predecessor in this conversation. Overtaking reverses chat context.
- `OriginalAdmissionPreserved` A replay cannot gain learning or media rights. An upgrade exposes restricted content.
- `TerminalRowsStayTerminal` Handled input must never return to the queue. A duplicate could trigger a second answer. **Expected counterexample.** Finish key 1, prune its row, then receive the same message ID. INSERT OR IGNORE can insert it again after deletion.
- `RetentionProtectsLiveWork` Pending recovery must keep its evidence. Deleting an orphan prevents safe replay. **Expected counterexample.** Crash in processing, interrupt on restart and defer orphan verification beyond 30 days. Prune deletes the still-needed row.

## InboundGapRecovery

Start with an earlier last-seen time. One reconnect transaction opens a group window and a private window with unverified history. Only the group can fetch. Two worker candidates may each acquire once. The process-wide compare-and-exchange excludes a second owner. The manual route at `her/src/console.rs:8736–8745` only clears attempts and backoff. A losing guard acquisition has no state change.

The two pages overlap on one in-window message, also delivered live. Page two can reach the lower time boundary with an older out-of-window entry. At most one fetch error per page is allowed across workers. Dropped entries accumulate. Missing cursors and no progress share the stalled outcome. Unknown and unsupported results share the unresolved class. A separate check records the coverage verdict before the result transaction. A backfill receipt is never a live scheduling request.

Notice state samples the private gap, including queued recovery and ambiguous delivery. The latter leaves the stored state unknown. The visible set tracks unresolved rows independently. The model assumes a single live bridge and omits the notifier transport, backoff clock arithmetic and gateway completeness beyond returned evidence.

### Source anchors

- `her/src/inbound.rs` `event_key:268`, `record_inner:1605`, `record_backfilled:1705`, `open_gap_inner:2446`, `set_gap_result_inner:2480`, `recover_queued_gap_notices:2582`, `transition_gap_notice:2602`, `prune_inner:2635`, `reset_gap_retries:2686`, `retryable_gaps:2697`, `backfill_window:2799`, `open_reconnect_gaps_inner:2905`, `retry_unresolved_gaps:2958`, `try_acquire:2991`, `spawn_gap_recovery:3006`, `parse_history_message:3084`
- `her/src/dependency_watch.rs` `report_unresolved_gaps:436`, `report_gaps_with:446`
- `her/src/admin_alert.rs` `save_gap_notice_outcome:387`

### Properties and harm

- `TypeOK` Workers and pages stay bounded. An invalid cursor could skip evidence.
- `NoBackfillWake` History never schedules a live response. A backfill wake could answer an old conversation.
- `NoFalseClosure` Only verified coverage closes the window. Unsupported, incomplete or stalled history could hide missing messages.
- `NoDuplicateHistory` An overlapping event should contribute at most one row. Duplicate history distorts context. **Expected counterexample.** A whitespace-only ID survives parse_history_message. Each event_key call mints another identity, so live plus backfill or overlapping pages create two rows.
- `RetryClaimsExclusive` Only one worker can fetch the gap. Concurrent owners could overwrite results.
- `GapEvidenceRetained` Unresolved gaps remain visible. Successful delivery must not erase a recovery obligation.

## ConversationStoreMigration

Race two writers with one reader. Cases 0–2 cover no database with optional absence, required absence or valid legacy input. Cases 3–4 cover v2 with malformed or valid history. Cases 5–6 are migrated v3 and v4 with remnants. Case 7 is a restored v3 schema lacking the marker. A populated import has one turn and one report. The malformed sample is a parse failure.

Checked paths and compatible legacy columns are assumed on successful inspection. Cold validation precedes creation or WAL negotiation. WAL persists across one interrupted import. An immediate transaction re-reads the version, installs schema through v4 and rechecks the source unless already marked. The marker, turns and reports commit together. Retirement models the first file removal, so a reader may still observe JSONL after commit. The report file cannot affect the selected read source.

Inspection of version zero and schema emptiness shares a read transaction. The marker query runs on the same connection after release. Missing JSONL causes one new probe. The strict checks compare the snapshots actually used and precedence at source selection, even when a read could be linearized earlier. Existing-only probes refuse missing, unmigrated or non-WAL stores. Restore orchestration, filesystem attacks and subsequent turn verdicts are separate concerns.

### Source anchors

- `her/src/harness/store.rs` `ensure_schema_in_tx:152`, `checked_database:340`, `check_legacy_schema:438`, `open_write_with_wait:459`, `try_existing_ledger:526`, `enable_wal:568`, `open_read_only_if_migrated_with_wait:651`, `ledger_migrated:676`, `open:780`, `inspect_read_only_with_deadline:809`
- `her/src/harness/store/verbatim.rs` `create_schema:12`
- `her/src/turn_ledger.rs` `legacy_for_import:551`, `check_cold_ledger:573`, `migrate_legacy_in_tx:591`, `retire_legacy_files:632`, `ensure_migrated_if_legacy:642`, `read_source_with:689`
- `her/src/social_state/access.rs` `legacy_evidence_required:780`

### Properties and harm

- `TypeOK` Both writer positions and reader observations must be defined. Invalid phases can skip verification.
- `OneSchemaTransition` Only one opener upgrades to v4. Competing initializations can overwrite schema work.
- `AtomicLegacyImport` Turns, reports and migration marker become visible together. Partial import loses history or repeats notices.
- `AuthoritativeSourceSelection` A legacy read must not select remnants once SQLite has committed. Stale reads could miss later decisions. **Expected counterexample.** Snapshot v2, commit the import, then read JSONL before retirement. read_source_with only retries after absence. This violates selection-time precedence even if both copies still agree.
- `NoEmptyReplacement` Missing required or malformed evidence must block initialization. An empty replacement hides past turns.
- `ConsistentInspection` Version and migration metadata must describe one snapshot. A mixed view may misclassify a restored database. **Expected counterexample.** Inspect v3, let a writer commit v4, then read the marker. The version and empty check share a transaction, but ledger_migrated runs later. Case 7 also changes the marker.

## LiveTurnExecution

Two foreground requests contend for one conversation gate. Chat deduplicates pending event keys before sending work to a per-key worker. The modeled engine path follows reserved2 through the shared harness. The release guard precedes the conversation lock. The second request may expire while blocked. After admission the handler owns a separate per-turn file lock. A running or paused store row blocks another admission.

The hub supplies a dispatch token and deadline together at `her/src/reserved2.rs:3402–3411`. The optional admission is assembled separately at lines 3308–3359. The model also samples the omitted dispatch pair accepted by the engine. Only stamped requests compare expected resets in the begun transaction. Replacement represents a generation change, with reset when stamped. Time can expire behind the gate, during ledger preparation or after the cap probes. An omitted dispatch deadline still gets a derived budget.

Attempt recording, handler lock, tool check, running commit, acceptance and actual submission are distinct. The sample uses at most one outstanding blocking tool effect. A cap stop can race the last watch sample and the call. Revocation and settlement precede handler release on the interrupted path. Acceptance may race harness work. The bridge records a cancellation claim separately from the terminal write. Observation sleep is a cancellation-owned completion. Ordinary completion uses the checked end transaction. The RPC-specific observe_completion helper is test-only. cancel_with_reason skips open harness rows.

The line branch assumes a configured, live, audible, non-reminder turn with no prior send batch. It distinguishes final route exhaustion, refusal, local failure and cancellation. Effects include call initiation only. Provider behavior, delivery retries, historical RPC reconciliation and repair after process death belong elsewhere.

### Source anchors

- `her/src/turn_engine.rs` `turn_gate:46`, `cancel:325`, `revoke_epoch_for_repair:360`, `cancel_with_reason:788`, `admit_turn_adapter:839`, `run_inner:868`, `run_reserved2:934`, `begin_ledger_turn:1376`, `finish_attempt:1557`, `finalize_cancellation:1671`, `retire_expired_timeout_before_admission:1804`, `expire_unadmitted_harness:1860`, `send_persona_failure_line:1968`, `send_persona_failure_line_probe:2012`, `execute_admitted:2381`, `run_harness:2446`
- `her/src/harness.rs` `admit_with_delivery:1874`, `settle_turn:2085`, `turn_owner:2139`, `tool_loop:2222`, `check_time:3905`, `check_bound:3918`, `model_step:3948`
- `her/src/harness/store.rs` `admit_with_briefing:1764`
- `her/src/turn_ledger.rs` `begin_record_checked:3024`, `end:3126`, `end_cancellation:3153`, `end_checked:3183`, `observe_completion:3292`, `claim:3347`
- `her/src/chat.rs` `dispatch:1880`, `worker_with_defer_counter:1973`
- `her/src/reserved2.rs` `tick:2276`

### Properties and harm

- `TypeOK` Turn IDs, results and control states stay in range. A bad owner ID could release the wrong turn.
- `ExclusiveActiveTurn` Only the gate holder can execute. Concurrent foreground turns would interleave replies.
- `AdmissionStillValid` Running admission must still have valid time and generation. Stale admission commits a user fact even if later work stops. **Expected counterexample.** After Verify, expire or replace before Admit. The store transaction checks competing turns but does not repeat the time or token check. Later checks can still prevent submission.
- `CancellationOwnsSettlement` An outstanding effect keeps its handler owner through settlement. Early release lets repair race a live effect.
- `SingleLiveTerminalDecision` Completion and cancellation cannot both publish terminal decisions. Conflicting outcomes misdirect recovery.
- `NoPostStopWork` Once the harness stop watch is set, no new model or tool dispatch may start. A late call can incur cost or effects. **Expected counterexample.** Publish the watch after CheckModel or CheckWorker and before Submit or DispatchTool. The last sample and the call are distinct. This witnesses call initiation, not confirmed network delivery.
- `FailureLineEligibility` Only terminal route exhaustion can initiate the persona line. A refusal or cancelled request must stay silent.

## WakeDeadlineRecovery

Sample a provisional hub repair or a terminal startup pass on one finite sleep. A is the original obligation, B a later operator setting. A fresh default denotes a new obligation. The ledger claim precedes consumption at `her/src/turn_engine.rs:1095–1106`. Consumption clears the timestamp without setting the retirement bit. Startup expiry instead retires an owned timeout, even if already cleared. Ordinary elapsed sleep and observation sleep may draw a default. A stale terminal claim also encounters a retired configuration.

The hub retains failed repairs in memory. Startup can retry from ledger evidence. One inconclusive operation can occur before successful repair or safe dismissal. Claim selection uses one matching confirmation chain, no later live wake, settled outbox evidence and two possible token generations. The new generation is unrelated and has no owned repair marker. A rotation between selection and update must still fail the state-gate comparison. Production repair supplies the token. The unscoped wrapper at line 2089 is test-only. Startup retirement omits the token and relies on matching confirmation and wake ownership.

The independent cancellation queue samples a fresh reply-check snapshot, a nonexpired request and one possible move from time 1 to 2. The hub takes requests before pumping timers. Sleep is excluded from this queue. Equal timestamps are indistinguishable within the same kind and key. Initial wake claims, launch rollback, wait leases, active-session attachment and cap arithmetic are outside this reconstruction check.

### Source anchors

- `her/src/reserved2.rs` `rearm_dropped_provisional_sleep_inner:14`, `drain_rearm_pending:632`, `remember_timeout_deadline:653`, `apply_timer_cancels:1074`, `pump_timers:1099`, `refresh_recovered:2201`
- `her/src/wake_sm.rs` `clear_deadline:787`, `consume_deadline:842`, `retire_deadline_for_recovery:862`, `finish_observation_sleep:964`, `rearm_interrupted_wake:997`, `turn_cap_at:1440`
- `her/src/turn_recovery.rs` `wake_claim_for_rearm:567`, `retire_expired_timeout_if_needed:604`, `rearm_reserved2_if_needed:623`, `retire_pending_startup_timeout:1315`, `rearm_startup_terminal_sleeps:1336`
- `her/src/social_state.rs` `rearm_interrupted_reserved2_wake:2089`, `rearm_interrupted_reserved2_wake_checked:2131`, `consume_reserved2_deadline:2668`, `retire_reserved2_deadline_for_recovery:2690`
- `her/src/schedule.rs` `request_timer_cancel:1449`, `take_timer_cancels:1470`
- `her/src/turn_engine.rs` `run_reserved2:934`, `retire_expired_timeout_before_admission:1804`, `expire_unadmitted_harness:1860`

### Properties and harm

- `TypeOK` Claim, token and timer identities stay bounded. A bogus generation could authorize a stale wake.
- `RetiredDeadlineNeverReturns` No deadline may return while retirement stands. Restart could otherwise repeat a timed-out wake.
- `FutureDeadlinePreserved` A failed wake must restore the original valid future sleep. Redrawing it could miss the agreed wake time.
- `ReplacementWins` A later confirmed setting survives repair. Overwriting it ignores an operator change.
- `GenerationScopedRepair` An unrelated token cannot inherit a repair write. A retired conversation could otherwise wake its successor.
- `CancelTargetsObservedTimer` The cancel queue can only clear the observed time. A new reminder could be silently lost.
- `RepairBeforeFinalLoss` A failed read or write keeps retry evidence. Dropping it could strand a finite sleep.

## UnreadDeliveryReceipts

Two safe sequence numbers are buffered, then urgent sequence 3 arrives. The first read offers 1. The next snapshots the remaining buffer. The token can rotate once while a read or acknowledgement waits. The two requests target 1 and 3 and may arrive in either order. A separate probe omits throughSeq. Only the no-agent-header administrative clearAll call may clear without a cursor. Agent writes repeat token validation under the state gate.

The prefix test is equivalent to stopping before the first unseen buffered message. Grants here are process receipts in the active epoch. Offered history and the largest committed mark are independent observations. A successful acknowledgement of an urgent prefix already has offer evidence in this sample. A turn-specific coverage query must precede journal handling and queue removal. Each token corresponds to one turn. Eviction, invalid number formats, external grant creation and wait leases are outside the bound.

One optional hold starts with baseline 2. New input can trigger revision or encounter the exhausted budget. The latter permits a fixed-deadline send. An arrival after the last check alone does not supersede the plan. A revision stops dispatch, records discard and settles the reservation before publishing receipts. The sample follows successful persistence. It excludes send-outbox crash recovery and actual transport.

### Source anchors

- `her/src/wake_snapshot.rs` `urgent_delivered_seqs:151`, `receipt_turn_epoch:166`, `note_urgent_delivery_epoch:173`, `note_offered_receipts_epoch:212`, `attach_receipts_conv:269`, `write_state_receipts:290`, `read_through_seq:302`
- `her/src/console_agent.rs` `wake_snapshot:21`, `try_forward_send:687`, `requested_through:1748`, `acknowledge:1762`, `mark_read:1789`, `mark_read_inner:1802`
- `her/src/conversation_state.rs` `push_unread:1249`, `acknowledge_unread:1266`
- `her/src/console_reply.rs` `revision:74`, `publish_revision:131`, `hold:154`
- `her/src/reserved2.rs` `settle_turn_coverage:2243`
- `her/src/harness/tools.rs` `delivered_urgent:123`
- `her/src/console.rs` `handle_unread_from_state_with_auth:1404`, `note_model_seen_with_auth:1595`, `run_send_items:6401`, `social_projection_request_doc:7786`

### Properties and harm

- `TypeOK` Only buffered IDs, known turns and valid watermarks are admitted. Invalid cursors could skip messages.
- `AcknowledgedMeansOffered` Every buffered message removed by an agent must have been offered to that generation. Guessing a cursor could hide unread input.
- `MonotonicWatermark` The committed watermark cannot regress on delayed acknowledgement. Regression reopens old ranges.
- `NoArrivalLoss` A prefix acknowledgement cannot remove later arrivals. A new urgent message could disappear.
- `UrgentCoverageIsExact` Only delivery of the urgent sequence to the queried turn can suppress follow-up. Stale evidence could silence a needed response.
- `RevisionProtectsUnsentWork` A superseded bubble cannot dispatch. Sending it would expose an obsolete reply.

## Scratch mutations

Use a clean scratch copy for each row. Apply the literal single-line substitution only in the named module. Run the corresponding invariant and TypeOK with the matching configuration in scratch. Expect the mutant to violate that property. Restore the clean copy between checks. For baseline failures use the unmodified witnesses above.

### InboundJournalReplay.tla

- `TypeOK`  `saved = 0` -> `saved = 4`
- `DurableBeforeScheduling`  `scheduled' = scheduled` -> `scheduled' = TRUE`
- `StableIdentity`  `key' = pick` -> `key' = 4`
- `OrderedRecovery`  `pick' = First(Eligible)` -> `pick' = CHOOSE i \in Pending : \A j \in Pending : i >= j`
- `OriginalAdmissionPreserved`  `rights' = rights \cup (policy[pick] \cap {"media"})` -> `rights' = Grants`

### InboundGapRecovery.tla

- `TypeOK`  `page' = IF ready THEN 1 ELSE page` -> `page' = 3`
- `NoBackfillWake`  `wake' = wake` -> `wake' = TRUE`
- `NoFalseClosure`  `status' = IF verified THEN "recovered" ELSE "unknown"` -> `status' = "recovered"`
- `RetryClaimsExclusive`  `Cardinality(owners) = 0` -> `TRUE`
- `GapEvidenceRetained`  `visible' = visible` -> `visible' = {}`

### ConversationStoreMigration.tla

- `TypeOK`  `snapshot = 0` -> `snapshot = 1`
- `OneSchemaTransition`  `IF version < 4 THEN upgrades + 1 ELSE upgrades` -> `upgrades + 1`
- `AtomicLegacyImport`  `reports' = IF marked THEN reports ELSE legacy` -> `reports' = reports`
- `NoEmptyReplacement`  `ValidSource == sample # 3 /\ (~Required \/ legacy)` -> `ValidSource == sample # 3`

### LiveTurnExecution.tla

- `TypeOK`  `gate' = 0` -> `gate' = 3`
- `ExclusiveActiveTurn`  `running' = {gate}` -> `running' = Turns`
- `CancellationOwnsSettlement`  `owner' = owner` -> `owner' = FALSE`
- `SingleLiveTerminalDecision`  `decisions' = decisions \cup {Decision}` -> `decisions' = {"completed","cancelled"}`
- `FailureLineEligibility`  `/\ result = "failure"` -> `/\ result = "refusal"`

### WakeDeadlineRecovery.tla

- `TypeOK`  `expected = 0` -> `expected = 3`
- `RetiredDeadlineNeverReturns`  `deadline = "none" /\ ~retired` -> `deadline = "none"`
- `FutureDeadlinePreserved`  `THEN "A" ELSE "default"` -> `THEN "default" ELSE "default"`
- `ReplacementWins`  `SameToken /\ ~newConfig /\ deadline = "none"` -> `SameToken`
- `GenerationScopedRepair`  `SameToken == expected = epoch` -> `SameToken == TRUE`
- `CancelTargetsObservedTimer`  `timer' = IF timer = 1 THEN 0 ELSE timer` -> `timer' = 0`
- `RepairBeforeFinalLoss`  `pending' = TRUE` -> `pending' = FALSE`

### UnreadDeliveryReceipts.tla

- `TypeOK`  `last' = 3` -> `last' = 4`
- `AcknowledgedMeansOffered`  `Prefix(n) \subseteq seen` -> `TRUE`
- `MonotonicWatermark`  `Advance(n) == IF n > mark THEN n ELSE mark` -> `Advance(n) == n`
- `NoArrivalLoss`  `Remaining(n) == unread \ Prefix(n)` -> `Remaining(n) == {}`
- `UrgentCoverageIsExact`  `coverage' = IF urgent = epoch THEN "found" ELSE "miss"` -> `coverage' = IF urgent # 0 THEN "found" ELSE "miss"`
- `RevisionProtectsUnsentWork`  `plan' = "settle"` -> `plan' = "send"`
