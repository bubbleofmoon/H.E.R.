---
name: verify-memory-migration-tla
description: "Model-check HER memory upgrade, embedding publication, affinity admission, deferred access repair and recall previews with TLA+. Use for changes to memory identity, restore, participation or preview validation."
---

# Verify memory migration, affinity and recall previews

Follow one store from version 6 preflight through version 7 preparation. Explore a detached vector batch or an affinity registration and the checks between selecting a memory and returning its preview.

## Tool choice

Use TLA+ and TLC through `/statechart` to explore transaction, policy, restore and publication order. The files relative to this skill are `model/MemoryMigrationAffinity.tla`, `model/MemoryMigrationAffinity.cfg` and `model/MemoryMigrationAffinity.view.mjs`. Keep reports and mutation copies in scratch outside the checkout.

## Coverage record

Sync commit: 458fa401

Measured baseline at `458fa401` (WSL TLC 2.19): strict run stopped on `AffinityAccess` (973 generated, 630 distinct, depth 9). Full-graph `TypeOK`-only exploration: 8,532 generated, 3,971 distinct, depth 17, `NoDeadlock` pass, 37/37 `Next` actions fired (35 distinct-producing; `RetryInventory` revisits existing states with 240 transitions; `Done` stutters 1,228 transitions), 0 unfired.

Holding rules: `TypeOK`, `WholeUpgrade`, `BatchBoundToSource`, `FreshAdmission`, `VerifiedRepair`, `NoDeadlock`. Isolated single-line mutations on holding rules: 5/5 caught, 0 missed (`TypeOK`, `WholeUpgrade`, `BatchBoundToSource`, `FreshAdmission`, `VerifiedRepair`).

Broken rules (shortest traces):
- `AffinityAccess` (8 steps: `Preflight -> BeginUpgrade -> CommitUpgrade -> RegisterScope -> SelectRecall -> TryScore -> FenceScope -> ReadScore`).
- `CurrentMaterial` (10 steps: `Preflight -> BeginUpgrade -> CommitUpgrade -> SelectRecall -> ConfirmView -> CheckPlan -> AdvanceWake -> CheckConversation -> CheckSources -> Publish`).
- `CurrentAuthority` (10 steps: `Preflight -> BeginUpgrade -> CommitUpgrade -> SelectRecall -> ConfirmView -> ChangeSettings -> CheckPlan -> CheckConversation -> CheckSources -> Publish`).

### Covered files and functions

Numbers are declaration lines at the sync commit. The `her-memory/src` anchors are unchanged from the prior baseline.

