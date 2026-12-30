---
name: verify-runtime-isolation-tla
description: "Model-check HER runtime root confinement, atomic guarded file publication, lock hierarchy, resident ownership, and process-tree containment with TLA+."
---

# Verify HER runtime isolation

Sync commit: 623923d6

Use the model matching the boundary that changed. Run /statechart by model name with its matching TLA+, configuration and view in `model/`. Start with the unmodified configuration. All five use TLC 2.19 safety checks with deadlock checking and explicit terminal stuttering. No fairness or eventual progress claim is implied.

Measured baseline at `623923d6` (WSL TLC 2.19, `CHECK_DEADLOCK TRUE`, all 5 models deadlock-free with 0 unfired `Next` actions; 17/17 isolated holding-invariant mutations caught, 0 missed):

| Model | Strict gen / dist / depth | Full `TypeOK` gen / dist / depth | `NoDeadlock` | `Next` coverage (excl. `Init`) | Holding | Broken (shortest steps) | Mutations |
| --- | --- | --- | --- | --- | --- | --- | --- |
| `RuntimeConfinement` | 261 / 227 / 6 | 10,845 / 3,994 / 19 | pass | 23/23 non-`Done` + `Done` (855) | `TypeOK`, `DevelopmentIsolation`, `NoDeadlock` | `CanonicalAgreement` (5), `SelectedRootOnly` (8), `ProtectedLayout` (8), `NoRedirectedAncestor` (17) | 2/2 caught |
| `GuardedFilePublication` | 2,627 / 1,016 / 11 | 11,803 / 3,768 / 24 | pass | 15/15 non-`Done` + `Done` (485) | `TypeOK`, `UncertainCommitPreserved`, `NoDeadlock` | `WholePublication` (10), `SameObject` (10), `PrivateBeforeExposure` (10), `ExclusiveCreation` (11) | 2/2 caught |
| `RuntimeLockHierarchy` | 2,405 / 826 / 16 | 2,405 / 826 / 16 | pass | 5/5 non-`Done` + `Done` (32) | 7/7 hold | none | 6/6 caught |
| `ResidentOwnership` | 561 / 339 / 5 | 5,142 / 2,520 / 19 | pass | 15/15 non-`Done` + `Done` (996) | `TypeOK`, `SingleResident`, `SingleMessageSource`, `IdentityBoundStop`, `UnknownIsNotAbsent`, `NoDeadlock` | `QuiescenceIsReal` (4) | 5/5 caught |
| `ProcessTreeContainment` | 10 / 10 / 3 | 1,579 / 847 / 17 | pass | 30/30 non-`Done` + `Done` (96) | `TypeOK`, `ContainedBeforeExecution`, `NoDeadlock` | `NoInheritedControlHandles` (2), `VerifiedReaping` (7), `TimeoutIsNotSuccess` (10), `RootExitInsufficient` (11) | 2/2 caught |

Keep all invariants in the shipped configurations. A break describes an allowed schedule under the stated environment, not evidence that it occurred on a host. To investigate a masked finding, check the named invariant separately in a disposable copy. Run native checks on disposable fixtures before drawing platform conclusions.

Each step is a call, gate scope boundary, observation or environment event. Helpers with several internal calls project the stated observation. Repeated checks, work that leaves modeled state unchanged and elapsed time between polls can stutter. Source numbers below are one-based lines in the synced files. Recheck these spans when updating a model.

## RuntimeConfinement

Two root identities, three components (area, parent, leaf), four entry kinds, one namespace change. Root 0 is external and 1 is installed. An installed spelling and an external alias can identify the same root. A valid release image may access either. Start with an absolute, uniquely parsed root and an otherwise viable runtime. Invalid relative components take the refusal branch. A missing write parent can be created. A missing write leaf can retain its lexical spelling. Reads distinguish ordinary opens from protected no-follow opens and post-read checks. Deletion uses a name. Write checks surround staging and precede a separate sibling rename.

| Invariant | Expected | Property and harm |
| --- | --- | --- |
| TypeOK | Hold | Roots, observation sentinels, component kinds, index and phases stay in range so an impossible path cannot hide a bad access. |
| SelectedRootOnly | Break | Every successful open, directory creation, unlink and publication must stay under the selected identity. A late redirect can affect another installation even when a later check fails. |
| CanonicalAgreement | Break | The accepted canonical root must equal the one initially authorized. Otherwise a valid release can silently select different data. |
| NoRedirectedAncestor | Break | A redirected parent must block publication. A successful rename through a changed parent defeats the namespace check. |
| DevelopmentIsolation | Hold | A development image must never acquire the installed root, including through an alias. That protects live state at startup. |
| ProtectedLayout | Break | Local backups must avoid releases, dependencies and runtime. External writable data must stay out of the installation so it cannot replace protected files. |

