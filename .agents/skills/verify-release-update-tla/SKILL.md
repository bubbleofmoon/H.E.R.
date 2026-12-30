---
name: verify-release-update-tla
description: "Model-check HER release signing/publication, install trust, updater handover/rollback, and install-root move/cleanup transactions with TLA+."
---

# Release and installation safety

Sync commit: 623923d6

Use this skill when changing release authorization, signed installation, activation, rollback, migration or disposal. Pick the affected model below and run /statechart by model name. Use its matching module, configuration and view in `model/`. Inspect the action trace against the numbered calls below. For a change spanning contracts, check both sides of the boundary. Never execute release, migration or cleanup operations as part of this verification.

Measured baseline at `623923d6` (WSL TLC 2.19, `CHECK_DEADLOCK TRUE`, all 4 models deadlock-free with 0 unfired `Next` actions; 18/18 isolated holding-invariant mutations caught, 0 missed):

| Model | Strict gen / dist / depth | Full `TypeOK` gen / dist / depth | `NoDeadlock` | `Next` coverage (excl. `Init`) | Holding | Broken (shortest steps) | Mutations |
| --- | --- | --- | --- | --- | --- | --- | --- |
| `ReleasePublication` | 1,739 / 1,005 / 25 | 2,312 / 1,332 / 27 | pass | 21/21 non-`Done` + `Done` (304) | `TypeOK`, `SeparatePublicationAuthority`, `UncertainPublicationStopsDistribution`, `NoDeadlock` | `SourceBinding` (24), `CompleteAssetSet` (24), `ApprovalBinding` (24) | 3/3 caught |
| `ReleaseInstallTrust` | 2,990 / 1,899 / 24 | 5,861 / 3,743 / 41 | pass | 19/19 non-`Done` + `Done` (877) | `TypeOK`, `AuthenticatedCandidate`, `ImmutableInstalledTag`, `AtomicReleaseVisibility`, `NoDeadlock` | `ApprovalStillCurrent` (23), `MonotonicTrust` (37) | 4/4 caught |
| `UpdateHandoverRollback` | 3,001 / 2,354 / 45 | 3,001 / 2,354 / 45 | pass | 25/25 non-`Done` + `Done` (327) | 7/7 hold | none | 6/6 caught |
| `InstallationMoveCleanup` | 1,686 / 1,126 / 22 | 2,259 / 1,443 / 40 | pass | 32/32 non-`Done` + `Done` (310) | `TypeOK`, `OneUseAuthorization`, `VerifiedCopyBeforeRetirement`, `SingleActiveLayout`, `RollbackPreservesOriginals`, `NoDeadlock` | `DeletionRequiresDisposition` (21) | 5/5 caught |

Retain every strict check in the shipped configuration. Check each named property independently in scratch if another counterexample stops exploration.

Each transition represents a call, a guarded decision, a lock span, one persistent effect or an environmental interruption. A control location can stand for a successful prerequisite whose internal work has no modeled side effects. The models omit repeated waiting and equivalent refusal paths. Process interruption retains completed operations. Storage corruption, power-loss reordering, hostile local writers, cryptographic internals, network implementations, scheduler fairness and eventual recovery are outside scope. Trust signature, digest, identity, lock and rename primitives. Read the full valuation in each view, including false flags and empty sets. `Done` stutters on terminal outcomes.

## ReleasePublication

**Boundary and bounds.** One tag, two revisions, two possible draft IDs, two signing generations, dry or real build, one competing draft edit and one possibly lost publication response. A draft may be replaced once. One representative image can change while the other two stay fixed. Zero means absent. Manifest and signature identities refer to the original image tuple and generation. Assume publication by ID can succeed on a modified draft, with immutable assets after success. Installation and feed consumers are outside this model.

**Source anchors**

