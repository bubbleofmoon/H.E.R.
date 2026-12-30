---
name: verify-memory-records-tla
description: "Model-check HER memory authority/provenance, person card corrections, legacy impression imports, and slang learning recovery with TLA+."
---

# Verify memory records

Sync commit: 99c66fd0

Use this skill for changes to the authority behind a record, the evidence it carries, and what happens when work resumes after a correction, deletion or interruption. Measured baseline at `99c66fd0` (WSL TLC 2.19, `CHECK_DEADLOCK TRUE`, all 4 models deadlock-free with 0 unfired `Next` actions; 16/16 isolated holding-invariant mutations caught, 0 missed). All **11 strict failures and 16 holding checks** (including four `TypeOK` checks) matched source predictions.

## Run and interpret

Use /statechart with TLC 2.19. For each name below use the matching `.tla`, `.cfg` and `.view.mjs` files in `model/`. Run the checked-in strict specification first. It may stop at the first violation. In separate scratch copies isolate each property, then explore the full graph with just `TypeOK` and deadlock checking. Record distinct states, depth, deadlocks and coverage of every action including terminal stuttering. Target 15,000 distinct states or fewer per model with a hard limit of 25,000. Keep evidence and scratch copies outside the checkout.

| Model | Strict gen / dist / depth | Full `TypeOK` gen / dist / depth | `NoDeadlock` | `Next` coverage (excl. `Init`) | Holding | Broken (shortest steps) | Mutations |
| --- | --- | --- | --- | --- | --- | --- | --- |
| `MemoryAuthorityAndProvenance` | 3,743 / 1,573 / 5 | 23,729 / 7,836 / 10 | pass | 10/10 TLC counters (10 named `Next` disjuncts; 9 distinct-producing; `Done` 394) | `TypeOK`, `ScopeIsolation`, `ACLCurrentAtOperation`, `AuthenticProvenance`, `SupersessionRestricted`, `NoLearningRevisionUpgrade`, `NoDeadlock` | `ForgottenStaysForgotten` (4) | 6/6 caught |
| `PersonCardCorrections` | 7 / 7 / 2 | 43,119 / 11,250 / 10 | pass | 11/11 TLC counters (11 named `Next` disjuncts; 10 distinct-producing; `Done` 540) | `TypeOK`, `EvidenceScopeAgreement`, `NoDoubleDecay`, `ManualAffinityIntegrity`, `NoDeadlock` | `SingleActiveReplacement` (1), `CorrectionWins` (2), `VersionSpecificApproval` (3) | 4/4 caught |
| `LegacyImpressionImport` | 1,250 / 715 / 18 | 1,709 / 933 / 23 | pass | 17/17 TLC counters (17 named `Next` disjuncts; 16 distinct-producing; `Done` 317) | `TypeOK`, `ReceiptAndImportAtomic`, `ExactSourceCleanup`, `AmbiguityRemainsPrivate`, `NoDeadlock` | `NoDuplicateImport` (17), `ForgetSurvivesRetry` (18) | 4/4 caught |
| `SlangLearningRecovery` | 47 / 41 / 12 | 1,552 / 1,267 / 31 | pass | 21/21 TLC counters (21 named `Next` disjuncts; 20 distinct-producing; `Done` 163) | `TypeOK`, `NoAbandonedJobReplay`, `NoDeadlock` | `CompleteOutputRequired` (11), `ManualDecisionPreserved` (13), `ExclusiveWindowConsumption` (14), `PendingCommitRecoverable` (15), `QueueBounded` (17) | 2/2 caught |

Each model checks finite safety traces. A failed check describes a reachable ordering in the stated abstraction. Reproduce it against the named entry point before drawing conclusions about callers. Counters and history fields prefixed with `all` survive deletion, replacement and queue pruning. Auxiliary observations such as admission revision, reviewed version and successful writes describe the trace and add no runtime enforcement.

