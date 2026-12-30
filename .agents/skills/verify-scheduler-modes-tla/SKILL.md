---
name: verify-scheduler-modes-tla
description: "Model-check HER task scheduler recovery, reminder creation/approval/dispatch recovery, and cross-store participation mode publication with TLA+."
---

# Verify scheduler recovery and participation modes

Sync commit: 6e2795e2

Use this skill when a scheduler, reminder writer, mode publisher or replay reader changes. Each stem in `model/` pairs a TLA+ module with its own `.cfg` and `.view.mjs`. Use /statechart for the matching model. Read the shortest counterexample from the first durable change, then compare it with the source map below.

Measured baseline at `6e2795e2` (WSL TLC 2.19, `CHECK_DEADLOCK TRUE`, all 3 models deadlock-free with 0 unfired `Next` actions; 16/16 isolated holding-invariant mutations caught, 0 missed):

| Model | Strict gen / dist / depth | Full `TypeOK` gen / dist / depth | `NoDeadlock` | `Next` coverage (excl. `Init`) | Holding | Broken (shortest steps) | Mutations |
| --- | --- | --- | --- | --- | --- | --- | --- |
| `TaskSchedulerRecovery` | 3,202 / 1,064 / 9 | 40,080 / 10,691 / 25 | pass | 17/17 TLC counters (19 named `Next` disjuncts; 15 distinct-producing; `Refresh` 1; `Done` 2,073) | `TypeOK`, `OneActiveExecutor`, `AccurateRecovery`, `TerminalCancellationOrder`, `NoDeadlock` | `OneRunPerSlot` (8), `ManualIdempotency` (11) | 4/4 caught |
| `ReminderScheduleRecovery` | 109 / 83 / 4 | 18,480 / 6,333 / 23 | pass | 22/22 TLC counters (23 named `Next` disjuncts; 20 distinct-producing; `Retry` 155; `Done` 906) | `TypeOK`, `CurrentRetirementOnly`, `OwnerPausePreserved`, `CapacityIncludesPending`, `OneDueClaim`, `FreshDeliveryAuthority`, `NoDeadlock` | `ClaimHasDisposition` (3) | 6/6 caught |
| `ParticipationModePublication` | 2,715 / 2,340 / 16 | 6,816 / 5,332 / 36 | pass | 26/26 TLC counters (27 named `Next` disjuncts; 25 distinct-producing; `Done` 931) | `TypeOK`, `EffectiveChangeCreatesRevision`, `OldAuthorityRetiredFirst`, `UnverifiedDoesNotReadmit`, `RetirementMarkerPersists`, `ConfirmedFileOutranksLateFailure`, `NoDeadlock` | `OldInboxCannotCrossMode` (15) | 6/6 caught |

A first violation can stop exploration early. For complete coverage, check the remaining properties individually in scratch copies and retain the strict shipped configurations.

All three models check safety over bounded call sequences. They assume fresh identifiers, well-formed input stores and process crashes that preserve completed file replacements. They do not simulate power loss, filesystem corruption, arbitrary external writers, fairness or eventual progress. Terminal observations stutter. Rejected operations with no relevant state change may be omitted.

## TaskSchedulerRecovery

Use this for system jobs, the run log and cancellation. Conversation reminders have a separate store.

| Invariant | Expected property and harm |
| --- | --- |
| TypeOK | Run keys, phases, owners, observations and the three-record budget stay in range. Invalid log or lock states would make recovery evidence unreliable. |
| OneRunPerSlot | At most one run across the cumulative execution history (`allRuns`) covers a task and resolved slot, including a missed-slot record. A second start can repeat a scheduled side effect. **Expected violation after compaction.** |
| ManualIdempotency | Reusing a request ID across the cumulative execution history (`allRuns`) returns the first run for that task or conflicts for a different task. A second accepted run or a wrong reply can repeat work or point at someone else's job. **Expected violation after compaction.** |
| OneActiveExecutor | At most one dispatcher or surviving ordinary group owns the task. Overlap can corrupt shared output. |
| AccurateRecovery | Recovery may append terminal unknown only with a free task lock and no surviving recorded group. Premature settlement makes live work appear safe to replace. |
| TerminalCancellationOrder | A cancellation accepted under the local mutex must precede terminal publication. A late acceptance falsely promises to stop completed work. |

