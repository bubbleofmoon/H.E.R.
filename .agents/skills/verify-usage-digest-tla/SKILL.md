---
name: verify-usage-digest-tla
description: "Model-check HER usage receipt accounting, verbatim history evidence, briefing delivery, dense worker admission, checkpoint adoption, digest coverage commits, and shared extraction settlement with TLA+."
---

# Usage, history and learning verification

Sync commit: 99c66fd0

Use this skill when changing the path from a provider receipt or transcript fact to a durable charge, delivered briefing, checkpoint or Digest result. Start with DigestCoverageCommit for learning changes. Follow the handoffs to SharedExtractionSettlement for cost and publication, CheckpointPreparationAdoption for admission, and UsageReceiptAccounting for post-submission accounting.

Measured baseline at `99c66fd0` (WSL TLC 2.19, `CHECK_DEADLOCK TRUE`, all 7 models deadlock-free with 0 unfired `Next` actions; 39/39 isolated holding-invariant mutations caught, 0 missed). All **9 failing invariants and 39 holding invariants** (including seven `TypeOK` checks) reflect the checked-in strict models. Each model stays well below the 15,000-state target (hard limit 25,000).

## Run and interpret

1. Select the matching module, configuration and view in `model/`. Run /statechart on the unmodified model first. Keep deadlock checking enabled. Done stutters only at the bounded endpoint.
2. Check each predicted failure against its witness below. A first violation can hide others. In a disposable copy, inspect each property independently and use a separate reachability run to check all actions. Preserve every strict invariant in the shipped configuration.
3. Compare the first diverging transition with its Rust anchor. Record the model, property, trace, distinct states and action reachability. Keep raw evidence outside the public checkout. Recheck callers, optional arguments and lock lifetimes before changing an expectation.
4. Run the scratch mutations individually. A surviving mutation calls for an investigation of reachability, projection or the assertion itself.

The models check finite safety properties. They make no liveness claim. Each action represents a call, transaction, lock span or environment event. A crash preserves committed effects. Variables describing cumulative effects remain available to the checker even when runtime rows disappear. Model IDs are symbolic. Views retain the whole valuation so distinct recovery choices remain distinguishable.

| Model | Strict gen / dist / depth | Full `TypeOK` gen / dist / depth | `NoDeadlock` | `Next` coverage (excl. `Init`) | Holding | Broken (shortest steps) | Mutations |
| --- | --- | --- | --- | --- | --- | --- | --- |
| `UsageReceiptAccounting` | 198 / 193 / 8 | 1,154 / 904 / 13 | pass | 16/16 TLC counters (16 named `Next` disjuncts; 15 distinct-producing; `Done` 232) | `TypeOK`, `MissingIsUnknown`, `ContradictionsStayUnknown`, `PreparationIsSubset`, `NoDeadlock` | `OnePhysicalAttempt` (7), `CompactionPreservesAccounting` (7), `ResetHasBoundary` (7) | 4/4 caught |
| `VerbatimHistoryEvidence` | 2,016 / 1,170 / 13 | 2,016 / 1,170 / 13 | pass | 13/13 TLC counters (13 named `Next` disjuncts; 12 distinct-producing; `Done` 384) | `TypeOK`, `OneSourceOneSequence`, `ConfirmedRepliesOnly`, `ScopedDetail`, `ReplayRevalidatesEvidence`, `ClearBoundaryPreserved`, `ExplicitGaps`, `NoDeadlock` | none | 7/7 caught |
| `BriefingMaterialDelivery` | 129 / 111 / 5 | 11,744 / 6,688 / 21 | pass | 17/17 TLC counters (17 named `Next` disjuncts; 16 distinct-producing; `Done` 1,616) | `TypeOK`, `ConfirmedBeforeHit`, `IdempotentHitRecovery`, `GenerationCorrectBriefing`, `IncarnationScopedReceipt`, `NoDeadlock` | `CurrentRelationshipOnly` (4), `SubmittedMaterialOnly` (9) | 5/5 caught |
| `DenseWorkerAdmission` | 2,956 / 1,400 / 15 | 2,956 / 1,400 / 15 | pass | 17/17 TLC counters (17 named `Next` disjuncts; 16 distinct-producing; `Done` 224) | `TypeOK`, `BoundedWorkerOwnership`, `ExpiredResultDiscarded`, `FingerprintConsistency`, `SparseFallbackPreserved`, `NoLingeringCancellation`, `NoDeadlock` | none | 6/6 caught |
| `CheckpointPreparationAdoption` | 7,931 / 3,278 / 13 | 7,931 / 3,278 / 13 | pass | 16/16 TLC counters (16 named `Next` disjuncts; 15 distinct-producing; `Done` 1,500) | `TypeOK`, `ExclusivePreparationLease`, `MatchingReplayBase`, `CurrentPolicyAndStore`, `NoPartialRound`, `AtomicAdoption`, `MissDoesNotFabricateCoverage`, `NoDeadlock` | none | 7/7 caught |
| `DigestCoverageCommit` | 1,012 / 658 / 7 | 2,090 / 1,230 / 10 | pass | 14/14 TLC counters (14 named `Next` disjuncts; 13 distinct-producing; `Done` 497) | `TypeOK`, `ContinuousPrefixOnly`, `ExactOriginalEvidence`, `TemporaryMeansTemporary`, `ConcurrentCorrectionPreserved`, `NoDeadlock` | `AtomicFindingAndReceipt` (6), `CompleteEmptyRequired` (6) | 5/5 caught |
| `SharedExtractionSettlement` | 51 / 51 / 3 | 1,311 / 816 / 17 | pass | 24/24 TLC counters (24 named `Next` disjuncts; 23 distinct-producing; `Done` 219) | `TypeOK`, `OnePhysicalJointAttempt`, `ReserveBeforeSubmission`, `ReleaseOnlyProvenUnsent`, `IndependentResultValidity`, `NoDeadlock` | `NoUnapprovedSharing` (2), `AcknowledgeAfterCommit` (13) | 5/5 caught |