**Boundary with `verify-memory-migration-tla`.** That skill owns schema preparation, embedding batches, affinity admission generations, participation changes, deferred access repair and recall preview publication. Start with usable stores and a fixed eligible affinity scope here. Legacy import covers only the member source, its receipts and the ambiguity union across memory-only replacement. Exclude the general migration pipeline, backup validity, restore choreography, runtime selection, transport, real model output generation and liveness.

## MemoryAuthorityAndProvenance

### Source map

- `her/src/memory_actions.rs` — `normalize_tool_call` 130, `WriteLearning::permits_revision` 234, `allowed_within` 242, `admit_action` 270, `prepare_tool_action` 323, `execute_tool_action_with_store` 375, `execute_checked_lookup` 392, `scoped_learning_key` 696, `handle_inner` 991, `parse_and_authorize` 1066, `execute_memory_op` 1369, `explicit_search` 1513, `verified_message` 1771.
- `her/src/mcp.rs` — `call_tool_with_source_and_store` 323. `her/src/harness.rs` — `TurnMemoryStore::execute_tool` 106. `her/src/social_state.rs` — `learning_revision_within` 799.
- `her-memory/src/lib.rs` — `PROVENANCE_V3` 65, `atomic` 490, `resolve_reader_scope_within` 582, `visibility_filter` 792, `search_with` 917, `write_memory_inner` 1913, `upsert_memory_inner` 1948, `forget_memory` 1982, `can_read_id` 1992, `archive_memory` 1999, `revoke_acl` 2095.
- `her-memory/src/store.rs` — `for_reader` 474, `search_read_only` 1138, `write_message_with_policy` 1235, `write` 1367, `forget` 1808, `grant` 1835, `revoke` 1855, `archive` 1870.

### Bounds and ordering

A owns one group or private row. B is a non-owner group reader. One administrator grants and withdraws B's session access and can archive row 1. A checked search or a forget by A or B can span a grant change. Lookups use one SQLite snapshot, immediate for hit updates and deferred otherwise. Forget checks visibility and deletes in the same immediate transaction. The epoch records authority at SQL execution. The administrator's all-scope read privilege, teams, wildcard expansion, event side writes and preview reads are outside this run.

One journal, current tool, or HTTP write competes with the reader. Cross all reader cases with journal, current and valid newer corrections. Use group rows and A's forget for negative requests, and B's search for the console cases. Authorization represents a successful policy and mode validation under shared restore protection, or a rejected request. A turn tool drops the social gate after preparation. HTTP retains it through execution. Already prepared tools may still execute. Revision 1 can be disabled (0) and re-enabled (2). An absent original grant stays denied. A current request samples the current grant. The revision used is a ghost of the authorization decision. The prepared operation carries no fresh revision check at commit, so withdrawal after preparation can still allow the original operation to finish.

The conversation token is required even for console writes. Missing tokens fail. Only an authorized console without the agent-call header bypasses learning policy. `marked` has the header. Tools strip both message ID and supersession fields. The plain write probes a reserved source label against a matching agent note. HTTP corrections use distinct message IDs and a linked predecessor. The message check requires incoming, untruncated, matching plain text, author, private peer where applicable and a timestamp. Missing sequence defaults to zero. A missing message with a correction target fails. A repeated note either hits the existing row or creates row 2. The model excludes relinking an existing successor and the owner's unlinked-note exception.

| Check | Expected | Property and harm |
| --- | --- | --- |
| TypeOK | Hold | Requests, row states, IDs and authority must stay in their domains so invalid values cannot mimic a successful write. |
| ScopeIsolation | Hold | B must never read A's private row, even with a grant. Disclosure would expose private facts. |
| ACLCurrentAtOperation | Hold | B's successful search or deletion needs a live grant and a shareable row at execution. Stale authority could leak or erase data. |
| AuthenticProvenance | Hold | Only verified incoming text can gain the reserved message source. A forged label would make model text look witnessed. |
| SupersessionRestricted | Hold | A new link must replace a live same-session predecessor from the same speaker with later evidence and archive it atomically. Otherwise a correction could suppress another fact. |
| NoLearningRevisionUpgrade | Hold | Journal admission needs the original nonempty revision and execution retains its admitted decision. Rebinding could authorize previously denied learning. |
| ForgottenStaysForgotten | Fail | An already prepared duplicate must not reinsert a deleted note under a new ID. The forgotten content would return. |