**Witnesses.** For canonical disagreement, change an ancestor above an external root between the parsed check and canonicalization with a release image. Both policy checks can pass. For cross-root access, change a parent after the final resolution and before ordinary read, unlink or sibling creation. For protected layout, let that sibling creation reach an installed directory. For redirected publication, change the parent after the callback to a link that still resolves to the original directory containing the sibling (`same`). The leaf check and rename can succeed before the post-check refuses. A redirect elsewhere does not carry the sibling with it.

**Source map**

- `her/src/install_root.rs` — `select` 15, `backup_destination` 78, `check_resolved_backup_destination` 94, `refuse_backup_destination` 109, `protects` 142, `require_release_image` 171, `check_development` 183, `check_runtime` 191 and 211.
- `her/src/runtime.rs` — `from_process_args_with_environment` 315, `isolated_with_recovery` 411 (parsed check 415, canonicalize 426, recheck 429), `resolve_path_checked` 655, `resolve_read_path_once` 672, `read_bytes_once` 696, `revalidate_atomic_target` 1420, `remove_file` 1429, `read_protected_data_file` 1442, `validated_components` 1893, `resolve_contained_path_inner` 1969 (walk 1995, canonical prefix 2055, root recheck 2063).
- `her/src/guarded_file.rs` — `check_target` 235, `ensure_plain_directory` 629, `open_no_follow_regular` 679. `her/src/guarded_fs.rs` — `read_protected_file_with_recheck` 516. `her/src/subprocess.rs` — `external_path` 6 converts external spellings only.

The namespace change is an environmental assumption beyond normal trusted-root operation. The backup branch covers resolvable local names. Network and unavailable destinations can remain editable at lines 100–105. Validation of settings grants no I/O capability. Check actual Windows prefix, device, case, reparse, missing-leaf and traversal behavior in path tests. File contents and permissions belong to GuardedFilePublication.

## GuardedFilePublication

Two writers, one reader and one destination initially absent or old. Writer 1 stages protected bytes. Writer 2 either stages a second sibling for Linux create-only publication or moves a complete source through the Windows or Unix runtime helper. These are competing generic calls on one name, without a domain lock. The reader samples the visible object once. The model separates exclusive open, copy, file sync, close, rechecks, rename, publication flag, parent sync and final verification. A writer crash can interrupt copy, sync or either side of rename. A crash stops the writer without running its destructor. A separate Unix hardening case starts with a pinned handle, allows link count 1 to become 0 or 2 before or after metadata inspection, and admits permission failure.

| Invariant | Expected | Property and harm |
| --- | --- | --- |
| TypeOK | Hold | Writer phases, object tokens, ACL results and link counts must be valid so impossible files cannot pass as committed. |
| WholePublication | Break | Only absence or complete old or intended new bytes may be visible. An empty substitute can corrupt a reader's state. |
| ExclusiveCreation | Break | A create-only move must preserve a destination won by a competing writer. Otherwise completed work is lost. |
| PrivateBeforeExposure | Break | The protected sibling needs private permissions from creation and the object published under the protected name must also be private. A public substitute exposes the destination. |
| SameObject | Break | Mode changes and publication must use the admitted object. A name can select a different object after close. |
| UncertainCommitPreserved | Hold | A successful rename must never return to staging or authorize destructive cleanup on sync or verification failure. Losing that evidence prevents recovery. |

**Witnesses.** With `unixMove`, let writer 2 see absence, writer 1 replace, then writer 2 rename. Ordinary non-Windows rename can replace the winner. Linux `rename_new` uses no-replace and the Windows handle move disables replacement. Separately, allow one namespace change of writer 1's closed sibling to another empty regular file. A type check accepts it. The private variant breaks whole contents and object identity. The public variant also breaks the protected-name requirement. This does not imply that the original protected bytes lose their creation permissions. Handle-based hardening continues to address the pinned object.

**Source map**