- `her-memory/src/migrate.rs` — `PendingEmbeddingBatch::encode` 128, `precheck_readonly` 181, `MemoryMigrator::select_embedding_batch` 490, `pending_batch` 509, `publish_embedding_batch` 537, `select_pending_embeddings` 675.
- `her-memory/src/lib.rs` — `ensure_runtime_meta` 188, `db_incarnation` 199, `db_incarnation_within` 203, `rotate_incarnation` 243, `prepare_in_place` 315, `migrate` 388, `atomic` 490, `material_filter` 832, `visible_hits_by_ids_within` 856, `archive_memory` 1999.
- `her-memory/src/dense.rs` — `publish_rows` 1039, `valid_embedding_batch` 1086.
- `her-memory/src/store.rs` — `MemoryStore::check_source` 393, `incarnation` 450, `for_reader` 474, `current_admission_generation` 732, `mark_scopes_revoking` 782, `mark_scopes_active` 787, `mark_scopes_state` 791, `apply_automated_affinity_update_at` 921, `Reader::affinity_for_person_at` 1085, `visible_hits_by_ids_within` 1163, `Admin::archive` 1870.
- `her/src/memory.rs` — `rotate_incarnation_on_restore` 287, `open_read_only_for_wake` 598, `open_preview_under_gate` 846, `open_migration_writer` 931, `verify_batch_incarnation_readonly` 994, `InitialStoreIdentity::inspect` 1133, `checked_reader` 1151, `backup_publication_guard` 1187, `run_migration_sql_unit` 1236, `run_migration_locked` 1280.
- `her/src/social_state.rs` — `session_allowed` 502, `access_allowed` 582, `capture_affinity_generation` 594, `scope_admitted` 611, `service_covers` 621, `inbound_admitted` 628, `mimic_admitted` 634, `participation_admitted` 640, `mode_stamp_now` 1033, `current_policy_now` 1039, `selected_policy_now` 1046. `her/src/chat.rs` — `allowed_key` 85, `allowed_in_mode` 105. `her/src/mode.rs` — `is_companion` 52.
- `her/src/config_tx.rs` — `collect_scope_candidates` 640, `AffinityScopeSync::prepare_for_modes` 699, `mark_revoking_before_publish` 737, `rollback_revoking` 745, `mark_readmitted_after_publish` 753, `PendingAccess::prepare` 770, `abort` 795, `published` 834, `commit_access_setting_change` 864, `commit_access_lists` 930, `settings_action` 2116.
- `her/src/social_state.rs` — `set_mode_isolated_locked` 1148, `participation_lost` 3479, `finish_access_change_with` 3775, `affinity_generation_mismatches` 3800, `reconcile_affinity_generations_locked` 3841, `repair_batch` 3878, `finish_affinity` 3980.
- `her/src/social_state/access.rs` — `bind_archive` 921, `memory_binding` 1015, `effective_memory` 1035, `consistent` 1057, `prepare_memory` 1073, `check_rollback` 1112, `finish_memory` 1149, `apply` 1234, `invalidate_targets` 1625.
- `her/src/restore.rs` — `writer_gate_shared_within` 483, `writer_gate_exclusive` 509, `quiesce` 731, `recovery_pending` 807, `stop_and_replace` 1113, `apply_with_staged_memory` 1343, `reconcile_conversations` 1429.
- `her/src/briefing.rs` — `assemble_core` 1534, `preview_plan_within` 2725, `preview_recall` 2809. `her/src/briefing_delivery.rs` — `plan` 54, `filter_held_for_incarnation` 101, `delivered` 179, `next_generation` 216.
- `her/src/conversation_state.rs` — `ConversationState::read_preview` 1546, `acquire_after` 2119, `acquire_raw_after` 2131.
- `her/src/memory_actions.rs` — `same_preview_source` 555, `classify_preview_validity` 573, `preview_view` 738 (calls `participation_admitted` at 757), `select_preview` 770, `handle_preview` 818, `read_conversation` closure 846, `execute_memory_op` 1369, `preview_publication_checks_source_beyond_the_visible_excerpt` 2899.

## Scope, bounds and assumptions

- **Upgrade and backfill.** Start with one populated tagged or untagged version 6 store. Only committed tables, version and metadata are visible. A tagged store can supply an early selection. Assume a successful backup and stable legacy fingerprint. One valid vector for active row 1 is encoded outside the transaction. Recheck the store, row and scope before advancing cursor 0. A changed or archived row holds progress. A different tag refuses the old batch.
- **Admission.** `SamplePolicy` represents the result of loading the document, selecting a mode stamp and normalizing in that mode. Capture under the config gate needs current participation. An error cannot register a row. Chat permits an allowed empty-list fallback. Mimic requires an explicit grant and session permission. Both need service coverage. An absent service list defers to launch selection and an explicit empty list serves no key. Closed agent admits only its owner for participation and disallows previews. `scope_admitted` remains relevant to historical resets and does not establish Mimic participation.
- **Policy publication.** Compare old and new participation in their respective modes. Fence a lost participant first. Same-mode loss includes the last explicit Mimic entry and independent withdrawal on an already unserved key. A mode switch retires tokens before publication even when participation survives. The model combines successful rotation and publication. An unverifiable mode write retains the fence. Definite rollback or later readmission advances the generation again. The labels `revoking_g1` and `active_g2` identify the first fence and second admission, with SQL generations 2 and 3.
- **Deferred repair.** After an access edit, inventory failure can leave the token pending behind the generation fence. Model one frozen operation, a stable pending set, matching nonce and parent, and an equivalent revoking row in each tagged image. `PrepareMemory` holds exclusive restore protection. Forward replacement binds the new baseline. `CheckRollback` samples the installed member before tag rotation. Consistency requires the same incarnation and either an identical row or a strictly newer generation. A verified rollback carries the prior row floor under the rotated identity. A mismatch retains the original evidence and blocks this repair. Ordinary inventory recovery can retry. The scenario covers verification before token retirement, excluding later partial writes.
- **Restore boundary.** `ReplaceStore` models a tagged replacement without pending duties while the lease is released. `FinishMemory` combines rotation and handoff under exclusion. A pending full restore blocks view and conversation reads. Full archive binding, retained ledger reconciliation, sidecar handling and writer shutdown bound these inputs. The model makes no claim that a production console survives quiescence.
- **Preview.** Assume stable credentials and time, a valid initial token, one visible fact and a fixed hint. Fold successful intermediate conversation and reader probes into selection. Refresh the companion mode stamp, participation and view before checking the briefing generation and held IDs. Unverifiable policy or contention yields 503, denial or a mode change yields 403, and a settings or source conflict yields 409. The final token read retains the shared restore lease through return and releases the social lock. The subsequent SQLite snapshot checks identity, full source and rendered block. No hit or receipt is written.
- **Size budget.** Target at most 25,000 distinct states. Allow one batch or registration, one selection, one interfering change or access cycle and at most one replacement. Only a pending withdrawal without a batch or score branches through restore handoff. Repeated outages use the same state. Exclude multi-row work, additional cycles, transport, timeouts and crash recovery.