The other four checks are expected to hold. **Expected witnesses.** Because `compact_locked` prunes finished records and `claim` / `record_missed` inspect retained history only, no permanent key index prevents replay after compaction:
- **OneRunPerSlot** (8 steps): `TickFold → TickNext → RecordMissed (fold) → Release → RecordMissed (next) → Compact (drops fold) → Release → Claim (fold)`.
- **ManualIdempotency** (11 steps): `TickFold → Claim (requestA) → Register → Admit → MarkRunning → Finish → Release → RecordMissed (fold) → Compact (drops requestA) → Release → Claim (requestA)`.

### Bounds and source map

- `her/src/tasks.rs` — `resolve_civil_slot` 51–53, `next_due` 59–79, `Due::dedup_key` 302–304, `Scheduler::tick` 335–344, `refresh_schedules` 370–374 and `set_schedule` 378–383. Two dispatcher observations can present the same daily key. The first slot uses the first instant of a fold. A changed refresh can skip it. The next slot is strictly later. The slot set represents keys available to delayed callers, not a catch-up queue. Calendar arithmetic and other schedules are outside the model.
- `her/src/tasks.rs` — `on_due` 434–446 passes only the slot key. `manual` 449–451 passes only a request ID. `start` 453–486 claims, registers the flag and later locks cancellation through finish and removal. `cancel` 489–497 sets a flag only for a registered local run. `CommandExecutor::execute` 566–587 holds admission through `mark_running(None)`. `her/src/console_schedule.rs` — `trigger` 655–682 rejects a missing or invalid manual ID. Two valid manual IDs and one accepted cancellation are in scope.
- `her/src/supervisor.rs` — `limits` 247–259 allows one retained finished run. `RuntimeExecutor::execute` 293–300 rechecks desired state. `task_api_with_clock` 348–370 and 392–428 recovers before dispatch and selects admission. The watchdog login at 859 supplies neither key, modeled separately as repeatable `login`. `her/src/schedule.rs` — `admit_scheduled` 1425–1432 holds the schedule lock on success and refuses a paused or unreadable job. Ordinary successful admissions and scheduled refusal are represented. Job internals and policy configuration are outside scope.
- `her/src/task_runs.rs` — `fold` 394–440 ignores later events after a terminal result. `record_missed` 527–560 checks under the history gate and can record an uncovered slot. `claim` 565–666 checks retained IDs and keys at 589–603 before trying the task lock, checking groups and appending queued. Two dispatchers share one task. The model samples monitor writes between runs, allows competing claims during execution, and ends a probe on duplicate, conflict or busy. Run positions distinguish retained records. The tail alone can be unfinished.
- `her/src/task_runs.rs` — `mark_running` 803–826, `finish` 877–895 and `compact_locked` 466–485. Append precedes optional atomic compaction under the same gate. The byte threshold is an input abstracting other history. Only finished, non-surviving records can drop. The three-record bound counts records before deletion.
- `her/src/task_runs.rs` — `recover` 671–690, `lost_process` 773–775 and `surviving_task_group` 779–785. One crash releases the lock before recovery. A separate prior PID-bearing fixture starts unfinished or already terminal with a surviving group. Assume a sound recorded-group observation where supported. `her/src/process_tree.rs` — `process_group_alive` 104–105, 150–152 and 774–791. The Windows implementation returns false. This check does not establish containment of unrecorded descendants or Windows job objects.

## ReminderScheduleRecovery

Use this for the schedule document, group approval and transfer to the wake coordinator. Subsequent wake execution, message delivery, owner notice transport and timer windows belong elsewhere.