## UsageReceiptAccounting

One durable turn and one preparation. A turn can omit its attempt ID, protocol and prefix. A matching legacy measured place is consumed once. A preparation can be withdrawn before sending. Otherwise it has a missing or measured result followed by one repeated or conflicting observation. Code 0 encodes missing and code 4 is reserved for an explicit reported zero. Nonzero samples abstract a single billable unit, with incompatible provider evidence in cases 1 and 2. The place key deduplicates billing independently of request evidence. The oldest paid sample is folded with retention one. The crash cut follows the successful rewrite before the separate marker write, or precedes the turn append. One completed reset can lose its best-effort fence. All attempts, ordered receipt observations, cumulative charge counts, and merged classification projections (`allReport`) survive both operations so `ContradictionsStayUnknown` remains nonvacuous after `Compact` and `Truncate`, and `MissingIsUnknown` remains nonvacuous after `Truncate` (`Compact` requires both attempts to already carry nonzero evidence). Both invariants assert both cumulative `allReport` and retained live `report`. Only the expected current projection subtracts explicitly retired IDs. Excludes torn nonempty writes, pricing, quotas and pre-submission reserves.

| Invariant | Expected | Property and harm |
| --- | --- | --- |
| `TypeOK` | Holds | Bound IDs, evidence, counts and stages so malformed charges cannot escape the comparison. |
| `OnePhysicalAttempt` | Fails | Each physical attempt contributes at most once over the whole run. Evict paid turn 1, crash before marking it, then append it again on startup. |
| `MissingIsUnknown` | Holds | A provider with no measurement must remain unknown or missing usage looks like a reported amount. |
| `ContradictionsStayUnknown` | Holds | Disagreeing reports must remain contradictory or the cost estimate becomes falsely trusted. |
| `CompactionPreservesAccounting` | Fails | Live plus folded charges must equal the unique measured attempts outside the reset boundary. A crash after the rewrite leaves both an aggregate and a new recovered charge. |
| `ResetHasBoundary` | Fails | A successful reset must prevent startup resurrection. Truncate, fail to save the marker, return success and reconcile the old turn. |
| `PreparationIsSubset` | Holds | Unadopted work is a subset of recorded preparation IDs. Counting an unrelated turn inflates wasted usage. |

### Source anchors

