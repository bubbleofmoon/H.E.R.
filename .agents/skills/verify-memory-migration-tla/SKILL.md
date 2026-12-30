---
name: verify-memory-migration-tla
description: "Model-check HER's memory upgrade, affinity admission and recall preview with TLA+. Use when changing schema or batch migration, restore identity, scope revocation or readmission, or the checks before returning a memory preview."
---

# Verify memory migration, affinity and recall previews (TLA+)

Follows one memory store and one conversation from a version 6 preflight through a version 7 upgrade, a possible access change and a read-only preview. The model asks whether protection lasts until the caller receives the result.

## Plain-language property and harm

- **WholeUpgrade** requires the admitted store to commit the tables, version and identity together or retain the old state, so a failed upgrade cannot strand the user's memories.
- **BatchBoundToSource** requires a saved vector and its progress marker to describe the same current row in the original store, so an edit cannot be skipped or indexed under the wrong identity.
- **FreshAdmission** requires a newer generation whenever access restarts, so an old scoring request cannot regain permission.
- **AffinityAccess** requires current admission for an automated score change or a stored score read, so a withdrawn conversation cannot change or reveal a relationship score.
- **CurrentMaterial** requires the chosen source, database and briefing to remain current through return, so a user cannot receive corrected, withdrawn or already used material.
- **CurrentAuthority** requires the original settings and admission to remain valid through return, so an old request cannot disclose a block after access changes.

## Tool choice

Use **TLA+ / TLC** via `/statechart` to explore the gaps between SQLite transactions, policy checks and response construction.

- Spec: `.agents/skills/verify-memory-migration-tla/model/MemoryMigrationAffinity.tla`
- Config: `.agents/skills/verify-memory-migration-tla/model/MemoryMigrationAffinity.cfg`
- View: `.agents/skills/verify-memory-migration-tla/model/MemoryMigrationAffinity.view.mjs`

Keep all `/statechart` output and mutation copies in a scratch directory outside this checkout.

## Coverage record

- **Sync commit:** `34a298c8` (`her/verify-skills`)
- **Baseline model-check result and deadlock check:** Full `TypeOK` exploration: 2,636 generated, 1,323 distinct, depth 17, `NoDeadlock: PASS`, `TypeOK: PASS`. Via `/statechart`: the generated bug-path chart draws 21 states and 20 arrows (over the chart budget). `WholeUpgrade`, `BatchBoundToSource` and `FreshAdmission` pass; 3 strict invariants fail on `34a298c8` code:
  - `AffinityAccess` (8 steps): `TryScore` saves a score, `FenceScope` revokes access, then `ReadScore` returns the stored score during withdrawal.
  - `CurrentMaterial` (10 steps): after `CheckPlan`, `AdvanceWake` replaces the briefing, then `CheckConversation` → `CheckSources` → `Publish` still returns the block.
  - `CurrentAuthority` (10 steps): after `ConfirmView`, `ChangeSettings` edits recall settings, then `CheckPlan` → `CheckConversation` → `CheckSources` → `Publish` still returns the block.
- **Reachability result:** 65/65 declared enum, boolean and numeric probes reachable (41 via transitions, 24 satisfied in `Init`, 0 unreachable).
- **Mutation result:** 6/6 single-line scratch mutations caught with distinct traces: `WholeUpgrade` (4 steps), `BatchBoundToSource` (8 steps), `FreshAdmission` (6 steps), `AffinityAccess` (7 steps via stale write after reactivation), `CurrentMaterial` (10 steps via `EditClippedTail` before `ConfirmView`), `CurrentAuthority` (10 steps via `ChangeSettings` before `ConfirmView`).

### Covered files and functions