| Invariant | Expected property and harm |
| --- | --- |
| TypeOK | Reminder statuses, approval epochs, tick stamps and dispatch evidence stay valid. Invalid combinations could hide or invent a claim. |
| CurrentRetirementOnly | Visible or approved requests must belong to the current retirement epoch. A stale request must never regain authority after reentry. |
| OwnerPausePreserved | Automatic settlement may resume only an automatic pause. Overriding the owner's pause could cause unwanted contact. |
| CapacityIncludesPending | Active and paused HER items plus pending creates fit both configured limits. Ignoring a reservation can overbook the conversation. |
| OneDueClaim | Each modeled occurrence enters claim history at most once. A repeated claim can send duplicate reminders. |
| ClaimHasDisposition | Every claim must already have a handoff, durable retry obligation or explicit loss classification. Otherwise a crash can silently erase the reminder. **Expected violation.** |
| FreshDeliveryAuthority | A claim requires the same Mimic revision and current permission under the verified gate. A stale scan must never consume withdrawn work. |

**Expected witness.** Follow `CreatePrivate → Peek → CheckPolicy → ClaimDue`. The one-shot is done and history records a run. The claimed vector is volatile. The strict property already fails here, even before `Crash → Restart` can show the lost obligation. A recurring item alone gives a shorter trace because its due time advances. `Enqueue` and preparation retries are also volatile. No loss marker or durable pending-delivery entry appears in the inspected path. The other six checks are expected to hold.

### Bounds and source map

- One conversation starts with a recurring HER item. Before the first scan (tick sentinel 3), add an earlier one-shot directly in a private conversation or reserve it via one group approval. The two routes are exclusive. One competing request tests the full queue. Both caps are two, with no unrelated items. Valid timing and one due occurrence per item are assumed. A manual run can target the paused, already due recurrence. `her/src/settings/registry/schedule.rs` — cap definitions 59–91.
- `her/src/harness/tools.rs` — `dispatch_for_turn` 528 and 570–610 rechecks under the config gate and releases it before notification. `her/src/harness/reminders.rs` — `dispatch` 53–69, `run` 71–183 and `notify_owner_group_approval` 185–201. Omitted repeat defaults to once. Notification conveys no decision authority.
- `her/src/schedule.rs` — `current_queue` 326–331, `apply_retirement` 333–343, `set_mode_pause` 345–359, `update_reminder` 702–708, `update_locked` 710–735 and `settle_mode` 739–761. Retirement and a successful edit share one locked replacement. A failed edit publishes neither. A stale queue may remain on disk but `approvals_in` 1024–1031 hides it. `set_item_paused_in` 927–952 preserves owner intent even when already paused. Model one Mimic to ChatOnly to Mimic round trip, including missed settlement. Global activity is unpaused. The automatic pause uses the same mode flag as `pause_active_by_mode` 955–965 and `resume_mode_paused` 968–978.
- `her/src/schedule.rs` — `check_her_capacity` 539–577, `create_in` 791–834, `request_group_approval_in` 1058–1104, `approve_group_approval` 1163–1226 and `deny_group_approval` 1262–1279. Approval removes its own reservation before rechecking capacity. `resolve_owner_approval_command` 1734–1786 and 1805–1825 rechecks the admitted stamp and current owner. `her/src/console_schedule.rs` — `item_action` 313–352 and `approval_action` 354–382 use fresh gated selection without requiring an expected revision. Assume an authorized caller and a named request. Edits to text and timing are excluded.
- `her/src/schedule.rs` — `next_after` 94–113, `run_now_in` 1322–1331 and `claim_due_with` 1352–1409. An unlocked due scan precedes a protected reread. Earliest eligible item wins per conversation. Lines 1390–1409 clear run-now, complete or advance, and append history in the schedule update. `her/src/social_state.rs` — `acquire_wake_policy` 1054–1079 checks the snapshot and returns the gate held through that update. A mode round trip or withdrawal can intervene before the check.
- `her/src/reserved2.rs` — `sync_schedule` 1140–1209 checks idle drivers, current selection, social enablement, verified pause and fresh permission at 1183–1198, then pushes to ready at 1204. `tick` 2276, 2900–2909, 2943–2957, 3114–3137 and 3214–3258 cover retry, adoption and wake handoff. `adopt_selection` 1231–1241 calls `drop_everything` 545–567. A changed stamp clears ready and retries. Model one crash, restart and repeatable preparation retry with timing and count abstracted. Handoff ends at successful wake claim.