**Expected witness.** Choose `current` and `forgetA`. Run `AuthorizeWrite -> PrepareReader -> ReaderTransaction -> WriteNote`. The upsert finds no row after deletion. Its exact-match lookup has no durable deletion receipt.

## PersonCardCorrections

### Source map

- `her-memory/src/store.rs` — `correct_card_line` 541, `apply_passive_decay_at` 873, `apply_automated_affinity_update_at` 921, `supersede_dated_event` 1648, `dated_events` 1665, `save_card_version` 1716, `visible_cards` 1726, `mutate_affinity_at` 1978, `person_card_detail` 2080, `approve_pending_card` 2092, `decay_periods` 2507, `projected_affinity_view` 2517, `apply_decay_to_row_tx` 2540, `is_evidence_visible` 2607, `is_card_visible_to_reader` 2623, `write_card_version_tx` 2691.
- `her-memory/src/lib.rs` — `DATED_EVENTS_V6` 117, `atomic` 490. `her/src/digest/conversation.rs` — `build_card_plans` 673, manual private selection 686 and pending flag 802.
- `her/src/memory_actions.rs` — `handle_person_card_route` 1543, approval 1641, correction 1666, affinity 1701. `her-ui/src/pages/memory/PeopleCardsTab.tsx` — `handleApprove` 177, `handleCorrect` 197, `submitAffinityAction` 233.

### Bounds and ordering

One person, two competing versions and two evidence rows. The review case replaces pending 1 with pending 2. The correction case seeds active owner fact 1 and a pending copy in 2. IDs 3 and 4 distinguish the derived correction and merged approval where SQL allocates fresh versions. A correction replaces a matching line or appends when oldLine is omitted. It leaves pending material intact. Approval has no expected version field. The reviewed ID is an observation from a separate detail call. Each save, correction, approval or event link is one store transaction.

The group digest case lets a prepared inference arrive on either side of a correction. Compare exact lines. New active owner quotes are preserved and superseded owner quotes are filtered, while the old inference can return. Check the seeded group's two active evidence rows with fixed ACL and stable material during the visibility call. The second is local or foreign private. This is a store API fixture. Exclude concurrent changes within the multi-query visibility read. Event 1 can name itself, valid successor 2 or missing ID 3. Retry a valid link once to check the empty-pointer guard.

Start unpinned at 60, version 1, one seven-day period due and no prior budget use. Two sweeps can race one +3 interaction captured at version 1 and one owner set, pin or reset. Read-only projections do not persist decay. Each writer runs in one immediate transaction. Pin and automated scoring apply due decay inside that transaction. Set and reset move the decay anchor directly. The UI supplies expectedVersion, while missing or null on the route allows an unconditional manual write. Automation requires the captured version. Hold generation constant.

| Check | Expected | Property and harm |
| --- | --- | --- |
| TypeOK | Hold | Version pointers, line sets, scores, counters and outcomes stay in range. Impossible values could hide a lost edit. |
| VersionSpecificApproval | Fail | The approved input must be the one reviewed. A newer proposal could otherwise be published unseen. |
| CorrectionWins | Fail | A correction must remain present and an explicitly replaced line must stay out. Conflicting facts could return. |
| EvidenceScopeAgreement | Hold | Both active evidence records must be visible before the group sees the card. One hidden quote could disclose a private source. |
| SingleActiveReplacement | Fail | A populated card needs one active version and a superseded event needs a distinct live successor. A self-link or dangling ID can hide the only event. |
| NoDoubleDecay | Hold | At most one decay step may be charged across all writers for this period. Repeated charges distort the score. |
| ManualAffinityIntegrity | Hold | Stale automation cannot undo a manual score, pin or reset. The owner's controls would otherwise be unreliable. |

**Expected witnesses**

