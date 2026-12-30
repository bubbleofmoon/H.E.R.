---
name: verify-backup-restore-tla
description: "Model-check HER backup snapshot publication, restore transaction recovery/restart obligations, and retained restore evidence with TLA+."
---

# Verify backup and restore

Sync commit: 623923d6

Use `/statechart` with **BackupSnapshotPublication**, **RestoreTransactionRecovery** or **RestoreRetainedEvidence**. Each name selects the matching TLA+ module, configuration and view in this skill. Start with the transaction model for changes to stop, restart or cleanup.

Measured baseline at `623923d6` (WSL TLC 2.19, `CHECK_DEADLOCK TRUE`, all 3 models deadlock-free with 0 unfired `Next` actions; 14/14 isolated holding-invariant mutations caught, 0 missed):

| Model | Strict gen / dist / depth | Full `TypeOK` gen / dist / depth | `NoDeadlock` | `Next` coverage (excl. `Init`) | Holding | Broken (shortest steps) | Mutations |
| --- | --- | --- | --- | --- | --- | --- | --- |
| `BackupSnapshotPublication` | 61 / 57 / 5 | 2,358 / 1,533 / 43 | pass | 50/50 non-`Done` + `Done` (224) | `TypeOK`, `VerifiedBeforePublication`, `CoherentSourceSet`, `RetentionPreservesRecovery`, `NoDeadlock` | `LiveScratchProtected` (4), `NoUnverifiedOfflineCopy` (17) | 4/4 caught |
| `RestoreTransactionRecovery` | 130 / 108 / 7 | 6,226 / 4,087 / 70 | pass | 34/34 non-`Done` + `Done` (616) | `TypeOK`, `RollbackBeforeMutation`, `NoMixedRuntime`, `TerminalOutcomeStable`, `ScopeIsolation`, `NoDeadlock` | `RestartObligationPreserved` (6), `ConfirmationBindsPlan` (25) | 5/5 caught |
| `RestoreRetainedEvidence` | 2,186 / 2,002 / 8 | 4,168 / 3,664 / 18 | pass | 17/17 non-`Done` + `Done` (504) | `TypeOK`, `LiveLedgerPreserved`, `NoDoubleCharge`, `NoStaleCandidate`, `LearningDenialsSurvive`, `NoDeadlock` | `NoCredentialRevival` (7) | 5/5 caught |

Keep every shipped invariant enabled. An early counterexample can mask other failures. In separate scratch copies check each property independently with TypeOK, then explore the complete graph with TypeOK and deadlock checking for coverage. Record the first differing action, the persistent evidence before and after it, and the corresponding Rust call. Done stutters at a terminal result. These are finite safety checks with no fairness or eventual restart claim.

## RestoreTransactionRecovery

### Code and order

All anchors in this section refer to `her/src/restore.rs` unless another file is named.