- `her/src/harness/usage.rs` — submit 54, record_submission 462, withdraw_submission 489, record_attempt 521, reconcile_startup 568, ingest_line 745, daily_tokens_for_day_checked 883, record 1099
- `her/src/ledger.rs` — apply 164, request_summary 358, plan_harness_reconciliation 2260, compact_plan 2343
- `her/src/ledger/request_evidence.rs` — merge 11 and 83, ingest 137, withdraw 153, summary 194
- `her/src/ledger/storage.rs` — load_all_for_runtime 91, compact_for_runtime 130, reset 206, read_reconcile_seq 260, advance_reconcile_seq 273, append_record_at 335
- `her/src/harness/store/usage_evidence.rs` — unadopted_preparations 23, request_evidence_links 103

## VerbatimHistoryEvidence

Two conversations have colliding local sequence 1. A second A sequence forces retention one. Three identities include a delayed reply without a required transport ID. Receipts survive pruning and clear. The separate allFacts history records every admitted source and sequence. One retry, voice patch, clear and visibility edit. A stored lookup precedes those changes. Local detail models an accepted or rejected header and the no-token configuration branch, both with the same scoped selector. Replay checks an unchanged authority and the current view. Production passes both optional snapshot checks at harness.rs 4357. Detail with no local anchor instead needs legacy epoch and availability checks. Excludes remote retrieval, legacy packet rendering, authority issuance and clear creation.

| Invariant | Expected | Property and harm |
| --- | --- | --- |
| `TypeOK` | Holds | Bound source, sequence and evidence fields so invalid links cannot pass as transcript facts. |
| `OneSourceOneSequence` | Holds | Retain a single sequence per source even after deletion or retries can invent independent messages. |
| `ConfirmedRepliesOnly` | Holds | An outgoing fact needs positive confirmation or the transcript could claim an unsent reply. |
| `ScopedDetail` | Holds | Resolve quotes against the requested conversation to prevent leakage between identical sequence numbers. |
| `ReplayRevalidatesEvidence` | Holds | Replay must still match the pinned row and current visible text or withdrawn text could return. |
| `ClearBoundaryPreserved` | Holds | An old delayed send cannot repopulate cleared history even if the first recovery check passed. |
| `ExplicitGaps` | Holds | Missing, changed or pruned evidence must produce a gap so readers cannot mistake a partial window for complete history. |

### Source anchors

- `her/src/harness/store/verbatim.rs` — inbound_receipt 266, needs_reply 319, reply 347, begin_reply 412, confirmed_reply 431, reset_in_tx 464, record 520, insert 602, patch_voice 662
- `her/src/harness/store/verbatim/read.rs` — visible 287, pinned_within 322, sequence 562, transport 572, search 675
- `her/src/harness/history.rs` — lookup 311, replay_with_view 380, replay_window 429
- `her/src/harness/history/detail.rs` — replay_with_view 233
- `her/src/recorded_send.rs` — recover_history 137, publish_reply 201
- `her/src/console_agent.rs` — validate_quote_scope 478, message_detail 1951, message_detail_inner 1963, optional token 1989–1993
- `her/src/harness.rs` — filter_model_messages_in_view 4181, replay call 4357

## BriefingMaterialDelivery

One turn, two offered IDs, full or delta, one persona bump, optional relationship hashes, one revision, two attempts, one replacement and one crash. Required revisions are checked at projection. There is no assumed lock through transport. The first poll precedes the submitted event. DefaultConfirm exercises the broader finish_with_reason contract with an assistant and absent IDs, as available to store callers. This witness concerns the store API. The normal assistant and tool paths pass explicit IDs. An absent incarnation cannot charge through apply_confirmed_hits even though the memory primitive permits an omitted guard. The pending tag can supply the resolved incarnation. Hit counts survive replacement. Excludes preview ranking, retrieval and generation creation outside delivery.