- `VersionSpecificApproval` — in review, `ReviewPending -> ReplacePending -> Approve` approves 2 after reviewing 1.
- `CorrectionWins` — in digest, replace the old inference with `OwnerCorrection -> SaveDigest`. Both lines remain. In correct, `ReviewPending -> OwnerCorrection -> Approve` can also copy obsolete pending evidence into the merge.
- `SingleActiveReplacement` — `LinkEvent` accepts 1 or 3 as successor. The store checks the old row and its empty pointer only. This witness concerns the public Rust store method. It makes no claim about a console event route.

## LegacyImpressionImport

### Source map

- `her/src/memory/legacy_impressions.rs` — `classify_member` 44, `collect_plan` 156, `read_ambiguity_fingerprints` 205, `read_ambiguities_on_conn` 214, `write_ambiguities_on_conn` 236, `merge_ambiguity_fingerprints_in_file` 262, test-only `merge_ambiguity_fingerprints` 294, `cleanup_with_exclusions` 311, `import_with_identity` 380.
- `her-memory/src/migrate/legacy_impressions.rs` — `import_member_traits` 11, `already_recorded` 66. `her-memory/src/lib.rs` — `atomic` 490, `write_memory_inner` 1913. `her-memory/src/store.rs` — `forget` 1808.
- `her/src/memory.rs` — `InitialStoreIdentity::checked_reader` 1151, `run_migration_locked` 1280, non-backfill dispatch 1384–1389. `her/src/restore.rs` — `writer_gate_exclusive` 509, `stop_and_replace` 1113, live fingerprint read 1142, staged copy and merge 1253–1280, `apply_with_staged_memory` 1343.

### Bounds and ordering

Two group traits, one eligible member A, one conflicting label B, one exact receipt, one metadata edit, at most one memory-only restore and one retry. An exact card line may already cover A in both images. Assume clean input, a stable canonical identity for A, no fingerprint collisions and an archive predating this member import. B's conflict can age out after its fingerprint commits. The unrelated B entry remains intact. Omit last-seen bookkeeping, credential filtering, multiple eligible members and whole-runtime rollback.

Compare the sampled social document again under shared restore protection, then check store identity independently. Plan from the sampled evidence and existing exclusions. New ambiguity fingerprints commit separately before member writes. One immediate member transaction inserts the exact conversation, member and text receipt and, if needed, the memory, index, provenance and audit rows. A duplicate receipt or exact prior record suppresses insertion. The social gate does not span SQL. Conditional cleanup rereads under that gate and publishes only a matching source. A metadata change leaves the entire entry for retry. Interrupt before the member commit or after it before social publication. Forget can run between commit and cleanup.

Restore can start only between attempts. The exclusive restore interval freezes the live fingerprint set. A successful copy still needs a separate size check. Merge live ambiguities into the staged file before installing the older database. No import receipt union occurs. The history counts successful insertions across both images. The strict duplicate rule counts repeated work even if the two rows never coexist.

| Check | Expected | Property and harm |
| --- | --- | --- |
| TypeOK | Hold | Source states, checks, receipt and history stay in their finite domains. Invalid markers could authorize cleanup prematurely. |
| ReceiptAndImportAtomic | Hold | Each insertion commits with its receipt. A receipt alone must have prior coverage or deletion. Split effects could lose or duplicate traits. |
| NoDuplicateImport | Fail | The same source must cause at most one insertion across retries. A restored older image can let stale evidence count twice. |
| ForgetSurvivesRetry | Fail | A deleted imported trait must never return through that source. Recovery could undo an intentional deletion. |
| ExactSourceCleanup | Hold | Cleanup must preserve changed entries and the unrelated trait. A stale cleanup would erase a concurrent edit. |
| AmbiguityRemainsPrivate | Hold | The conflicted label must stay excluded even after history ages out. Wrong attribution would publish a trait about the wrong person. |