- `Prepared::open_internal` 125 stages and hashes bytes at 157–172. It derives files at 298–307 and binds the runtime root, scope, replacement and removal lists and endpoint information at 308–344. `preview` 371 refuses pending recovery. `queue_inner` 2024 checks the preview under the operation gate and releases it before spawning at 2076–2077. `execute_with` 1570 reopens and compares at 1592–1598. A direct CLI invocation can supply a confirmation from another scope.
- `operation_gate` 386 and the lock order at 401–418 govern execution. Lines 1580–1591 take operation, restore and full-only credential gates. The initial config gate ends before opening the plan. `quiesce` 731 writes Stopped, stops owners, holds lifecycle and owner gates, then takes the exclusive writer gate at 762. `stop_and_replace` 1113 captures live evidence, creates and reopens the scoped backup at 1164–1169, then takes config, authority and settings gates at 1208–1212 for full publication. It checks the live endpoint at 1222–1229.
- `stage_full_restore` 976 writes forward config, rollback config, destination token, live ledger and rollback ZIP individually at 1002–1011. It rechecks the forward config at 1020 before `publish_recovery_intent` 928 at 1025. `rollback_artifacts` 1029 checks digests, reopens the ZIP and checks the config/token pairing. The model assumes protected writes preserve their input and the verified rollback pair is compatible. It allows later artifact validation to fail closed.
- `set_restore_phase` 933 writes Rollback at 1238. Generation publication at 1242 precedes grant removal and `apply_with_staged_memory` 1343. Sidecar removal at 1359–1363 precedes fresh inventory at 1364. The ordered file loop skips config, then deletes current-only paths at 1419–1423 via `remove_runtime_file` 103. Token and config follow at 1249–1250. The publication gates end before ledger work at 1317–1327. The stopped guard drops at 1329. Memory-only skips full publication and uses the scoped apply at 1281.
- Forward success sets Verifying, calls `resume` 768, `RealControl::restart` 634, health, retention renewal and finally commit at 1646–1655. Refusal attempts restart at 1673. Failure checks terminal markers at 1702–1705 before re-quiescing for full rollback. `recovery_pending` 807 consults only intent. `recover_with` 1829 reacquires the outer gates and reads intent before outcome.

### Strict checks and harm

- **TypeOK** expects bounded phases, evidence counts, plan variants, owner flags and crash counts. An invalid value could hide a missing transition.
- **ConfirmationBindsPlan** expects the exact reviewed archive, scope and affected paths. An unreviewed removal can destroy newly created state. **Expected violation** under the late-file schedule below.
- **RollbackBeforeMutation** requires a verified pre-image, five protected artifacts and the proper published intent when full mutation starts. An interrupted overwrite could otherwise be irreversible.
- **NoMixedRuntime** requires a complete matching database and config/token generation whenever owners are running or the full recovery fence is absent. Mixed generations could serve inconsistent data or credentials.
- **TerminalOutcomeStable** forbids returning to rollback after publishing Committed. Cleanup errors must never undo an accepted restore.
- **RestartObligationPreserved** requires a stopped running owner to retain an actionable intent or a live restart continuation until restart is requested. Loss strands a stopped bridge. **Expected violation** after coordinator loss.
- **ScopeIsolation** keeps conversation, token, config, generation and full recovery markers unchanged for memory-only restore. Crossing scope could erase unrelated data or invalidate credentials.

### Counterexamples to inspect

1. **Rollback restart** — Start running, accept full restore, fail health, validate rollback, stop again and replace. Under the config gate, `finish_recovery` 953–965 publishes RolledBack intent at 957, writes outcome at 959, removes intent at 960, tries `clear_finished_recovery` 939 at 961 and attempts migration at 964. Cleanup removes five files individually and outcome last at 949. The caller finishes this bookkeeping at 1715 **before** resume and restart at 1717–1718. Crash after UnlinkIntent. Outcome-only recovery at 1838–1843 cleans and migrates, then returns without requesting restart. Crash after CleanOutcome and neither marker remains. Terminal intent still present takes 1847–1853, which does request restart for RolledBack after finishing cleanup. Nonterminal recovery repeats the vulnerable order at 1865–1867. A second crash can interrupt either retry. Earlier witnesses include loss after StopOwners before intent and memory-only loss without full markers. A running desired state alone does not prove the restart call happened. External startup compensation remains unverified.
2. **Changed removal set** — A first JSON state write after confirmation and before the stopped gate can add a destination-only path. See `her/src/conversation_state.rs` `write_console_document` 2080–2084 and `her/src/backup.rs` `runtime_inventory` 1833–1852. Assume a state-including plan with that path absent from both reviewed inventories. LateState precedes quiescence, so rollback can capture it. Forward apply enumerates again and RemoveExtra deletes it without comparing the new removal set to the confirmation. This is a conditional schedule, not evidence of a production occurrence.

### Bounds