| Invariant | Expected | Property and harm |
| --- | --- | --- |
| `TypeOK` | Holds | Keep IDs, attempts, generations and counts finite to catch impossible delivery states. |
| `SubmittedMaterialOnly` | Fails | Only fitted, submitted material may receive hits or discarded memories gain ranking credit. At the store API boundary fit one ID, omit explicit confirmation IDs and recover both pending IDs. |
| `ConfirmedBeforeHit` | Holds | Abandoned attempts must never count as successful use or preparation biases recall. |
| `IdempotentHitRecovery` | Holds | Retry after a lost acknowledgement must not count the turn twice or recall is inflated. |
| `CurrentRelationshipOnly` | Fails | A required revision check must reject stale sections or withdrawn relationships reach the model. Because the read transaction commits at `her/src/harness.rs:1199` before dispatch at `3527–3590`, a revision arriving between `Check` and `Fit`/`Poll`/`Submit` reaches dispatch without re-verification (4-step trace: `Plan -> Hold -> Check -> Revise`). |
| `GenerationCorrectBriefing` | Holds | A delta needs an installed base of this generation or the prompt loses essential context. |
| `IncarnationScopedReceipt` | Holds | A receipt must match its original database or a reused ID in replacement memory gets another store's hits. |

### Source anchors

- `her/src/briefing.rs` — finish_wake_recall_after_snapshot 960, collect_wake_snapshot_on_store 1207, assemble_core 1534, apply_persona_bump 2248, prepare_runtime_wake 2335, assemble_runtime_wake 2506, reassemble_full_for_audit 2626
- `her/src/briefing_delivery.rs` — plan 54, hold 140, delivered 179, next_generation 216
- `her/src/harness.rs` — recover_unapplied_briefing_hits 812, apply_confirmed_hits 832, project_relationships 875, load 1114, project 1220, revalidate_all_material 1362, revalidate_submission_material 1444 (test only), confirmation 2034 and 2349, refresh_full_briefing 2720, fitting 3216–3231, poll 3590
- `her/src/harness/store.rs` — commit_reassembled_wake_briefing 1458, unapplied_hits 1727, record_wake_briefing_submitted 1992, record_wake_briefing_hits_applied 2023, finish_with_reason 2288, confirm_wake_briefing_in_tx 2452
- `her-memory/src/lib.rs` — record_hits_idempotent 1865

## DenseWorkerAdmission

One shared runner, one interruptible batch, one foreground query with a valid sparse snapshot and a later request ID. Two keys abstract the fingerprint, file stamps, path and thread selection. The batch can win admission first. Shutdown signals its stop flag and cannot release a live permit. The callback ranks one cached vector under a SQL deadline. An empty rank selects sparse content even if labeled hybrid by the caller. The optional unbounded SQL wrapper is outside this timed path. Excludes vector publication, numerical ranking and migration durability.

| Invariant | Expected | Property and harm |
| --- | --- | --- |
| `TypeOK` | Holds | Keep request states and keys in range to expose invalid worker transitions. |
| `BoundedWorkerOwnership` | Holds | Only one job owns the permit. Double admission risks simultaneous model use. |
| `ExpiredResultDiscarded` | Holds | Reject expired or superseded responses so a late callback cannot change fallback. |
| `FingerprintConsistency` | Holds | Query and ranked vector must match the selected contract or distances become meaningless. |
| `SparseFallbackPreserved` | Holds | Keep sparse evidence on unavailable or empty dense results to avoid losing recall. |
| `NoLingeringCancellation` | Holds | Remove the SQL hook before reuse or a completed deadline can interrupt an unrelated query. |

### Source anchors

- `her-memory/src/dense.rs` — recv_before 109, try_start_query_with 177, encode_batch_interruptible 190, model 332, drop 370 and 380, try_acquire_permit 456, worker_tx 465, try_start_query 552, arm 710, finish 739, drop 747, run_sql_within 762, rank_cached 900
- `her-memory/src/lib.rs` — prepare_sparse_snapshot_within 1401, complete_hybrid_from_snapshot_within 1464, complete_hybrid_from_snapshot 1577
- `her/src/memory.rs` — dense_model_for_wake 107, open_read_only_for_wake 598, shutdown 800
- `her/src/briefing.rs` — finish_wake_recall_after_snapshot 960, run_bounded_sql 1186

## CheckpointPreparationAdoption

Two workers share one boundary and one attempt each. Claim gives permission to prepare, with successful capture and receipt settlement assumed for publication. One lease expiry or owner death permits takeover. An absent binding file is valid until identity changes. The old prior can advance once. A partial boundary represents a rejected proposal. The checksum result includes corruption or generation mismatch. One foreground read can race a source patch. Publication checks sources, adoption relies on the update/delete trigger and raw comparison. An admission miss leaves ordinary history in use. Discard versus skip cleanup after a failed preflight is outside this single admission. Excludes summary quality, rotation timing and paid submission.