- `her-memory/src/migrate.rs` (125–142, 181–208, 490–593, 675–709). `precheck_readonly` identifies a populated store needing backup. `MemoryMigrator::select_embedding_batch`, `pending_batch`, `select_pending_embeddings`, `PendingEmbeddingBatch::encode` and `MemoryMigrator::publish_embedding_batch` give `SelectBatch`, `EncodeBatch` and `SettleBatch` their row, identity and cursor rules.
- `her-memory/src/lib.rs` (134–166, 188–255, 315–425, 490–501, 832–901, 1999–2019). `prepare_in_place`, `migrate`, `ensure_runtime_meta` and `atomic` define `BeginUpgrade`, `CommitUpgrade` and `RollbackUpgrade`. `db_incarnation`, `db_incarnation_within` and `rotate_incarnation` distinguish missing, preserved and replaced identities. `archive_memory`, `material_filter` and `visible_hits_by_ids_within` govern the archived row.
- `her-memory/src/dense.rs` (1039–1107). `publish_rows` checks the active row, subject, content, owner and scope. Assume `valid_embedding_batch` accepts the one vector.
- `her/src/memory.rs` (287–319, 598–630, 846–857, 931–1004, 1132–1199, 1236–1278, 1280–1503). `run_migration_locked`, `InitialStoreIdentity::inspect`, `checked_reader`, `backup_publication_guard` and `open_migration_writer` bind `Preflight` and preparation. `run_migration_sql_unit` calls `verify_batch_incarnation_readonly` before reopening. `rotate_incarnation_on_restore` gives `ReplaceStore` a new tag. `open_read_only_for_wake` and `open_preview_under_gate` separate the probe from the final reader.
- `her/src/restore.rs` (459–498, 707–742, 1089–1262). `writer_gate_shared_within`, `writer_gate_exclusive`, `quiesce` and `stop_and_replace` explain why a replacement cannot cross the retained restore lease.
- `her-memory/src/store.rs` (393–431, 449–481, 729–831, 921–1069, 1085–1123, 1163–1179, 1870–1881). `MemoryStore::check_source`, `incarnation`, `for_reader`, `Reader::visible_hits_by_ids_within` and `Admin::archive` supply the scoped source. `current_admission_generation`, `mark_scopes_revoking`, `mark_scopes_active` and `mark_scopes_state` supply the generation transitions. `apply_automated_affinity_update_at` and `Reader::affinity_for_person_at` are separate write and read boundaries.
- `her/src/config_tx.rs` (698–755, 765–835, 924–1011, 2109–2174). `commit_access_lists`, `PendingAccess::prepare`, `abort`, `published` and `AffinityScopeSync::prepare_for_modes`, `mark_revoking_before_publish`, `rollback_revoking`, `mark_readmitted_after_publish` order `FenceScope`, `RemoveAccess` and `ActivateAgain`. `settings_action` supplies a successful recall setting edit.
- `her/src/social_state.rs` (592–624, 3580–3622, 3634–3646, 3888–3934). `scope_admitted` and `capture_affinity_generation` explain the admitted registration. `finish_access_change_with` runs `reconcile_policies` after publication and `revoke_key_with` rotates the token in `RetireToken`.
- `her/src/briefing.rs` (1700–1759, 2725–2737, 2794–2864). `assemble_core`, `preview_plan_within` and `preview_recall` distinguish the internal relationship read from the returned recall block. `her/src/briefing_delivery.rs` (54–133, 179–195, 216–224) supplies `plan`, `filter_held_for_incarnation`, `delivered` and `next_generation` for `AdvanceWake`.
- `her/src/conversation_state.rs` (1491–1523, 1806–1844). `ConversationState::read_preview`, `acquire_after` and `acquire_raw_after` release the social lock, retain restore protection and refuse final contention without waiting.
- `her/src/memory_actions.rs` (555–655, 738–987, 1369–1392, 2590–2616). `preview_view`, `select_preview`, `handle_preview` and its `read_conversation` closure drive `SelectRecall`, `ConfirmView`, `CheckPlan`, `CheckConversation` and `Publish`. `classify_preview_validity` and `same_preview_source` drive `CheckSources`. `execute_memory_op` supplies `ArchiveRow`. `EditClippedTail` uses the source edit in `preview_publication_checks_source_beyond_the_visible_excerpt`.

See `docs/agents/mcp-memory.md` for the storage and preview contracts and `docs/agents/social-state.md` for access publication and lock order.

## Scope, bounds, and assumptions