## ParticipationModePublication

Use this for publication across social state, mode file, affinity, inbox and reminder settlement. Individual credential retirement, access reset, browser verification, queue consumption and subsequent turn execution are outside this model.

| Invariant | Expected property and harm |
| --- | --- |
| TypeOK | File generations, verification results, transaction phases and row identities remain valid. Invalid evidence could falsely authorize recovery. |
| EffectiveChangeCreatesRevision | Every effective mode or active ClosedAgent preset change gets a fresh revision. Reuse could let stale work pass a mode check. |
| OldAuthorityRetiredFirst | The new file cannot take effect until old social tokens have been replaced. Otherwise an old session could retain access. |
| UnverifiedDoesNotReadmit | Inconclusive replacement must leave withdrawn or newly requested affinity scopes fenced. Restoring either can grant unintended access. |
| OldInboxCannotCrossMode | An earlier admitted live row must never reach a handler under an incompatible selection. Replaying it can act on a message in the wrong mode. **Expected violation for a legacy row.** |
| RetirementMarkerPersists | Exiting Mimic records retirement and returning preserves the marker even if schedule settlement lagged. Dropping it could revive old approvals. |
| ConfirmedFileOutranksLateFailure | Confirmation requires the appropriate readbacks and sync. A late SQLite failure cannot negate the installed file or select rollback. Misclassification could restore the wrong permissions. |

**Expected witness.** Start with two previously eligible live receipts queued at revision zero. One has persisted admission and one predates those columns. Change Mimic to ChatOnly, reserve the inbox, write social, check the staged file and rename. Crash before SQLite commit. The open transaction aborts and both receipts remain. After repair and cold reconnect, the stored admission rejects the bound row. With no intervening reset, the legacy row passes the legacy check and takes the new queue stamp because the old in-memory stamp vanished. It reaches `Dispatch`. A late failed commit followed by a crash has the same risk. Surviving SQLite rows alone do not establish execution. The other six checks are expected to hold.

### Bounds and source map

- `her/src/console.rs` — `handle_mode_post_for` 4839–4844 forwards optional preset and expected selection. `her/src/social_state.rs` — `stored_selection` 979–1025, `set_mode` 1119–1146 and `set_mode_isolated_locked` 1148–1196. Omission skips comparison. A supplied pair compares mode and even the inactive stored preset. A stale preset represents a mismatch. Omitted preset preserves the stored value. Two presets include the empty/default value. Only an active ClosedAgent preset edit changes effective selection. `her/src/mode.rs` — `supports_reminders` 57–59 allows only Mimic.
- Start in Mimic or ClosedAgent and select any of the three modes, including equivalent saves. A confirmed ChatOnly exit can be followed by a return to Mimic. Model two relative social generations per call, renaming fresh to old at the next call. One ordinary affinity scope is allowed in companion modes only. The separate owner conversation is covered under all three policies. Assume readable inventory, working affinity writes, one process crash and eventual access to a nonempty schedule for repair.
- `her/src/social_state.rs` — `set_mode_isolated_locked` 1217–1255 acquires the config gate, prepares affinity, rotates in memory, takes transport authority, stages the file and marks revocation. `her/src/conversation_state.rs` — `rotate_all_tokens` 1509–1517 calls `rotate_token` 1211–1217. `her/src/config_tx.rs` — `prepare_for_modes` 699–735, `mark_revoking_before_publish` 737–743, `rollback_revoking` 745–751 and `mark_readmitted_after_publish` 753–759. Assume the affinity store exists.
- `her/src/runtime.rs` — `AuthorityGuard::write_social_once` 134–140, `stage_mode_once` 142–150 and `StagedMode::publish` 172–213. `her/src/guarded_file.rs` — `commit_with_status` 389–397 replaces before syncing the parent. The staged check, replacement, barrier, installed read, retry and second read are distinct. An unreadable installed file can leave a real replacement unverified.
- `her/src/inbound.rs` — `Journal::publish_mode_change` 1724–1739 reserves and updates live received rows inside an immediate transaction. `her/src/social_state.rs` — `set_mode_isolated_locked` 1256–1276 writes social then mode inside that callback. SQLite commits afterward at `her/src/inbound.rs` 1738. A late error models a commit that did not stick. Equivalent saves bypass the inbox and token changes. Lines 1278–1319 of `her/src/social_state.rs` settle affinity from file status, release the config gate and attempt reminder settlement even after a late inbox failure. `recover_reminders_under_restore` 1330–1346 reads the current stamp. `set_paused` 1404–1436 shares the outer interaction lock and accepts an omitted expected pause. A concurrent pause writer cannot interleave inside that span.
- `her/src/inbound.rs` — `decode_admission` 870–909, `record_inner` 1605–1635 and `admitted_replayable_with_seq_inner` 1809–1836 allow missing admission. `her/src/social_state.rs` — `validate_admission_now` 921–959 and `ModeStamp::eq` 961–967. `her/src/turn_ledger.rs` — `has_reset_since_ms` 1670–1705 checks resets for legacy rows. `her/src/live_bridge.rs` — `filter_admitted` 457–491, `reconnect_admitted` 563–575, `reconnect` 639–669, `next_replay_admitted` 812–875 and `replay_current` 877–888 distinguish a parked stamp from a cold reconnect. `her/src/chat.rs` — `allowed_in_mode` 105–113 and `handle_received_admitted` 1502–1529, 1589–1618 check current routing and optional admission. `her/src/reserved2.rs` — `adopt_selection` 1231–1241 invalidates old driver state. The replay slice observes one eligible dispatch after publication, with no later writer.