| Invariant | Expected | Property and harm |
| --- | --- | --- |
| `TypeOK` | Holds | Keep workers, bindings and admission stages finite so a nonexistent owner cannot authorize a write. |
| `ExclusivePreparationLease` | Holds | Only the current owner publishes for this boundary. A resumed worker could otherwise replace a competing result. |
| `MatchingReplayBase` | Holds | The prior checkpoint and anchored revision must still match or replay could omit changed evidence. |
| `CurrentPolicyAndStore` | Holds | Verify checksum and current binding at adoption to keep withdrawn grants and replaced databases out of replay. |
| `NoPartialRound` | Holds | Only a completed turn ending at its last replay event may be published or installed. A split tool exchange corrupts context. |
| `AtomicAdoption` | Holds | The admitted history must include exactly the installed checkpoint or the next turn sees a different prefix. |
| `MissDoesNotFabricateCoverage` | Holds | A skipped or timed-out probe cannot stand in for approval and silently retire history. |

### Source anchors

- `her/src/digest/preparation.rs` — step 20, start 84, drop 119
- `her/src/digest/extraction.rs` — prepare_checkpoint 723
- `her/src/harness/store/extraction.rs` — under_restore 124, approve 148, current 162, preflight 224, boundary_valid 293, sources_valid 324, claim 405, triggers 459–470, publish 528, candidate 734, adopt 895
- `her/src/harness/handover.rs` — prepare 99, assemble_with_replay 152, capture 238, candidate 426, prepare_round_for_transcript 580, accept 887
- `her/src/harness/rotation.rs` — due_at 48
- `her/src/harness/store.rs` — admit_with_briefing 1764, adopt and load 1842–1862, checkpoint 2260

## DigestCoverageCommit

Three original positions include gap 2. Two ordered reply positions use ranks 4 and 5. A joint input can omit an earlier original or reply. An explicit gap resolves a position. A row that does not fit leaves its stream open at that position. One revision, one source patch, one competing replay of the same pending packet. Worker 2 represents a takeover winning before worker 1 enters its transaction. Both start at zero. Assume a stable store and an existing reservation for current batches containing originals. The model follows one batch, with no subsequent edits after the final pinned read. A manual correction represents an active owner fact merged at write time. The conflict output represents a verified note rejected against an existing fact. The legacy branch uses a full journal batch, no reply advance and no coverage argument. Its invalid case has a valid sequence but unsupported quote. Partial represents a rejected envelope or malformed legacy response. Excludes scheduling, semantic truth, token settlement and arbitrary text parsing.

| Invariant | Expected | Property and harm |
| --- | --- | --- |
| `TypeOK` | Holds | Keep cursor, output and worker values within the finite scenario so impossible states cannot look like progress. |
| `ContinuousPrefixOnly` | Holds | Both cursors stop at the first unhandled row. Skipping an original or reply loses evidence. |
| `ExactOriginalEvidence` | Holds | Require a reread and a valid quote from the supplied originals. Otherwise an unsupported claim persists. |
| `TemporaryMeansTemporary` | Holds | Deny excluded originals and revoked learning rights to prevent permanent use of temporary messages. |
| `AtomicFindingAndReceipt` | Fails | Every written finding needs its own durable coverage evidence or retries cannot prove what was learned. Legacy good output writes a note with coverage omitted. |
| `CompleteEmptyRequired` | Fails | Advancing without findings requires verified complete empty output or a batch may vanish. A complete conflicting note filtered by hygiene advances anyway. Legacy empty arrays also lack a completeness check. |
| `ConcurrentCorrectionPreserved` | Holds | A newer owner fact must survive the stale plan so an obsolete inference cannot displace it. |

### Source anchors