- `.github/workflows/release-build.yml` — `build` 26, exact checkout 53–70, checks 73–86, build manifest 129, `attest` 150–171. `scripts/ci/verify-release-build.py` — `validate_source` 76, `verify_checks` 134, `write_manifest` 217.
- `scripts/release_pipeline.py` — `build_sums` 53, `verify_manifest` 178, `check_rotation` 223, `verify_go_ahead` 481.
- `scripts/release.ps1` — `Assert-BuildProvenance` 113, `Assert-ReleaseIdentity` 144, `Assert-AssetDigests` 161, `Assert-PublishedRelease` 168, `Invoke-StageAttempt` 249, `Invoke-Approve` 401, `Invoke-ReleaseCheck` 475.

A dry run exits at 316–319. A real stage checks a single three-image statement, signs the sums, checks rotation and rehearses the feed. Draft creation at 365 and the snapshot at 368 precede receipt persistence at 375. Approval at 439–452 records the draft ID, notes hash, commit and sums digest. The model uses the corresponding approved snapshot as comparison evidence. The signed sums bind image hashes. The detached signature is verified separately. Publication requires a separate invocation. An edit can interleave after any draft read. Deleting and recreating a draft changes its ID.

| Invariant | Property and harm |
| --- | --- |
| TypeOK | Keep revision, digest, draft, phase and outcome fields in range so malformed evidence cannot masquerade as verification. |
| SourceBinding | Published images and target must match the checked, attested and approved revision. A mismatch misattributes executable code. |
| CompleteAssetSet | Three images, sums and signature must form one complete release. Missing or mixed bytes can strand installers. |
| ApprovalBinding | The published draft ID, target, notes and artifact evidence must match approval. Drift publishes unreviewed content. |
| SeparatePublicationAuthority | Only an explicit publication request with approval may go public. Staging or review alone must leave the draft private. |
| UncertainPublicationStopsDistribution | The script can report readiness only after verified publication. An ambiguous response must never authorize use of an unchecked release. |

**Expected counterexamples.** At 530–535 the script verifies a snapshot. The separate PATCH at 537 addresses the release ID without conditioning on that snapshot. After `Refresh`, change the draft target revision (shortest `SourceBinding` path, 24 steps) or remove and replace an image from the other revision (25-step alternative), remove the signature for `CompleteAssetSet`, or edit notes for `ApprovalBinding`. Then take `Publish` with server success. Verification at 542 can detect the change only after exposure. A lost reply at 538–540 can also hide success. `useOK` represents the local success report at 550. This check gives no guarantee that remote clients wait for it.

## ReleaseInstallTrust

**Boundary and bounds.** Versions 1 through 3, generations 1 and 2, two installers serialized in either order, one attempt each. Discovery starts with the highest eligible signed release in a feed. The manual display is version 2 with payload 1 and the current generation. The CLI can see version 2 or 3. The same URLs can return different valid signed bytes. The selected release stays fixed. Activation belongs to UpdateHandoverRollback.

**Source anchors**

- `her/src/release.rs` — `required_assets` 104, `signed_list` 120, `check_feed_with_authority` 149, `recover_staging` 233, `install_in_root` 283, `install_with_gate` 298, `approve_with_gates` 635, `apply_approval_with` 707, `poll` 940.
- `her/src/release_signature.rs` — `verify_with_keys` 31, `trust_id` 56, `pinned_keys` 64, `identity` 75. `her/src/release_store.rs` — `write_new` 89, `installation_gate_with_retry` 166, `write_atomic` 205, `sync_directory` 241.
- `her/src/update.rs` — `verify_images` 30, `authority` 66, `recovered_authority` 147, `installed_authority` 219, `floor` 239, `Authority::verify_candidate` 251, `verify_staged` 277, free `verify_candidate` 300.

Root cases sample valid current metadata, recorded fallback, installed-directory scan, lost version 2 with a version 1 fallback, occupied refusal and empty-root bootstrap pins at generation zero. Only the current cases need both actors. Verification classes distinguish wrong tag, invalid signature, missing transition signer, unchanged generation on rotation and two valid payloads. For a changed generation the payload necessarily differs. The restore gate precedes the installation gate. Under both, remove only abandoned owned staging, refuse occupied targets twice, write three digest-checked images then sums and signature, sync staging, rename at 356 and sync the parent at 357. An interruption can leave a private prefix or a complete public directory.