A conservative source bound is 22,904 states. Before migration allow four phases, two tag histories, two identities and 14 preview/check combinations (224). After migration allow two tag histories, 14 preview/check combinations and nine batch/score combinations (five idle-batch score outcomes or four non-idle batch stages). The remaining policy, material and repair combinations have these upper bounds, with generation determined by scope.

| Branch | Limit |
| --- | ---: |
| Initial participating policy, two starting scopes and six material states | 24 |
| Other initial policies or unreadable refresh | 10 |
| Pending fence or definite rollback | 6 |
| Mode publication, uncertainty or readmission | 8 |
| Same-mode removal, outage or readmission before replacement | 10 |
| Pending full restore | 4 |
| Pending memory handoff and rollback checks | 9 |
| Rotated memory handoff, conflict or subsequent admission | 17 |
| Ordinary tagged replacement | 2 |

These 90 combinations give 22,680 migrated states before excluding incompatible combinations (measured full-graph `TypeOK`: 3,971 distinct states).

## Reading results

`WholeUpgrade` requires atomic schema and tag changes on the admitted store. `BatchBoundToSource` ties vector and cursor to the same current row. `FreshAdmission` forbids reuse of a fenced generation. `VerifiedRepair` checks the modeled token retirement, identity rotation and lease exclusion. `TypeOK` checks domains.

Inspect the three historical witnesses independently in scratch.

- `AffinityAccess` — `TryScore`, `FenceScope`, `ReadScore`. The automated update checks active generation and version. The exact-key reader loads an existing score without consulting the generation table. A library read alone establishes no external disclosure.
- `CurrentMaterial` — `AdvanceWake` after `CheckPlan` or `ArchiveRow` after `CheckSources` can precede `Publish`. The strict property lasts through return. The source transaction ends earlier.
- `CurrentAuthority` — `ChangeSettings` after `ConfirmView` can precede `Publish`. The final conversation read takes the sampled view. A later token change is detected only if it precedes that read.

Check the caller and lock lifetimes before reporting a live bug. Preserve the return-time properties when code admits a trace. If a caller excludes a step, refine the transition and repeat the measurement.

## Scratch mutations

Use one fresh scratch copy per property. Each line below the name is an exact `find -> replace` pair. Split once on ` -> ` and preserve indentation. Isolate the target check so an earlier failure cannot mask it. For the last three require a distinct witness involving a stale write after reactivation, an edit beyond the excerpt before source validation, or a settings edit before refresh, respectively.

~~~text
TypeOK
  /\ phase' = "previewed" ->   /\ phase' = "lost"

WholeUpgrade
  /\ (IF legacyTag THEN metadata = "inc1" ELSE metadata = "none") ->   /\ TRUE

BatchBoundToSource
             /\ cursor' = IF change = "row_changed" THEN 0 ELSE 1 ->              /\ cursor' = 1

FreshAdmission
  /\ generation' = generation + 1 ->   /\ generation' = generation

VerifiedRepair
  /\ repair \in {"clear", "rebound", "verified_rollback"} ->   /\ TRUE

AffinityAccess
  /\ score' = IF Active /\ generation = 1 THEN "applied" ELSE "rejected" ->   /\ score' = IF Active THEN "applied" ELSE "rejected"

CurrentMaterial
     IN preview' = IF metadata = "inc1" /\ visible /\ sameSource ->      IN preview' = IF metadata = "inc1" /\ visible

CurrentAuthority
                ELSE IF change = "settings_changed" THEN "invalidated_409" ->                 ELSE IF FALSE THEN "invalidated_409"
~~~
