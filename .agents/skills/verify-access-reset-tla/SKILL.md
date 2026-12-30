---
name: verify-access-reset-tla
description: "Check HER access publication, epoch-bound outage repair, restore reconciliation, session reset, history clear and global reset receipts with TLA+ and TLC. Use when changing these protocols, their gates or their durable evidence."
---

# Verify access revocation, restore and resets

Sync commit: 458fa401

The safety question is whether retry can lose an obligation, revoke a successor, expose an unpublished conversation or discard a later turn or inbound event. TLA+ separates the durable writes so TLC can interrupt the caller between them.

## Running and recording results

Use `/statechart` with `model/AccessRevocationReset.tla` and `model/AccessRevocationReset.view.mjs`. Run each configuration below separately. Keep scratch copies and results outside the checkout. All configurations enable the same strict invariants and leave deadlock detection on. Only completed observations, refusals and explicit error handoffs may stutter via `Done`.

| Configuration under `model/` | Focus and witnesses |
| --- | --- |
| `AccessRevocationReset.cfg` | Outage. Compare a cancellation before upgrade, early invalidation after upgrade, later replacement, failed writes and receipt reuse. |
| `AccessRevocationReset.Archive.cfg` | Archive. Cover both snapshot routes, conflicting IDs, source and sibling evidence, imported cancellations and destination duties. |
| `AccessRevocationReset.Local.cfg` | Local. Check both successful scans, an uninterrupted paused turn carrying an incompatible finalization claim, precommit interruptions and postcommit interruptions with no older work. Expect a strict counterexample. |
| `AccessRevocationReset.LocalInterrupted.cfg` | LocalInterrupted. Include all local interruptions, older open or paused work and a busy handler. Expect a strict counterexample. |
| `AccessRevocationReset.Global.cfg` | Global. Check rollback, conflicting decisions, both projections, first use, journal replacement, lost receipt and owner retry. |

Measured baseline at `458fa401` (WSL TLC 2.19, deadlock detection on, `TypeOK`-only full-graph coverage also run separately for `Local` and `LocalInterrupted`):

| Profile (`model/`) | Generated | Distinct | Depth | `NoDeadlock` | Strict result |
| --- | ---: | ---: | ---: | --- | --- |
| `AccessRevocationReset.cfg` | 4,056 | 1,558 | 15 | pass | 13/13 hold |
| `AccessRevocationReset.Archive.cfg` | 316 | 200 | 13 | pass | 13/13 hold |
| `AccessRevocationReset.Local.cfg` | 64 (140 `TypeOK`) | 55 (87 `TypeOK`) | 5 (7 `TypeOK`) | pass | `ResetCutoff` breaks (4 steps: `StartLocal -> CommitLocal -> PublishLocal -> SweepLocal`); other 12 hold |
| `AccessRevocationReset.LocalInterrupted.cfg` | 44 (212 `TypeOK`) | 34 (112 `TypeOK`) | 4 (7 `TypeOK`) | pass | `ResetCutoff` breaks (3 steps: `StartLocal -> CommitLocal -> LocalCrash`); other 12 hold |
| `AccessRevocationReset.Global.cfg` | 1,300 | 666 | 16 | pass | 13/13 hold |

Full-graph `TypeOK` union action coverage: 48/48 `Next` actions fired across the five profiles (45 distinct-producing; `KeepPending` and `SkipOwner` revisit existing states with 265/12 and 4 total transitions respectively; `Done` stutters across all five profiles: 328, 44, 186, 42, 64), 0 unfired. Isolated single-line mutation check on holding invariants: 14/14 caught, 0 missed (`TypeOK`, `RepairBeforeRemoval`, `RestoreChecksIdentity` x2, `OnlyPublishedReads`, `ClearFollowsCommit`, `BoundaryDropsHeld`, `ResetCutoff` on `Global`, `NoSuccessorRetirement`, `FenceIntegrity` x2, `PendingBlocksAdmission`, `SnapshotBeforeIntent`, `GlobalEvidence`). Note: `Local` `ResetCutoff` already breaks on `pausedClaimed` (so testing the fresh-turn filter mutation requires excluding `pausedClaimed` in scratch); the deadlock probe and 2 remaining variants were not re-run in this batch.

Check enum coverage across the union of profiles. Each `sample` is an initial choice. Check both values of each Boolean, all phases, all four epoch vectors, both fence values, both receipt cutoffs and every freeze basis. In particular, reach `priorRotated` by cancelling then freezing directly, `ledgerRotated` by cancelling then upgrading and retrying, and `frozenEpoch = 3` by replacing again on the known prior path. Chart labels include the whole valuation, including false and empty evidence.