One queued or direct request, full and memory-only as separate initial cases, one late path, one endpoint drift case, two database objects, paired config and token generations, initially running or absent owners, one possible health failure and up to two process losses. The six intent values are absence plus the five Rust phases at 813–819. Outcome survives separately. Each stage or cleanup count change represents one file call. The model projects identical sidecar calls onto one removal and assumes no uncheckpointed data loss. It omits unrelated successful calls and treats successful restart as admitting owners immediately. Audit fields remember evidence for assertions. Recovery restores the optional path from the saved ZIP inventory. No competing restore or update enters the operation gate.

## BackupSnapshotPublication

### Code and order

The following anchors are in `her/src/backup.rs`.

- `Scratch::new` 888 creates the directory at 899 before acquiring its lock at 906–909. `scratch_is_idle` 920 probes a lock or accepts a missing one. `sweep_stale_scratch_in` 988 checks at 1014 and invokes `remove_plain_dir_all` 940 at 1017. The destination lock does not cover staging.
- `create_snapshot` 1976 samples history, calls `runtime_inventory` 1781 and checks pending social markers before memory at 1994–2038. It checks clear epochs again at 2063, snapshots settings, then compares persona presence, evolution presence, actual library bytes and late creation at 2077–2143. `finish_archive` 2174 syncs the ZIP. `verify_file_inner` 2262 delegates to payload verification. `verify_payload_with_limits` 2341 checks manifest scope, names, byte bounds, hashes, database integrity and applicable approval receipts at 2348–2536. A verification action represents the return of this call.
- `snapshot_memory_database` 1502 chooses online backup for ordinary live journals and allows two attempts. `copy_verified_memory` 1552 uses `stage_verified_sqlite` 1580. Each selected main or WAL file is hashed, copied with a digest and hashed again before the file-set comparison at 1623–1625. `online_snapshot` 1631 steps SQLite to completion or fails. The private copy can rebuild its own index. `create_memory_snapshot_with` 1149 verifies the migration copy and candidate before acquiring the destination gate. `publish_memory` 1230 guards the incarnation through the hard link. See `her/src/memory.rs` `sqlite_files` 376–419 and `InitialStoreIdentity` methods `inspect` 1133, `checked_reader` 1151, `verify_backup_copy` 1171 and `backup_publication_guard` 1187.
- `DestinationLock::acquire` 545 keeps a persistent OS lock through publication and pruning or initial pinning. `publish` 612 creates a collision-free target at 622, copies at 639–648, syncs at 649 and attempts removal on error at 652–654. A visible partial name is possible. Listing verifies before labeling a file verified at 835–844. `prune` 847 excludes latest, rejects unsafe pin metadata and skips active pins. `create_pre_restore_scoped` 1327 selects rollback scope. Lines 2155–2171 pin that archive without pruning. `protect_pre_restore` 1351 renews the pin under the same gate. `prune_memory` 1218 cannot evict at this bound of three old copies because the count limit is fourteen at 1094. `restore_test` 1259 locks, selects, verifies and compares the restored fingerprint at 1266–1304. Its readback and later pin renewal are caller boundaries.

### Strict checks and harm

- **TypeOK** constrains both worker positions, generations, observations and archive states. Bad bookkeeping can conceal a race.
- **VerifiedBeforePublication** requires candidate verification before even creating a destination name or link for either worker. Unverified bytes could be mistaken for a recovery copy. A partial destination is never counted as a synced recovery copy.
- **CoherentSourceSet** checks history samples, pending markers, library and evolution inventory, receipts and migration identity. A mismatched archive could cross a clear or lose an approval.
- **NoUnverifiedOfflineCopy** requires matching before, copy and after digests and a verified source set through the final inspection. A missed WAL change can omit recent data. **Expected violation** for a tagged migration under the schedule below.
- **RetentionPreservesRecovery** protects the pinned copy, requires a synced verified successor before deleting old files and checks publication lock ownership. Failed pruning could remove the only required recovery point.
- **LiveScratchProtected** forbids cleanup removing a locked working directory. A live backup could lose its staging files. **Expected violation** where open files can be unlinked.