**Expected witnesses.** Start without prior coverage. Take `SampleDocument -> CheckDocument -> CheckStore -> CollectPlan -> PersistConflict -> ImportTrait`. Interrupt before social cleanup. For `ForgetSurvivesRetry` also take `Forget` after the insertion and before restore. Use `CopyArchive -> VerifyCopy -> MergeFingerprints -> InstallArchive -> Retry` and repeat successful preflight and import. The new insertion violates `NoDuplicateImport` and, in the deletion case, `ForgetSurvivesRetry`. A same-image retry retains the receipt and skips insertion.

## SlangLearningRecovery

### Source map

- `her/src/slang_learn.rs` — `due_retained_windows` 188, `spawn_auto` 274, `run_auto_reserved` 283, `prune_abandoned_jobs` 422, `JobTicket::drop` 449, `MAX_PENDING_JOBS` 469, `reserve_job` 471, `job_gate` 509, `batch_signature` 606, `write_windows_file` 704, `read_refusals_file` 746, `sync_with_disk` 770.
- `her/src/slang_learn.rs` — `snapshot_with_runtime` 846, `record_consumed_signature` 874, `remove_batch_from_window` 887, `consume_batch_with_runtime` 916, `is_batch_consumed` 948, `stage_pending_commit` 963, `apply_pending_upserts` 980, `reconcile_pending_commit` 993, `refusal_blocked` 1012, `record_refusal_backoff` 1031, `maybe_trigger_with_runtime` 1074.
- `her/src/slang_learn.rs` — `parse_extraction_checked` 1247, `upsert_entry` 1360, `research_with_runtime` 1625, `queue_research` 1725, `queue_manual_extraction` 1744, `extract_once_with_runtime` 1832, malformed repair consumption 1936–1943, preview and stage 2004–2023, ordinary save and consumption 2025–2061.
- `her/src/slang.rs` — `read_entries_with_hash_locked` 128, `mutate_entries` 137, `reconcile_if_hash` 152, `save_entries_for_runtime` 170. `her/src/console.rs` — `handle_slang_batch_delete` 2583, `handle_slang_batch_confirm` 2626, `handle_slang_batch_reject` 2677.

### Bounds and ordering

Two ticket offers in either order, one manual and one automatic, before the first start. A separate saturation case has 15 live predecessors and ends after both offers. The queue gate protects pruning and reservation. The FIFO head holds the active job lock. The first worker can exit after staging or after publication. Its marker unlocks, leaving a stale queue entry for a surviving waiter to prune. The run history survives pruning. Research uses this same ticket mechanism. Research-specific enrichment, thread creation errors and scheduler timing are excluded.

Two distinct eligible batches A and B have stable message IDs and different target terms. The first request targets A. The second may target A again or B. Model one candidate with meaning, one optional console edit, one repair attempt and two hash classes, unchanged or different from the latest preview. Assume saves change bytes and no hash returns to its earlier value. No window growth, signature eviction, library truncation or explicit reset occurs at this bound. Batch removal and signature recording share a windows-file replacement. Publication counts survive repeated consumption. A valid empty array consumes without learning. A backend repair error leaves input available. Only the first job can refuse or produce malformed output. A persisted refusal remains current until the next attempt. Manual queue extraction skips backoff by design. A queued automatic worker rechecks it. An unreadable refusal file yields an empty map.

Window operations take the state mutex and window file lock. Store operations take the separate library lock. Model preview, pending-file save, entry publication and consumption separately. The normal writer upserts against current entries, preserving existing status and recreating absent terms as candidates. Recovery reads pending data, conditionally upserts by hash and then consumes even on mismatch. An independent trigger can start reconciliation while the job lock is held. Bound it to finish before the worker marks consumption. A worker crash instead lets the next job reconcile before taking its snapshot. Exclude nested crashes and refusal-file cleanup after the final attempt.