## Covered files and functions

Line numbers are definition starts unless a narrower statement is identified.

- `her/src/config_tx.rs` — `PendingAccess::prepare` 770, `abort` 795, `store_failed` 823, `published` 834, `commit_access_lists` 930. The interaction gate spans publication and immediate repair. Social is released before repair at 1008.
- `her/src/social_state.rs` — `check_pending_access` 888, `access_admission` 913, `validate_admission_now` 921, `ensure_or_rotate` 1484, `ensure_or_rotate_admitted` 1495, `rotate_if_epoch` 1571, `rotate_if_epoch_for_repair` 1579, `rotate_if_epoch_inner` 1588, `token_ok` 1690, `authorize_read` 1704.
- `her/src/social_state.rs` — `clear_history` 2964, `reset_projection` 2968, `finish_clear_locked` 2977, `recover_history_clear` 3003, `reset_session` 3023. Pending access is checked at 3029. The local scan uses `t.begun_order < reset_seq` at 3117 and may skip an owned turn at 3120–3125.
- `her/src/social_state.rs` — `candidate_keys` 3364, `select_targets` 3426, `cancel_ledger_turns_before` 3513, `cancel_ledger_turns_with_filter` 3522 (sequence check 3533), `begin_checked_access_change` 3709, `forget_access_change` 3742, `repair_batch` 3878 (selection publication 3950 and verified removal 3963–3975).
- `her/src/social_state/access.rs` — `LedgerObservation::capture` 137, `PriorInventory::parse` 177, `record_prior_inventory` 200, `check_epochs` 251, `observed_epochs` 263, `PendingLedger::parse` 310, `PendingLedger::invalidate` 329, `invalidate_epoch` 369, `restore_source_matches_epoch` 421, `pending_revokes_epoch` 495, `prepare_outage` 591.
- `her/src/social_state/access.rs` — `ledger_requirements` 747, `Source::capture` 828, `bind_archive` 921, `candidates` 964, `apply` 1234 (prior and fence comparison 1394–1438, destination intersection 1477–1496, frozen publication 1513–1534, commit and settlement 1583–1594), `invalidate_targets` 1625.
- `her/src/conversation_state.rs` — `Conversation::rotate_token` 1211, `apply_token_rotation_for_repair` 1754, `revoke_agent_token_if_current_for_repair` 1789, `ensure_or_rotate_agent_token` 1823, `published` 2023, `read_document` 2033.
- `her/src/turn_ledger/access.rs` — `validate_metadata_with` 77, `validate_metadata_snapshot` 115, `restore_metadata` 126, `archived` 163, `destination` 192, `inventory` 203, `read_only_prior` 248, `has_replacement_turn` 267, `commit` 328, `settle` 421.
- `her/src/turn_ledger.rs` — `apply_reset_in_tx` 455, `clear_held_on_reset` 474, `record_session_reset` 1315, `GlobalResetSnapshot::still_matches` 1350, `record_global_reset` 1357 (older turns 1377), `snapshot_live_validated` 2131, `snapshot_retaining_access` 2139, `restore_live_snapshot` 2278 (metadata 2471), `Recorder::end_checked` 3183 (identity and order 3196–3200).
- `her/src/restore.rs` — `access_lease` 463, `publish_recovery_intent` 928, `stage_full_restore` 976 (intent 1025), `stop_and_replace` 1113 (snapshot 1124–1135, staging 1233, binding and reinstatement 1314–1326), `reconcile_conversations` 1429 (identity 1479, rotation and pause 1516–1517).
- `her/src/social_state/global_reset.rs` — `reset_all_v2` 18, `publish` 75, `prepare` 88, `decision` 155, `replacement` 186, `run` 211, `finish` 302 (reverification 350–365 and lost cleanup acknowledgement 374–382).
- `her/src/inbound.rs` — `global_reset_boundary` 1082, `ResetCutoff::verify` 1218, `verify_pending` 1238, `verify_committed` 1250, `verify_reset_receipt` 1329, `pending_for_clear` 1346, `Journal::open_for_global_reset` 1374, `publish_reset_journal` 1413, `settle_for_global_reset` 1982.
- `her/src/harness.rs` — `resolve_reset` 2166 and `resolve_global_reset` 2179 probe owner locks. `her/src/turn_recovery.rs` — `single_reset_race` 2448 injects a later ledger admission before the scan at 2472–2480.

## Model contracts and limits

### Access repair