- `her/src/guarded_file.rs` — `open_gate` 101, `stage` 279, `stage_once` 309, `stage_using` 318 (copy 342, sync 346, close 349), `publish_new_once` 360, `commit_with_status` 389, `replace_checked` 399, `sync_parent` 429, `Staged::drop` 436, `write_atomic` 444, `sync_directory` 450, `rename_new` 467/491/519/547, `replace` 552/568.
- `her/src/guarded_fs.rs` — `create_protected_file` 112/857, `stage_protected_file` 130, `ensure_entry_private` 212/610/910, test wrapper `restrict_handle` 230, `verify_handle_trustees` 299, `harden_directory_tree` 371, `remove_protected_file_with` 533, `apply_handle_mode` 598. Unix creates with mode 0600. Windows supplies a protected descriptor at creation.
- `her/src/runtime.rs` — `write_atomic_from` 1172, `validate_atomic_temp` 1201, `write_data_once_with` 1304, `stage_data_once_with` 1338, `stage_atomic_from` 1371, `rename_file_once` 1461 (absence 1484, move 1492), `rename_no_replace` 2225/2272.

Assume same-volume atomic rename and intact successful copies. Unsupported exclusive publication refuses. A parent sync error follows a visible rename. The ordinary commit wrapper can flatten the error, while the status API preserves the distinction. Uncertainty here covers generic cleanup and replay only. Windows directory sync is a no-op and the fallback lacks write-through. Power-loss persistence, recursive tree traversal, complete ACL evaluation, caller retries and payload meaning require separate checks.

## RuntimeLockHierarchy

Three cooperating processes execute one of five acquisition plans selected in Init. Each plan uses at most five gate classes. Shared requests end in S. Each position denotes the next request. A blocking edge exists when a caller can wait on an incompatible holder. This includes bounded waits even if a timeout eventually breaks them. Try-only contention returns or drops prepared guards. Model one outer restart and one injected failure, with ordinary contention refusals still possible. Scope exit projects the drop of the call's retained guards.

| Invariant | Expected | Property and harm |
| --- | --- | --- |
| TypeOK | Hold | Positions, held gate sets and failure and retry owners must be valid so no wait disappears under a malformed identifier. |
| AcyclicBlocking | Hold | No one-, two- or three-process blocking cycle may freeze the participants. |
| NoUpgradeDeadlock | Hold | A shared holder cannot wait for its own exclusive upgrade and prevent its own release. |
| NoWaitUnderAuthority | Hold | Feedback must try authority once and preview must try social once. Both must release their outer guards before sleeping so revocation is not stalled. |
| ExclusiveRestoreIsolation | Hold | An exclusive restore writer must exclude every shared persistent writer to prevent a mixed snapshot or store. |
| ReleaseOnFailure | Hold | A failed or returned call must leave no held gate that could block later service. |

**Plans and source map**

- **restore** projects update, restore, credential, stopped task hold and exclusive writers against a shared access lease and an independent shared writer. `her/src/restore.rs` — `operation_gate` 386, `access_lease` 463, `writer_gate_shared_within` 483, `writer_gate_exclusive` 509, `quiesce` 731 (hold 752, writers 762), `stop_and_replace` 1113, `execute_with` 1570. `her/src/console_auth.rs` — `credential_mutation_gate` 93.
- **settings** starts at the writer gate, then social, authority and store, including an independent store holder. Restore lines 1209–1212 and `her/src/settings/store.rs` — `restore_gate` 590, `store_gate` 845, `open_store_for_write` 2500, `write_store` 2965 (authority 2984, store 2991). These paths allow a bounded store wait under authority. `her/src/runtime.rs` — `open_file_lock` 1071, `try_authority_gate` 1139, `authority_gate` 1148, `write_social_once` 1228.
- **release** projects automatic claim, approval under a shared turn and ordinary approval. The reverse update probe never queues. `her/src/release.rs` — `restore_gate` 528, `release_check_gate` 535, `approve_with_release_check` 611, `turn_guard` 671, `apply_approval_with` 707 (exclusive turn try 747, check 763).
- **interaction** projects access repair, credentialed preview and an interaction/social holder. `her/src/config_tx.rs` — `commit_access_setting_change` 864. `her/src/closed_agent.rs` — `lock_until` 22, `try_lock` 38. `her/src/conversation_state.rs` — `read_preview` 1546, `acquire_after` 2119, `acquire_raw_after` 2131 (drop 2141, sleep 2152), `acquire_config_gate` 2279.
- **feedback** projects two appends and an authority holder. `her/src/feedback.rs` — `acquire` 36, `retry_feedback` 58, `append` 152. `her/src/console_feedback.rs` lines 83–96 try authority inside the callback. `her/src/runtime.rs` — `write_feedback_once` 1255.