## Scratch mutations

Use a fresh scratch copy per line. Replace the literal substring on the left once with the right side. Check the named invariant separately so a baseline failure cannot mask the mutation. Discard each copy afterward. For the four baseline failures use the witnesses above.

### TaskSchedulerRecovery

- **TypeOK** `issued = Len(history)` -> `issued = 4`
- **OneRunPerSlot** already has the 8-step baseline witness above.
- **ManualIdempotency** already has the 11-step baseline witness above.
- **OneActiveExecutor** `CanAttempt /\ holders = {}` -> `CanAttempt`
- **AccurateRecovery** `survivor = FALSE` -> `TRUE`
- **TerminalCancellationOrder** `phase \in {"registered", "admitted", "running", "refused"}` -> `phase \in {"registered", "admitted", "running", "refused", "terminal"}`

### ReminderScheduleRecovery

- **TypeOK** `tick = 3 /\ allowed = TRUE` -> `tick = 1 /\ allowed = TRUE`
- **CurrentRetirementOnly** `!.pending = <<>>` -> `!.pending = doc.pending`
- **OwnerPausePreserved** `Resume(s) == IF s = "auto"` -> `Resume(s) == IF s \in {"auto", "owner"}`
- **CapacityIncludesPending** `Occupied(Fresh) < 2` -> `Occupied(Fresh) - Len(Fresh.pending) < 2`
- **OneDueClaim** `!.future = TRUE` -> `!.future = FALSE`
- **ClaimHasDisposition** already has the baseline witness above.
- **FreshDeliveryAuthority** `phase = "peek" /\ Mimic /\ tick = rev` -> `phase = "peek" /\ Mimic`

### ParticipationModePublication

- **TypeOK** `adopted = 0` -> `adopted = 3`
- **EffectiveChangeCreatesRevision** `revision == IF change THEN f.rev + 1 ELSE f.rev` -> `revision == f.rev`
- **OldAuthorityRetiredFirst** `token' = "fresh"` -> `token' = "old"`
- **UnverifiedDoesNotReadmit** `THEN "restore" ELSE "hold"` -> `THEN "restore" ELSE "restore"`
- **OldInboxCannotCrossMode** already has the baseline witness above.
- **RetirementMarkerPersists** `THEN revision ELSE f.marker` -> `THEN revision ELSE 0`
- **ConfirmedFileOutranksLateFailure** `ELSE IF result \in Confirmed THEN "publish"` -> `ELSE IF result \in Confirmed /\ tx # "lateError" THEN "publish"`