| Check | Expected | Property and harm |
| --- | --- | --- |
| TypeOK | Hold | Job IDs, batches, phases, decisions and history remain well formed. Invalid states could hide replay or loss. |
| ExclusiveWindowConsumption | Fail | A batch must publish at most once, even across recovery. Two upserts inflate the evidence count. |
| CompleteOutputRequired | Fail | Unparseable output must leave unprocessed input available. Consuming it loses a learning opportunity. |
| PendingCommitRecoverable | Fail | A staged batch must remain pending or have both publication and consumption evidence. Dropping pending work after an unrelated edit silently loses learning. |
| ManualDecisionPreserved | Fail | A stale result must respect confirmation, rejection and deletion. Recreating a deleted term reverses the owner's choice. |
| QueueBounded | Fail | At most 16 tickets may be retained and automatic work must respect an applicable refusal. A failed read can cause another unwanted call. |
| NoAbandonedJobReplay | Hold | Each ticket can start once and abandoned tickets cannot run again. Replaying a dead worker would manufacture work. |

**Expected witnesses**

- `ExclusiveWindowConsumption` — after `Stage`, run `TriggerRead -> ReconcileStore -> Publish`. The trigger and the original worker both increment A.
- `CompleteOutputRequired` — `ModelReply -> RepairReply -> MarkConsumed` with two malformed replies removes A.
- `PendingCommitRecoverable` — `Stage -> ConsoleEdit -> Crash -> StartJob -> InspectPending -> ReconcileStore -> ReconcileWindows`. An unrelated edit changes the hash. No upsert runs and the pending record disappears.
- `ManualDecisionPreserved` — `Stage -> ConsoleEdit -> Publish` with deletion recreates the candidate.
- `QueueBounded` — a manual refusal on A precedes an already queued automatic extraction of A. After `RecordRefusal` and the ticket handoff, choose the read error at `CheckBackoff`. `DecideBackoff` permits the call. The capacity clause alone is expected to hold.

## Scratch mutations

The baseline predicts 11 failures above. Use each witness without modifying the model. For the 16 expected holds below, start each trial with a fresh scratch copy and isolate the named check so a known failure cannot mask the result. Run the unmodified copy first, then apply exactly one literal single-line `find -> replace` pair. Expect the named invariant to fail. Investigate a missed mutation, parse error or dead action separately. Keep every strict check in the distributed configurations.

### MemoryAuthorityAndProvenance

- `TypeOK` — `noteId = 0` -> `noteId = 3`
- `ScopeIsolation` — `(grant = "live" /\ ~privateRow)` -> `(grant = "live")`
- `ACLCurrentAtOperation` — `grant = "live" /\ ~privateRow` -> `grant # "absent" /\ ~privateRow`
- `AuthenticProvenance` — `stored' = "agent"` -> `stored' = "verified-message"`
- `SupersessionRestricted` — `SpeakerMatches == request # "otherSpeaker"` -> `SpeakerMatches == TRUE`
- `NoLearningRevisionUpgrade` — `request # "journal" \/ revision = 1` -> `request # "journal" \/ revision # 0`

### PersonCardCorrections

- `TypeOK` — `score = 60` -> `score = 101`
- `EvidenceScopeAgreement` — `(\A i \in 1..2 : Visible(i))` -> `(\E i \in 1..2 : Visible(i))`
- `NoDoubleDecay` — `IF due /\ ~pinned` -> `IF TRUE /\ ~pinned`
- `ManualAffinityIntegrity` — `IF ~pinned /\ version = 1 THEN` -> `IF ~pinned THEN`

### LegacyImpressionImport

- `TypeOK` — `allImports = 0` -> `allImports = 3`
- `ReceiptAndImportAtomic` — `receipt' = TRUE` -> `receipt' = FALSE`
- `ExactSourceCleanup` — `entry' = IF entry = sample THEN` -> `entry' = IF TRUE THEN`
- `AmbiguityRemainsPrivate` — `stagedExclusion' = excluded` -> `stagedExclusion' = FALSE`

### SlangLearningRecovery

- `TypeOK` — `phase = "reserve" /\ ahead \in {0, 15}` -> `phase = "reserve" /\ ahead \in {17}`
- `NoAbandonedJobReplay` — `IF Head(queue) \in abandoned THEN` -> `IF FALSE THEN`