### Bounds and counterexamples

Use two workers from independent runtimes sharing a configured destination for the parallel case. The peer runs a successful memory-only pre-restore backup. Other cases isolate source changes, invalid receipts, cancellation, verification failure, sync failure and pruning failure. Three existing verified archives include one active pin and two expired files. The peer target is new and outside the expired set. The models assume distinct new names, successful OS exclusion, no digest collisions and faithful SQLite backup completion. One library change, one clear, two main generations and one WAL change bound drift. An absent library or evolution store can first appear. These samples do not impose a global point-in-time transaction across stores.

- **Scratch race** — CreateDir, Probe, LockDir, Sweep. A missing lock returns idle at 935. The worker acquires its lock before removal starts. No second idle check precedes recursive removal. This witness depends on unlink semantics. No Windows deletion behavior is assumed universally.
- **Late WAL bytes** — In the tagged migration case, run PostWal, ChangeWal, CheckFiles, then finish, verify, guard and Link. Compare the copied WAL digest with the generation at the final file-set inspection. The Rust file set records paths and journal presence, so unchanged paths pass. The tagged guard compares incarnation. This can violate the strict freshness check even though the earlier private image verified correctly. The final WAL sample is an observer for the assertion, never an added Rust guard. The model does not assert database corruption or require writes after staging to appear in the archive.

## RestoreRetainedEvidence

### Code and order

- `her/src/turn_ledger.rs` — `snapshot_live_from_conn` 2043 collects operational rows, counters and preparation charges. `snapshot_live_validated` 2131 and `snapshot_retaining_access` 2139 select validated inputs. `restore_live_snapshot` 2278 performs preparation repair, ledger deletion, destination reinsertion and sequence repair in one immediate transaction at 2355–2532.
- `her/src/harness/store/preparation.rs` — `snapshot` 76 reads optional receipt fields. `restore` 109 invalidates extraction before the empty-input return, then replaces rows by primary key. `her/src/harness/store/extraction.rs` — `invalidate` 394–402 deletes the entire selected extraction row.
- `her/src/harness/store/verbatim/restore.rs` — `check_retained_projection` 46 checks clear boundaries. `Boundary::capture` 135 takes maximum projection and SQL floors and obtains prior receipts. `Boundary::merge` 176 uses a second immediate transaction through 244. `merge_digest_denials` 76 unions exclusions and cleared replies and takes maximum original cutoffs.
- `her/src/restore.rs` — `prior_history` 1068 extracts verified rollback history. `stop_and_replace` 1113 rechecks excluded state at 1156–1163 and captures history only on forward full restore. `apply_with_staged_memory` 1343 selects staged memory and settings at 1369–1396. The ledger, forward history merge and reconciliation run in that order at 1317–1327. Memory-only reads fingerprints at 1142–1147 and stages their union at 1252–1288 via `her/src/memory/legacy_impressions.rs` `write_ambiguities_on_conn` 236 and `merge_ambiguity_fingerprints_in_file` 262.
- `her/src/console_auth/storage.rs` — `scrub_auth_snapshot` 1288 deletes v3 browser sessions and operational auth rows. `archive_credentials` 1272 rejects surviving rows and reports password presence. `her/src/settings/store.rs` — `endpoint_value_is_scrubbed` 1751, `scrub_endpoint_in_tx` 3732 and `scrub_restored_settings_db` 3996 remove recognized endpoint leaks from the private restore copy.

### Strict checks and harm