Manual approval is claimed under the release-check gate. The download or installed retry runs after that span. A poll may clear pending approval on error. Step E reacquires restore then release-check and checks settings and pending tag/feed at 875–919. `launched` denotes permission to call the launcher. Assume stable policy, feed URL and current tag. Auto staging instead holds restore then exclusive turn admission, drops turn admission at 844 and retains restore. The model samples manual consent and CLI contention. It excludes scheduling, notices and auto-attempt deduplication.

| Invariant | Property and harm |
| --- | --- |
| TypeOK | Bound authority, actor, file prefix, slot and consent fields so invalid state cannot hide a bad installation. |
| AuthenticatedCandidate | Every published slot must pass signature, signer continuity and selected-tag checks. Otherwise unrelated bytes can become executable. |
| MonotonicTrust | No install may fall below its authority or a previously accepted installation generation. A regression can reintroduce superseded trust. |
| ImmutableInstalledTag | A second installer must never replace an occupied tag. Replacement would invalidate an existing selection or review. |
| AtomicReleaseVisibility | A visible slot must contain all five validated files. A partial tree can break startup or recovery. |
| ApprovalStillCurrent | Handover permission must refer to the displayed signed content. A same-tag change can inherit consent for different code. |

**Expected counterexamples.** For `MonotonicTrust`, keep current at generation 1, install version 2 at generation 2 and then version 3 at generation 1. The strict check tracks the highest generation accepted at directory publication. Rust prefers verified current at 66–73 and checks against that authority at 258–271. Staging alone never raises this floor. This is a difference between the strict historical property and the active-authority contract. For `ApprovalStillCurrent`, approve payload 1, fetch a different valid payload 2 at the same tag and URLs, keep consent through `Poll` and take `HandoverFence`. The release at 93–102 stores names and URLs. Approval at 658–663 carries no digest. An already occupied valid tag can also take the retry at 829–830.

## UpdateHandoverRollback

**Boundary and bounds.** Old, previous and candidate images, current and last-good links, one pending and previous name for the single switch in progress, automatic or manual retirement, at most three counted starts in ten minutes. Old and previous are independently verifiable. Initial last-good may be either or absent. One successful trial can lead to healthy, unhealthy or unknown runtime health. Assume stable installed bytes. Helper publication, gate release, spawn and reacquisition are distinct. Exclude competing helper replacement, owner internals, dependency startup and alert delivery.

**Source anchors**

- `her/src/handover.rs` — `handover` 25, `run_helper` 187, `dispatch` 281, native `current` 365, `wait_old` 381, `start` 481, `healthy` 508, `recover_link` 576, `switch_link` 593, `rollback` 708, `run` 748, `prune` 776.
- `her/src/update.rs` — `verify_rollback` 311, `recovery_helper` 326, `verify_handover` 355, `launch_mode_with_gate` 543, `finish_rollback` 698, `record_start` 787, `mark_healthy` 804, `startup_selection` 840.
- `her/src/release.rs` — `turn_guard` 671, `ledger_idle` 685, `retire_cli` 1259, `handover_with_policy_gate` 1361, `before_supervisor_start_for` 1472.

After trial, seed missing last-good from verified current. The helper holds restore and drains shared turn holders before retirement. Automatic retirement rechecks durable idle at 1314. A failure with observed stops invokes rollback. Each link switch exposes creation at 599, old-name parking at 607, publication at 610 and previous-name removal at 619. The next gated native inspection repairs an absent link from previous or discards a stale previous name, then discards pending. Startup alone can consult the previous last-good at 853–856. It does not repair a missing current link. Crash traces assume a later helper inspection before independent starts.