- `her/src/digest.rs` — current_scope 83, run 91, dispatch 169–196
- `her/src/digest/conversation.rs` — run_conversation 173, omitted coverage 335, apply 367, check_cards 538, build_card_plans 673, build_event_plans 878, parse_output 1270
- `her/src/digest/evidence.rs` — journal_learning_allowed 253, social 324, journal 439
- `her/src/digest/review.rs` — evidence 75, social 137, journal 193, messages 258, read 301, assemble 437
- `her/src/digest/findings.rs` — original 76, lasting 94, empty 120, verify 130
- `her/src/digest/hygiene.rs` — verify_any_seq_quote 151, verify_memories 413, verify_card_evidence 499, verify_event_sources 691
- `her/src/digest/extraction.rs` — commit 145, attempt 227
- `her/src/harness/store/verbatim.rs` — admission 93, record 520, excluded_original_sql 569
- `her-memory/src/store.rs` — digest_cursor 1394, write_covered_digest 1537, digest_failed 1800, write_card_version_tx 2691
- `her-memory/src/coverage.rs` — record_coverage 112

## SharedExtractionSettlement

Two worker roles, one extraction ID carried by a pending packet and a distinct recovery lease. The prepared input and output each cost one unit. Digest headroom can independently reject the second reservation. Nonjoint fallback leaves this model. A stamped attempt can still prove non-dispatch. A crash after sending leaves both holds, while a crash after publication can replay settlement or find existing coverage. Expiry alone blocks publish but does not change the lease ID used by clear. Summary and memory validity include their individual checks and size limits. The invalidation branch uses the explicit source-unavailable acknowledgement. Disabled, exclusive, custom and disjoint stand for blocked combinations. Excludes new paid attempts after abandonment, result semantics and checkpoint installation.

| Invariant | Expected | Property and harm |
| --- | --- | --- |
| `TypeOK` | Holds | Keep worker, phase and reservation values legal so lost ownership cannot look like settlement. |
| `OnePhysicalJointAttempt` | Holds | Resuming a packet must not dispatch another paid attempt. A duplicate would bill the extraction twice. |
| `ReserveBeforeSubmission` | Holds | Both stores must reserve input plus output capacity before dispatch or a paid call can exceed its cap. |
| `ReleaseOnlyProvenUnsent` | Holds | Release only with proof of non-dispatch. A lost response can still incur spend. |
| `IndependentResultValidity` | Holds | An invalid companion cannot suppress a valid published half or authorize an invalid result. Either mistake loses work or admits bad history. |
| `AcknowledgeAfterCommit` | Fails | Keep a published memory result recoverable until durable consumption. Losing a pinned source clears the packet before commit even though that invalidation is deliberate. |
| `NoUnapprovedSharing` | Fails | Only explicitly shared, compatible work may enter a joint request. Scheduled-only learning with a scheduled caller, a scoped plan and overlap can still form a joint request. |

### Source anchors

- `her/src/digest/extraction.rs` — commit_policy 115, commit 145, source-unavailable acknowledgement 179, attempt 227, preparation_block 591, learning_block 609, run 645, scheduled 743
- `her/src/harness/store/extraction.rs` — claim 405, publish 528, acknowledge 602, clear 606
- `her/src/harness/store/preparation.rs` — submit 329, reserve 352, withdraw 394, settle 405, drop 434
- `her-memory/src/coverage.rs` — reserve_digest 162, release_digest 191, settle_digest 199
- `her/src/harness/one_shot.rs` — extraction_tokens 279, extraction_model 297
- `her/src/harness/usage.rs` — submit 54, mark_sent 61
- `her/src/harness/routes.rs` — step 1510, submission 1605, sent flag 1660
- `her/src/digest/coverage.rs` — sharing 8, work_coverage 33
- `her/src/digest/review.rs` — read 301, joint selection 362–404

## Scratch mutations

Use one literal, single-line `find -> replace` pair at a time in a fresh copy of the named module. Check the named invariant with its matching configuration. Each of the 39 expected holds has one pair. The 9 baseline failures need no mutation. Their unmodified witnesses appear with the properties above.

### UsageReceiptAccounting

- `TypeOK`  `folded' = 1` -> `folded' = 2`
- `MissingIsUnknown`  `Merge(a,b) == IF a = 0 THEN b` -> `Merge(a,b) == IF a = 0 THEN (IF b = 0 THEN 4 ELSE b)`
- `ContradictionsStayUnknown`  `b = a THEN a ELSE 3` -> `b = a THEN a ELSE b`
- `PreparationIsSubset`  `SUBSET (rows \cap {2})` -> `SUBSET rows`