These are separate initial configurations in one module. The stopped hold projects a successful quiescence call. The feedback mutex is process-local and uncontended here. No claim covers arbitrary combinations across plans, SQLite data semantics, scheduler fairness or wall-clock budgets.

## ResidentOwnership

Two process instances with distinct start generations, two PID values and two runtime roots. Process 2 can reuse PID 1 only after process 1 exits. Each trace selects live, console or supervisor and one role gate per root. Live instances contend for one shared endpoint and the same conversation key across roots. Acquisition, marker publication, source admission, exit, free/held probe, marker read, verification, pin, comparison, signal, gate observation and return are distinct. An exit can leave a stale marker. Exit after taking a gate also represents release after failed admission.

| Invariant | Expected | Property and harm |
| --- | --- | --- |
| TypeOK | Hold | Gate phases, generations, probe results and signal targets stay in range so invalid identities cannot masquerade as owners. |
| SingleResident | Hold | At most one instance can hold a role in one runtime, preventing duplicate resident execution even before marker publication. |
| SingleMessageSource | Hold | Conflicting live instances cannot both consume the same endpoint and conversation, preventing duplicate delivery across roots. |
| IdentityBoundStop | Hold | A signal must target the pinned, verified generation. Reused PIDs must not cause unrelated termination. |
| UnknownIsNotAbsent | Hold | An unreadable stop observation must refuse authorization. Treating uncertainty as absence would permit a competing owner. |
| QuiescenceIsReal | Break | The requested role gate must be free when stop returns. Otherwise a replacement can start beneath an active resident. |

**Witness.** In a single-role supervisor stop, probe free, let a supervisor take that gate, then return from retirement with an empty owner list. The same gap can follow an observed release. The supervisor can start outside the installed handover path and takes its own gate directly. Live and console admission instead retain the lifecycle lock across startup. This prediction concerns the stop helper's return contract. A maintenance guard that actually acquires and retains every owner gate has stronger exclusion.

**Source map**

- `her/src/lifecycle.rs` — `acquire_message_source` 139, `source_transition` 159, `source_gate::acquire` 205/256, `acquire_quiescent` 423, `OwnerGate::acquire` 522 (lock 536, marker 550, drop on failure 551), `probe_with` 581, `verify_owner_validated` 815, `collect_verified_owners_validated` 1008, `retire_verified_owners` 1064, `stop_verified_owners_transaction` 1116, `stop_verified_owners_with_pids` 1127. The desired gate drops at 1149 before task drain and is reacquired at 1151.
- `her/src/process_identity.rs` — `same_identity` 75, `matches::compare` 111 (dependency matching only), `check_identity` 461, `kill_verified` 482/574/1157. Linux pins a pidfd before comparing, Windows a process handle.
- `her/src/live_bridge.rs` — `acquire_single_instance_outcome` 1375, `publish_live_heartbeat` 1482, `run` 1657 (lifecycle 1666, owner 1675, source 1710). `her/src/entry.rs` lines 315–344 cover console admission. `her/src/supervisor.rs` — `run_cli` 802, owner acquisition 829. `her/src/release.rs` — `before_supervisor_start_for` 1472.

Assume stable gate files, reliable OS exclusion, matching role and release images on the success branch and distinct start stamps. Begin stop at the second stopped-revision check after task drain. Unreadable probes include inconclusive final waits after the budget. Heartbeats and marker age confer no authority. Desired-state selection, handover policy, cross-role batches and descendants are separate concerns.

## ProcessTreeContainment

One controlling parent, one root, one possible descendant, one group-number reuse and one fallback. The platform choice in Init selects separate Windows and Unix paths. Windows starts suspended, assigns a kill-on-close job and resumes. It snapshots wait handles before termination. Job accounting can reach zero while a pinned child is still draining. Unix creates a process group at spawn, signals the group, requests direct termination of an unreaped root, then requires a reaped root and empty group. A process may exit between observations. Expiry represents an exhausted grace interval. A new fallback can establish new evidence.

| Invariant | Expected | Property and harm |
| --- | --- | --- |
| TypeOK | Hold | Platform, control phases, child status and witness flags must be valid so bad cleanup states cannot look complete. |
| ContainedBeforeExecution | Hold | The root may execute only after job assignment or successful group creation, preventing work before containment. |
| RootExitInsufficient | Break | Completion requires a reaped root and no surviving descendant. A surviving worker can continue during maintenance. |
| VerifiedReaping | Break | A cleanup signal must never target an unrelated group that reused the recorded number. |
| TimeoutIsNotSuccess | Break | Cleanup success requires conclusive evidence, including after a timeout. Otherwise maintenance may proceed with an unconfirmed tree. |
| NoInheritedControlHandles | Break | A child must never inherit an unrelated control pipe that could delay EOF or cleanup. |