- **One indivisible step** is one committed writer operation, a read snapshot, a completed local comparison or the response handoff. Opening the upgrade transaction exposes only the old committed values. The successful backup and identity recheck precede that opening. No copying, encoding or waiting takes place inside the modeled commit. `Done` stutters at the response or an upgrade failure without a request.
- **Upgrade.** One populated version 6 store starts tagged or untagged. `inc1` and `inc2` name the original and replacement objects. Only `metadata` records a durable tag. `previewed` means migration preflight. A tagged legacy store can supply a selection before the upgrade. The new tables and version preserve an existing tag. A failed schema transaction preserves the prior tag or its absence. Journal mode, backup bytes and initial legacy fingerprint checks are assumed correct.
- **Backfill.** `migrated` means the schema committed. Resumable data work has independent transactions. Start with provenance complete, one uncached active row at ID 1, cursor 0 and a fixed model. A skip retains cursor 0. Take at most one detached batch or one generation registration before selection. A replacement is an otherwise identical tagged copy while no restore lease is held, as in the replacement fixture. This exercises detached callers without asserting that a live console survives production quiescence.
- **Affinity.** One scope starts admitted by policy. `none` means no generation row. `active_g1`, `revoking_g1` and `active_g2` denote first admission, its fence and the next admission. SQL stores 1, 2 and 3 respectively, including 2 on an absent-row fence. A definite failure restores access with a bump. A successful withdrawal changes policy before token retirement. Readmission follows retirement. `scope_revoked` remembers the withdrawal even if policy later grants access again.
- **Score.** Try one direct store update with expected generation 1, absent score version 0, a fresh interaction and an allowed nonzero delta. Calling with a missing row exercises the store's rejection branch. `eligible` remembers admission at the attempt. `projection` records the admission at a subsequent exact-key read of that score. Later revocation cannot retroactively invalidate an earlier read or write. The reader is a library boundary. No claim about external delivery follows from a store read alone.
- **Preview.** Use one successful, nonempty selection, an initially valid token, stable credentials, one visible fact, a fixed hint and sufficient time. Fold the earlier successful conversation check and probe into selection. `confirmed` means the refreshed view matched. The briefing check, final token check, scoped SQLite snapshot and response remain separate. A held ID or changed briefing generation conflicts independently of the affinity counter. An ordinary setting edit changes the effective view while keeping memory enabled. Access denial returns 403, contention returns 503 and a verified conflict returns 409. No preview records a hit, reserves an ID or commits a receipt.
- **Interleavings.** Allow one source edit, settings edit, briefing change, access cycle or replacement during the request, including after the last relevant check. Stop new interference after batch settlement to retain its observed effects. These are exploration bounds. Exclude multiple rows, further admissions, model failures, busy retries, deadline expiry, crash recovery and transport after return.

## Reading results and distinguishing bugs from model drift

Use `/statechart` to inspect the shortest trace. At `34a298c8`, three strict properties fail as confirmed by TLC:

- `ReadScore` can return a previously saved score after `FenceScope`. The reader checks the exact key and does not consult the generation table. The automated writer does check it.
- `ChangeSettings` after `ConfirmView` can escape detection. The final conversation read accepts the already sampled view. Policy publication can also precede token rotation. A rolled-back removal advances the affinity generation without changing the briefing generation.
- An archive after `CheckSources` or a new briefing after `CheckPlan` can precede `Publish`. Compare the required return-time guarantee with the actual snapshot boundary. The shared restore lease excludes replacement but allows ordinary writers.

Check every transition against the listed Rust branches and lock lifetimes. Report a possible real bug when the same caller can execute the trace. Distinguish an internal read from a leaked response and a test-only replacement from a live restore. If a gate or a caller constraint forbids a transition, correct the model and rerun. Preserve the strict properties when the implementation admits the sequence.

## Keeping the sync commit honest

Before advancing the sync commit, compare each action and guard with the new revision. Record baseline violations separately from full reachability and deadlock evidence. If an invariant stops exploration, use scratch copies to inspect the remaining properties and enumerate all literals, including refusal reasons. Keep the checked-in configuration intact.

Apply each fault separately in scratch and look for the indicated new witness, even when another trace already violates the same property.

- **WholeUpgrade** — remove the identity comparison from `BeginUpgrade` so the old run can start on the replacement.
- **BatchBoundToSource** — set `cursor' = 1` in the settlement branch even for a skipped row.
- **FreshAdmission** — set `generation' = generation` in `ActivateAgain` to reopen the fenced generation.
- **AffinityAccess** — drop `generation = 1` from the score decision in `TryScore` to accept a stale write after reactivation.
- **CurrentMaterial** — drop `sameSource` from `CheckSources` to publish an edit beyond the excerpt that happened before validation.
- **CurrentAuthority** — bypass the settings mismatch branch in `ConfirmView` to return a block after an edit that preceded the refresh.