- **TypeOK** constrains both session keys, charge tuples, floors and auth flags. Invalid evidence could make a merge appear safe.
- **LiveLedgerPreserved** requires the destination ledger after forward or rollback repair and untouched conversation data on memory-only restore. Losing held events or reported outcomes could replay work.
- **NoDoubleCharge** requires one charge per attempt, live values on conflict and the complete applicable identity set. Duplicates inflate usage and missing receipts evade limits.
- **NoStaleCandidate** requires empty pending and candidate rows immediately after ledger repair, even without live charges. Old drafts could otherwise be adopted against different history.
- **LearningDenialsSurvive** checks retained and archived exclusions, cleared replies, original cutoffs, history high-water marks, clear refusal and memory-only ambiguity union. Losing these barriers could relearn excluded material.
- **NoCredentialRevival** forbids a retired password, operational session or recognized endpoint leak in installed settings. Old access could return. **Expected violation** for a previously reset administrator password.

### Bounds and counterexample

Two session keys, two attempt IDs, matching, conflicting, disjoint and empty live charges, state included or excluded, a late clear, missing archive history, memory-only and one rollback. The model uses initialized destination tables, representative turn, hold, report and sequence evidence below pruning limits, one representative numeric floor and keyed denial sets. The prior image supplies rollback data. Writers stay stopped until repair completes. Rollback reuses the saved ledger and the original history image without a second forward merge. Memory-only leaves existing conversation candidates untouched because no conversation database was replaced.

**Password reset** — Take a valid v3 archive before `her/src/console_auth/storage.rs` `reset_administrator_password` 250–276 removes the destination password. The archive scrub retains the password setting. `her/src/restore.rs` `Prepared::open_internal` 176–185 explicitly warns about restoring it. SettingsFile installs the staged settings with that password. This is a conflict between the requested strict rule and announced full-restore behavior. It does not imply that browser sessions also return.

## Outside this skill

Access eligibility, epoch authorization, revocation and clear/reset policy belong to the access-reset skill. Persona approval semantics, memory migration internals, conversation replay, supervisor liveness, archive parser correctness, filesystem durability under power loss and cryptographic implementation are outside these models. The transaction model checks ordering. The evidence model checks committed transformations. Neither proves what a separate startup path will do.

## Scratch mutations

Apply one literal `find` -> `replace` substitution to a fresh scratch copy. Check only the named property and TypeOK for each experiment. The unmodified counterexamples above exercise the other strict checks. Keep generated evidence outside the checkout.

### BackupSnapshotPublication

- **TypeOK** `pc = "start"` -> `pc = "unknown"`
- **VerifiedBeforePublication** `Reject == Go("verify", "abort")` -> `Reject == Go("verify", "wait")`
- **CoherentSourceSet** `IF ok THEN "compareEvo" ELSE "abort"` -> `"compareEvo"`
- **RetentionPreservesRecovery** `a # "pinned"` -> `a \in Old`

### RestoreTransactionRecovery

- **TypeOK** `/\ crashes = 0` -> `/\ crashes = 3`
- **RollbackBeforeMutation** `IF d.parts = 4 THEN "check" ELSE "stage"` -> `IF d.parts = 3 THEN "check" ELSE "stage"`
- **NoMixedRuntime** `!.conversation = Target` -> `!.conversation = 0`
- **TerminalOutcomeStable** `ELSE IF d.phase \in Terminal THEN "retry" ELSE "artifacts"` -> `ELSE IF d.phase = "RolledBack" THEN "retry" ELSE "artifacts"`
- **ScopeIsolation** `!.memory = Target` -> `!.memory = Target, !.token = Target`

### RestoreRetainedEvidence

- **TypeOK** `marks |-> {}` -> `marks |-> {3}`
- **LiveLedgerPreserved** `!.ledger = stash.ledger` -> `!.ledger = EmptyLedger`
- **NoDoubleCharge** `!.rows = KeepArchive \cup stash.rows` -> `!.rows = db.rows \cup stash.rows`
- **NoStaleCandidate** `!.pending = {},` -> `!.pending = db.pending,`
- **LearningDenialsSurvive** `!.through = MaxOf(@, Original.through)` -> `!.through = @`