**Witnesses.** On Windows, let job cleanup time out with a descendant outstanding, close the job and observe the exited root before the descendant signals. The fallback can return success without confirming the job. This is the return of `force_close`, not a successful first wait. A failed inheritance-clear call can also leave an incoming inheritable pipe at spawn if the platform passes it on. On Unix, an independent descendant can leave the group before cleanup. Alternatively reap an exited leader, allow its empty group number to be reused and signal the stored numeric group. The reuse case assumes the OS permits a new group with that number and the signal succeeds.

**Source map**

- `her/src/process_tree.rs` — `spawn_with_deadline` 55/417/846, `terminate_and_reap` 71/549/980, `force_close` 75/663/1002, `process_group_alive` 104/150/774. Windows `wait_stopped_until` 181, `process_handles` 311, `wait_empty_until` 329, assignment 452, resume 466, `terminate_unassigned_child` 598, fallback success 672–673 and 699–700. Unix `signal_and_wait` 912, group signal 917, direct kill 924, liveness check 956.
- `her/src/subprocess.rs` — `prevent_stdio_inheritance` 64 (failure continues at 92–99), `command_without_console` 106. Window flags alone provide no handle isolation.
- `her/src/task_runs.rs` — `has_surviving_groups` 695 skips registered task IDs, `surviving_task_group` 779 delegates PID liveness. `her/src/lifecycle.rs` — `hold_stopped_task_gates` 445 checks surviving groups at 490.

The synchronous ProcessTree wrapper and platform spawn/cleanup methods here are test-only. Production group queries and task-gate callers are context for native checks. Windows group probing returns false and supplies no job evidence. Validate real job accounting, handle inheritance, group membership, zombie/thread scans and task-history admission separately. No bound covers arbitrary descendants, process identity authorization or scheduling policy.

## Scratch mutations

Use a clean disposable copy per row. Replace the literal substring on one line once, leave the named invariant intact and check it independently. The bold label names the expected violation. The unmodified break cases are exercised by the witness schedules above. In particular a self-upgrade can also trigger the cycle check. Discard each copy after recording the first failing step.

### RuntimeConfinement

- **TypeOK** `index = 1 /\ admitted = FALSE` -> `index = 4 /\ admitted = FALSE`
- **DevelopmentIsolation** `admitted' = Allowed(root)` -> `admitted' = TRUE`

### GuardedFilePublication

- **TypeOK** `links = 1 /\ acl = IF` -> `links = 3 /\ acl = IF`
- **UncertainCommitPreserved** `UNCHANGED removed` -> `removed' = removed \cup {i}`

### RuntimeLockHierarchy

- **TypeOK** `pos = <<1,1,1>>` -> `pos = <<7,1,1>>`
- **AcyclicBlocking** `<<"store">>` -> `<<"store","authority">>`
- **NoUpgradeDeadlock** `<<"writersS">>` -> `<<"writersS","writers">>`
- **NoWaitUnderAuthority** `held' = [held EXCEPT ![p] = {}]  \* before sleep` -> `held' = held`
- **ExclusiveRestoreIsolation** `Free(p)  \* acquire` -> `(Free(p) \/ Want(p) = "writers")`
- **ReleaseOnFailure** `held' = [held EXCEPT ![p] = {}]  \* unwind` -> `held' = held`

### ResidentOwnership

- **TypeOK** `marker = <<0,0>>` -> `marker = <<3,0>>`
- **SingleResident** `Owners(Root(i)) = {}` -> `TRUE`
- **SingleMessageSource** `life[3-i] # "active"` -> `TRUE`
- **IdentityBoundStop** `IF pin # expected THEN` -> `IF FALSE THEN`
- **UnknownIsNotAbsent** `unknown' = TRUE /\ stop' = "refused"` -> `unknown' = TRUE /\ stop' = "return"`

### ProcessTreeContainment

- **TypeOK** `child = "none" /\ bound = FALSE` -> `child = "invalid" /\ bound = FALSE`
- **ContainedBeforeExecution** `bound' = ~Win /\ ran' = ~Win` -> `bound' = ~Win /\ ran' = TRUE`