Count starts under the starts gate, excluding duplicate owners. A failed probe with child exit permits another launch. Unknown health represents timeout or error. On the third start with distinct last-good, a busy restore gate defers to the judging helper. Independent startup requests recovery and waits for requester exit. Rollback rechecks the fallback, attempts a pending alert, stops the failed release if current, switches, starts and finishes the matching alert. A failed alert write need not prevent restoration. Pruning samples one ordinary directory below the newest three, abstracting newer unrelated entries as a rank. No extra selectable release is introduced.

| Invariant | Property and harm |
| --- | --- |
| TypeOK | Keep links, counters, retirement evidence, health and alert status in their domains so recovery cannot rely on impossible observations. |
| SafeRetirement | Require verified owners, candidate verification, exclusive turn admission and automatic idle evidence before retirement. Otherwise work or the wrong process may be cut off. |
| ReachableLastGood | An independently verifiable fallback must survive every rename and crash. Losing it can strand a failed update. |
| CandidateBeforePromotion | Only a successful runtime health check may promote the candidate. A trial alone could bless a broken supervisor. |
| CrashLoopContainment | At the third unsuccessful start, require the recovery path and forbid normal admission or promotion. Otherwise a failing candidate can restart indefinitely. |
| SafePruning | Never remove current, last-good or a pending recovery target. Removing a needed directory leaves dangling links. |

All six checks are expected to hold within these bounds. Containment checks the recovery decision. Restoration can still fail, and no progress guarantee is implied.

## InstallationMoveCleanup

**Boundary and bounds.** Two related entry points share one model. Start before a move, or after a verified cutover with a separate cleanup inventory. Track two layouts, two protected trees represented by one memory artifact and one backup, one legacy task and two file identities per trace. The second identity permits a requested rollback, quarantine resume or deletion. In-process rollback shares the original invocation. Treat access, path, same-volume, process, inventory and task checks as trusted call verdicts. Exclude interactive confirmation, live services, external edits between file checks and removal, and platform-specific filesystem behavior.

**Source anchors**

- `scripts/production-move.ps1` — `Use-GoLedger` 368, `Claim-OwnerGo` 397, `Test-OwnerGoClaim` 431, `Restore-Task` 1038, `Assert-SameManifest` 1157, `Copy-Verified` 1250, `Save-State` 1600, `Get-MovePlan` 1692, `Stop-OldProduction` 2242, `Set-NewConfiguration` 2269, `Register-HerTask` 2317, `Test-NewLiveReady` 2368, `Start-NewProduction` 2382, `Move-NewLayoutAside` 2434, `Start-OldProduction` 2479, `Invoke-Rollback` 2522, `Invoke-Move` 2653, `Invoke-RollbackMode` 2716.
- `scripts/production-cleanup.ps1` — `Use-GoLedger` 532, `Claim-OwnerGo` 558, `Confirm-Owner` 588, `Find-ProtectedArtifacts` 683, `Get-CleanupPlan` 856, `Save-State` 1235, `Assert-MoveMappings` 1266, `Invoke-Quarantine` 1336, `Get-DeletePlan` 1521, `Invoke-Delete` 1612.

The exclusive claim records and flushes identity before deleting through the handle. A retry after that flush sees a spent identity. Confirmation checks age and exact command, including release where required. Each phase save represents replacement of the state file. `OldTasksDisabled`, `Stopping`, `Registering` and `Starting` precede the respective effects. Old production stops before copy. Original data remains in place. Compare each manifest before enabling the new layout. A caught failure enters rollback, while interruption can require a newly authorized run. From registration onward, rollback removes the new task and attempts to stop new owners. It can restore the legacy task even on stop failure but skips explicit old startup in that case.

Cleanup saves planned moves at 1446, preserves unique hashes, moves each tree at 1501 and journals it at 1503. Resume reconciles an unlogged rename at 1364–1393. Completion follows destination checks. Delete repeats planning after confirmation, checks protected hashes per target, removes each tree before journaling it, then rechecks and removes the disabled legacy task. Inspect interrupted states after persistent phases, including after rename or removal before the corresponding save. A second interruption may end with incomplete evidence.