One explicit change removes two policy keys. A has an issued epoch, a turn and a hold. B has a hold and no issued token. The prior vector contains A. A complete target vector must include B with a null epoch (zero). The entry ID is fixed. Social and interaction gates protect the prepublication observation. Assume a stable SQLite presence and readable social document at that step. An unavailable prior read can leave the order and holds unknown.

`RecordPriorInventory` persists `priorInventoryV1` before settings publication. Abort withdraws an unpublished change. A crash leaves its saved policies available even when effective access still allows reads. Admission and local reset consult pending obligations. A new global reset drains them before preparation. Read authorization independently checks permission, publication and a current token.

`PrepareOutage` represents the fresh branch with unavailable sessions and a required existing ledger. It replaces the prior inventory with `pendingLedgerV1` using the original epochs. Other outages retain the prior evidence. A later retry cannot upgrade a prior marker or adopt a successor as original. A changed prior needs a known order, no new holds, no live session and no later different-epoch turn, including completed work. A changed pending-ledger epoch needs the matching entry ID and current epoch in `revocationFence`, no live session and compatible source turns.

`InvalidatePending` and matching cancellation in either local marker phase rotate and stamp atomically. Cancellation can run after publication before upgrade. A direct imported match clears initialization while suppressing the stamp. Frozen cancellation grants no stamp. A further independent rotation clears the old stamp. `protectedEpoch` records the successor that repair must spare. `stampDue`, `basis` and `frozenEpoch` are independent checks on the durable result.

`Freeze` stands for verified `repairV1` publication. `CommitAccess` groups both key receipts, reset rows and held endings in one transaction. The model tracks A's sequence and B's held row. Replays reuse the receipt. `InvalidateTargets` tries the social gate and one write, clearing its own fence before turn settlement even if the original token has already rotated. Busy or failed work cannot advance to removal. `SettleTurn` represents a checked final row. A changed record or failed final publication retains the obligation.

### Restore

The restore controller excludes access leases. The model starts with writers stopped. Both forward snapshot paths validate live ledger identity, row evidence and unique receipt sequences before publishing `RECOVERY_INTENT`. State exclusion additionally checks required SQLite or legacy evidence and destination binding. That profile ends at reinstatement. The intent Boolean records that publication occurred.

With state included, capture the archive source and bind its pending entries to the destination before restoring live metadata. A retained ID with a different key or backend fails before rotation. An ordinary unfinished turn rotates before pause and preserves both initialization fields, including when its archived session is older. A proved pending revocation clears both fields. For historical entries the rotating key must exist at exactly its source epoch. Where applicable require matching observations including sibling B, inventory, stop/session proof and compatible turn epochs. Direct prior and pending-ledger entries compare their own epochs.

The matched archive fixture intersects an exact retained turn and hold after rotation. The token no longer intersects, so this destination duty ends that hold and settles that turn without issuing a new local reset. Mismatch cases stop at the pause observation or refusal. The model excludes restore crashes, rollback internals, memory handoff, absent retained IDs and final outbox classification.

### Reset and recovery

Ledger order 1 precedes reset sequence 2. Order 3 follows it. Both scans use strict less-than and consider open and paused older work. The later turn is a ledger-level interleaving like `single_reset_race`. Ordinary engine admission also takes the interaction gate. A clear uses its SQL nonce to recover the projection. A plain session reset has no clear marker.

**Confirmed findings at `458fa401` (`Local` and `LocalInterrupted`).** On an uninterrupted local reset (`Local`), with an older paused turn carrying an incompatible finalization claim (`pausedClaimed`), follow `StartLocal -> CommitLocal -> PublishLocal -> SweepLocal` (4 steps, 5 states): `Recorder::end("cancelled", "session-reset")` returns `Ok(())` without ending the row (`her/src/social_state.rs:3126–3127`, `her/src/turn_ledger.rs:3262–3277`, reachable fixture `her/src/turn_recovery.rs:5344–5382`), violating `ResetCutoff`. On `LocalInterrupted`, with an older open turn and sample `session`, follow `StartLocal -> CommitLocal -> LocalCrash` (3 steps, 4 states): the SQL cutoff and held deletion survive, but the caller never reaches settlement. With sample `clear`, append `PublishLocal` to recover the committed projection without the scan. A busy owner can also defer settlement on the normal path.

Global preparation binds the prior root, decision, maximum sequence, ledger presence and inbound boundary. Both matching prior root and ledger evidence are required to roll back (`her/src/social_state/global_reset.rs:172–183`), so `rootConflict` cannot clear the marker even before SQL commit. A matching newer decision permits installation. Conflicting evidence leaves the marker. Global SQL cancels old turns atomically, including paused turns (`her/src/turn_ledger.rs:1374–1391`). The new root and wiped bit publish together, retaining a fresh projection only for sticker obligations.