### VerbatimHistoryEvidence

- `TypeOK`  `intent' = epoch` -> `intent' = 2`
- `OneSourceOneSequence`  `<<"A",IF "A" \in receipts THEN 1 ELSE high'>>` -> `<<"A",high'>>`
- `ConfirmedRepliesOnly`  `~checked /\ confirmed /\ epoch` -> `~checked /\ epoch`
- `ScopedDetail`  `IF request = "B" THEN "B"` -> `IF request = "B" THEN "A"`
- `ReplayRevalidatesEvidence`  `fresh' = (saved /\ Matches)` -> `fresh' = saved`
- `ClearBoundaryPreserved`  `epoch = intent /\ published' = TRUE` -> `published' = TRUE`
- `ExplicitGaps`  `gap' = (~fresh')` -> `gap' = FALSE`

### BriefingMaterialDelivery

- `TypeOK`  `attempt' = 2` -> `attempt' = 3`
- `ConfirmedBeforeHit`  `confirmed' = TRUE /\ receipt' = sent` -> `confirmed' = FALSE /\ receipt' = sent`
- `IdempotentHitRecovery`  `CanCharge /\ ~counted` -> `CanCharge`
- `CurrentRelationshipOnly` already has the 4-step baseline witness above (`Plan -> Hold -> Check -> Revise`).
- `GenerationCorrectBriefing`  `full' = (~Current)` -> `full' = FALSE`
- `IncarnationScopedReceipt`  `tagged /\ db = 1 /\ receipt` -> `tagged /\ receipt`

### DenseWorkerAdmission

- `TypeOK`  `stage' = "sql"` -> `stage' = "lost"`
- `BoundedWorkerOwnership`  `stage = "new" /\ ~busy` -> `stage = "new"`
- `ExpiredResultDiscarded`  `IF ranked /\ ~expired /\ ~stale` -> `IF ranked /\ ~stale`
- `FingerprintConsistency`  `IF cache = selected THEN cache ELSE selected` -> `cache`
- `SparseFallbackPreserved`  `stage' = "closed" /\ result' = "sparse"` -> `stage' = "closed" /\ result' = "hybrid"`
- `NoLingeringCancellation`  `hook' = FALSE` -> `hook' = TRUE`

### CheckpointPreparationAdoption

- `TypeOK`  `lease' = 2` -> `lease' = 3`
- `ExclusivePreparationLease`  `candidate' = Live` -> `candidate' # 0`
- `MatchingReplayBase`  `consume /\ prior = 0 /\ full` -> `consume /\ full`
- `CurrentPolicyAndStore`  `verified /\ approved /\ policy = "same"` -> `verified /\ approved`
- `NoPartialRound`  `full /\ candidate = 0` -> `candidate = 0`
- `AtomicAdoption`  `admitted' = installed'` -> `admitted' = 0`
- `MissDoesNotFabricateCoverage`  `verified /\ approved /\ policy` -> `verified /\ (approved \/ missed) /\ policy`

### DigestCoverageCommit

- `TypeOK`  `revision' = 1` -> `revision' = 2`
- `ContinuousPrefixOnly`  `cursor' = Prefix(Handled)` -> `cursor' = 3`
- `ExactOriginalEvidence`  `plan' = (grounded /\ answer = "good")` -> `plan' = (answer # "empty")`
- `TemporaryMeansTemporary`  `phase = "write" /\ revision = 0 /\ Available` -> `phase = "write" /\ Available`
- `ConcurrentCorrectionPreserved`  `active' = (corrected \/ captured)` -> `active' = FALSE`

### SharedExtractionSettlement

- `TypeOK`  `owner' = 3 - owner` -> `owner' = 4`
- `OnePhysicalJointAttempt`  `phase' = "duplicate" /\ sends' = sends` -> `phase' = "duplicate" /\ sends' = sends + 1`
- `ReserveBeforeSubmission`  `IF digest' = "held" THEN "submit" ELSE "unsent"` -> `"submit"`
- `ReleaseOnlyProvenUnsent`  `"submit","stamped","unsent"` -> `"submit","stamped","unsent","response"`
- `IndependentResultValidity`  `candidate' = summary` -> `candidate' = (summary /\ memory)`