| Invariant | Property and harm |
| --- | --- |
| TypeOK | Keep commands, phase, identities, task states and inventories in range. Invalid bookkeeping can conceal lost data. |
| OneUseAuthorization | A spent identity must never reach another confirmation. Replayed consent could authorize destructive work. |
| VerifiedCopyBeforeRetirement | Retain originals until their copies match and require full verification before new ownership. Otherwise cutover can lose data. |
| SingleActiveLayout | Old and new live owners must never overlap. Dual ownership risks duplicate processing and conflicting writes. |
| RollbackPreservesOriginals | Keep original trees intact through rollback and uniquely locatable through interrupted quarantine. Losing a mapping can orphan the only recoverable copy. |
| DeletionRequiresDisposition | Require recorded physical quarantine, matching preserved hashes, completion and separate deletion authority. In-place deletion bypasses the quarantine recovery window. |

**Expected counterexample.** Choose `external = TRUE`. Quarantine the memory tree and preserve both hashes. The backup's external folder is recorded at 1185–1189 and 1332. Delete checks its eligibility at 1543–1550 and appends it directly at 1588–1591. The second `RemoveTree` at 1639 violates `DeletionRequiresDisposition` because the backup never moved into quarantine. This trace does not imply that hash preservation was skipped.

## Scratch mutations

Use disposable copies only. Apply one literal single-line substitution at a time in the named module. Each row gives `find` -> `replace`. Check the named invariant in isolation with deadlock checking, then discard the copy. A missed failure warrants investigating the model or the trace. The expected counterexamples above exercise the other properties without edits.

### ReleasePublication.tla

- `TypeOK` — `checked = 0 /\ attested = 0` -> `checked = 3 /\ attested = 0`
- `SeparatePublicationAuthority` — `IF permit' THEN "read"` -> `IF TRUE THEN "read"`
- `UncertainPublicationStopsDistribution` — `IF uncertain' THEN "unknown"` -> `IF uncertain' THEN "use"`

### ReleaseInstallTrust.tla

- `TypeOK` — `actor = "cli" /\ tag = 2` -> `actor = "cli" /\ tag = 4`
- `AuthenticatedCandidate` — `IF Valid(proof') /\ gen' >= Base` -> `IF TRUE /\ gen' >= Base`
- `ImmutableInstalledTag` — `TargetExists == Occupied(tag)` -> `TargetExists == FALSE`
- `AtomicReleaseVisibility` — `IF files' = 5` -> `IF files' = 4`

### UpdateHandoverRollback.tla

- `TypeOK` — `health = "unknown" /\ starts = 0` -> `health = "unknown" /\ starts = 4`
- `SafeRetirement` — `IF idle' THEN` -> `IF TRUE THEN`
- `ReachableLastGood` — `prev' = links[Key]` -> `prev' = "none"`
- `CandidateBeforePromotion` — `health' = "healthy" -> "create"` -> `health' # "unhealthy" -> "create"`
- `CrashLoopContainment` — `recovery' = (starts' >= 3)` -> `recovery' = FALSE`
- `SafePruning` — `{"none","previous","old"} \ {links.cur, links.good}` -> `{"none","previous","old"}`

### InstallationMoveCleanup.tla

- `TypeOK` — `spent = {} /\ fresh` -> `spent = {3} /\ fresh`
- `OneUseAuthorization` — `IF fresh THEN "plan"` -> `IF TRUE THEN "plan"`
- `VerifiedCopyBeforeRetirement` — `matched' = copied` -> `matched' = matched`
- `SingleActiveLayout` — `IF newLive THEN "end"` -> `IF FALSE THEN "end"`
- `RollbackPreservesOriginals` — `planned' = TRUE /\ logged` -> `planned' = FALSE /\ logged`