The inbound sequence is independent. Existing journals check file, ID and allocator. First use publishes a complete journal without overwrite and uses cutoff zero. `handled` aggregates the old stamped admission and any eligible unstamped row through the cutoff. Later unstamped input survives. Settlement and the exact sequence, epoch and cutoff receipt commit together. Cleanup checks the receipt and decision again after probing owners. A live owner retains the marker for another pass.

Each sample selects one evidence condition at its point of use. Some represent damaged external evidence. Storage errors with the same durable result share a transition. The model assumes a valid mode, successful auxiliary and affinity checks, one operation, one retained turn identity and no retry fairness. It omits history-only clears, legacy time-based global markers, policy-wide implicit resets, competing administrators and arbitrary file corruption.

## Single-line scratch mutations

Use a fresh scratch copy for each line. Each pair gives the exact original line and replacement, with indentation omitted. Keep the same leading spaces. Use the named focus and isolate the target invariant with `TypeOK` (or test deadlock detection separately). The 14 single-line holding-invariant pairs exercised at `458fa401` were all caught (0 missed); the `Local` `ResetCutoff` pair requires excluding `pausedClaimed` in scratch, and the deadlock probe and 2 remaining variants are listed for manual checks.

- **TypeOK** (Global) `/\ token' \in {0, 2}` -> `/\ token' \in {0, 4}`
- **RepairBeforeRemoval** (Outage) `/\ phase = "finish" /\ ~failed` -> `/\ phase = "finish"`
- **RestoreChecksIdentity** (Archive) `/\ phase = "inspect" /\ ~IdentityConflict` -> `/\ phase = "inspect"`
- **RestoreChecksIdentity** (Archive) `/\ Source("A") = ep` -> `/\ Source("A") \in {0, ep}`
- **RestoreChecksIdentity** (Archive) `/\ Source("A") = ep` -> `/\ Source("A") # 0`
- **OnlyPublishedReads** (Local, inside `AuthorizeRead`) `/\ Published` -> `/\ TRUE`
- **ClearFollowsCommit** (Local) `/\ boundary = "none"  \* no matching clear nonce` -> `/\ TRUE  \* ignore clear nonce`
- **BoundaryDropsHeld** (Local) `/\ held' = FALSE  \* local SQL commit` -> `/\ held' = held  \* local SQL commit`
- **ResetCutoff** (Local) `/\ freshOpen' = freshOpen /\ ~(NewOrder < ResetSeq)` -> `/\ freshOpen' = FALSE`
- **ResetCutoff** (Global) `/\ freshOpen' = IF NewOrder < ResetSeq THEN FALSE ELSE freshOpen` -> `/\ freshOpen' = FALSE`
- **NoSuccessorRetirement** (Outage) `/\ IF epochs[1] = token` -> `/\ IF token \in {1, 2}`
- **FenceIntegrity** (Outage) `/\ Retire(pending \in {"prior", "ledger"})` -> `/\ Retire(pending = "ledger")`
- **FenceIntegrity** (Outage) `THEN /\ Retire(TRUE) /\ stampDue' = TRUE /\ protectedEpoch' = 2` -> `THEN /\ Retire(FALSE) /\ stampDue' = TRUE /\ protectedEpoch' = 2`
- **FenceIntegrity** (Archive) `/\ Retire(~bound) /\ protectedEpoch' = 2` -> `/\ Retire(TRUE) /\ protectedEpoch' = 2`
- **PendingBlocksAdmission** (Outage) `NoPending == pending = "none"` -> `NoPending == TRUE`
- **SnapshotBeforeIntent** (Archive) `/\ phase' = IF SnapshotOK THEN "stage" ELSE "refused"` -> `/\ phase' = IF TRUE THEN "stage" ELSE "refused"`
- **GlobalEvidence** (Global) `/\ IF sample # "decisionChanged" /\ proof = ExpectedProof /\ JournalOK /\ installed /\ marker = "global"` -> `/\ IF sample # "decisionChanged" /\ JournalOK /\ installed /\ marker = "global"`
- **Deadlock detection** (Archive) `/\ UNCHANGED vars` -> `/\ FALSE /\ UNCHANGED vars`

For any unexpected result, compare the shortest trace with the matching lock lifetime, epoch proof and commit point above. Preserve genuine failures. Correct impossible interleavings in the model and repeat the affected runs before advancing the sync record.
