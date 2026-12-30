---
name: verify-supervisor-deps-tla
description: "Model-check HER supervisor desired-state transitions, Windows startup registration, dependency supervision/upgrades, gateway readiness/healing, and alert delivery claims with TLA+."
---

# Verify supervisor and dependency recovery

Sync commit: 6e2795e2

Use the section matching the changed code. Give /statechart the same-named `.tla`, `.cfg` and `.view.mjs` from `model/`. Start with the strict configuration. Record the violated invariant and replay the shortest trace against the cited calls. A first violation can mask others. Use separate scratch configurations to check each property and a TypeOK-only exploration to measure distinct states, deadlocks and action coverage. Keep all checked-in properties enabled. Record TLC 2.19 results separately, including whether every action fired. Keep evidence and mutations outside the checkout.

Measured baseline at `6e2795e2` (WSL TLC 2.19, `CHECK_DEADLOCK TRUE`, all 8 configs across 6 models deadlock-free with 0 unfired `Next` actions; 20/20 isolated holding-invariant mutations caught, 0 missed):

| Model / Profile | Strict gen / dist / depth | Full `TypeOK` gen / dist / depth | `NoDeadlock` | `Next` coverage (excl. `Init`) | Holding | Broken (shortest steps) | Mutations |
| --- | --- | --- | --- | --- | --- | --- | --- |
| `SupervisorDesiredState` | 141 / 102 / 2 | 5,388 / 2,713 / 12 | pass | 19/19 non-`Done` + `Done` (1,341) | `TypeOK`, `UnknownFreezesMutation`, `MaintenanceRespected`, `RestartConsumedOnce`, `NoDeadlock` | `FreshHeartbeatRequired` (1), `StoppedMeansStopped` (6) | 4/4 caught |
| `WindowsStartupRegistration` | 1,018 / 1,009 / 2 | 3,516 / 2,376 / 6 | pass | 13/13 non-`Done` + `Done` (832) | `TypeOK`, `CorrectAccount`, `ExactRegistration`, `FailedRegistrationStopsLaunch`, `NoDeadlock` | `ScopedRemoval` (1), `InstalledImageOnly` (2) | 4/4 caught |
| `DependencySupervision` | 685 / 456 / 8 | 1,754 / 1,086 / 20 | pass | 16/16 non-`Done` + `Done` (538) | `TypeOK`, `ForeignListenerPreserved`, `HangBoundToInstance`, `ProtectionBeforeLaunch`, `NoDeadlock` | `AbsenceRequiresEvidence` (7), `DurableBackoff` (8) | 4/4 caught |
| `DependencyUpgradeRecovery` | 208 / 168 / 9 | 1,819 / 1,350 / 35 | pass | 43/43 non-`Done` + `Done` (139) | `TypeOK`, `OldPinRecoverable`, `HealthBeforeCompletion`, `NoDeadlock` | `ApprovedCandidateOnly` (8), `NoMixedPaths` (15), `RecoveryBeforeReconciliation` (19) | 3/3 caught |
| `GatewayRecovery` | 48 / 45 / 3 | 10,978 / 3,252 / 13 | pass | 20/20 non-`Done` + `Done` (713) | `TypeOK`, `ConnectionIsNotReadiness`, `CoherentMirror`, `NoDeadlock` | `LoginEpisodeIntegrity` (2), `CompatibleHealing` (4), `CurrentGatewayEvidence` (5) | 3/3 caught |
| `AlertDeliveryClaims` | 15 / 15 / 2 | 3,876 / 2,513 / 15 | pass | 14/14 non-`Done` + `Done` (775) | `TypeOK`, `StaleCompletionIgnored`, `NoDeadlock` | `ConfirmationBeforeNotified` (1), `BudgetIsolation` (4), `OneOutstandingClaim` (6), `CurrentRecipient` (6) | 2/2 caught |
| `AlertDeliveryClaims.AtMostOnce` | 25 / 25 / 5 | 753 / 513 / 15 | pass | 14/14 non-`Done` + `Done` (147) | `TypeOK`, `ConfirmationBeforeNotified`, `StaleCompletionIgnored`, `NoDeadlock` | `BudgetIsolation` (4), `OneOutstandingClaim` (6), `CurrentRecipient` (6) | (shared) |
| `AlertDeliveryClaims.Confirmed` | 9 / 9 / 2 | 3,123 / 2,000 / 15 | pass | 14/14 non-`Done` + `Done` (628) | `TypeOK`, `StaleCompletionIgnored`, `NoDeadlock` | `ConfirmationBeforeNotified` (1), `BudgetIsolation` (4), `OneOutstandingClaim` (6), `CurrentRecipient` (8) | (shared) |

These are finite safety checks. No fairness, eventual recovery, real service, credential, OS or network behavior is proved. A phase names the next call. Independent initial phases select separate scenarios. Terminal `Done` stutters. Treat an unexpected deadlock as a missing transition or a stuck recovery path.

**TypeOK** is expected to hold in every model. It keeps phases, identities, counters, proof flags and outcomes in the declared domains. An impossible value can invent a failure or hide a reachable branch. Source lines below refer to definitions or the indicated call sites at the sync commit.

## SupervisorDesiredState

One supervisor, two ticks, one administrator, revisions 1 and 2 plus zero for no readable predecessor, three desired states and three heartbeat ages. The resident alternatives are free live, verified held live and absent console. The held sample models two stale observations outside stall grace. A separate health call tests age, PID, acquisition time, groups and gateway waiting. Assume a stable verified owner during each health call and nonempty configured groups. OS ownership proof, task record eviction and general job scheduling are outside this model.

- **StoppedMeansStopped** (expected break) forbids a launch after a newer stop. With the console absent, take Observe, Decide, CheckConsole, Probe, Write to stop, then Spawn. The unlocked path can spawn an unwanted child. This trace ends at process creation and makes no claim that the child stays alive.
- **UnknownFreezesMutation** (expected hold) prevents start, stop and replacement on an unreadable record. Acting on a failed read could kill a wanted service.
- **MaintenanceRespected** (expected hold) excludes live starts and manual restart while maintenance is effective. The console remains permitted. Premature recovery could interfere with repairs. Expire represents reaching a supplied deadline. No expiry step represents an indefinite window.
- **FreshHeartbeatRequired** (expected break) requires a current, matching, non-future heartbeat. Health with valid proof and a future timestamp passes the upper age check after a clock rollback. Negative age can mask a stale bridge. Waiting for the gateway is distinct from ready.
- **RestartConsumedOnce** (expected hold) limits one retained request ID to one retirement. Cleanup failure permits redispatch, but the task claim finds the prior run. A repeated retirement would interrupt a healthy replacement.

Covered calls

- `her/src/lifecycle.rs` — effective 1587, DesiredStore::read 1618, write 1633, write_if_revision 1645, writer gate 1670, corrupt rename 1687 and atomic publication 1707. The post-write audit can fail without reversing the write. SetAside exposes the absent-as-running gap to unlocked readers. PublishDesired includes a crash leaving the file absent. check_live_heartbeat 936 and stop_verified_owners_with_pids 1127 check groups and the stop revision respectively.
- `her/src/lifecycle_cli.rs` — run_lifecycle 127, unconditional stop 176, optional expected revision 228–241, guard_stopped 312. Write uses zero as the omission tag for a present predecessor, one for matching, and Reject models the stale expectation of two or any expectation on an unreadable record.
- `her/src/supervisor.rs` — queue_console_restart 62, inspect_restart_request 123, clear_restart_request 130, dispatch_restart 139, restart_console 158, desired_observation 441, console_probe_with 469, kill_verified 625, start_live 663, start_console 710, stop_console 719, watchdog_tick 738, run_cli 802. Live launch holds the desired gate through spawn. Manual replacement holds the watch, social and desired locks through replacement launch. Await and cleanup follow the social and desired lock release. Assume valid confirmation, authority, timing and matching PIDs.
- `her/src/console.rs` 8034–8039 holds the social gate on enqueue. `her/src/tasks.rs` Dispatcher::start 453 calls `her/src/task_runs.rs` claim 565, checking the ID under the store gate at 581–595.
- `her/src/watchdog.rs` — read_heartbeat_for_owner 175, observe_live 241, decide 311, decide_with_stall_grace 429, apply 497. `her/src/health_check.rs` — check 97, check_restore_candidate 101, live_status_with 233, assert_running 419. The heartbeat property concerns the live status field.

## WindowsStartupRegistration

Two accounts, selected and other installation roots, one fixed scheduler name and one current-user Run value. Exercise complete, GUI-only and missing layouts, independent task comparison and interrupted readback. Treat SID resolution, case-normalized Windows paths and Scheduler defaults as inputs. Task alternatives represent semantic equivalence classes, including one SID alias, user or trigger drift, path drift, action and delay changes. Native XML parsing, fixture stores, desktop authorization and UI behavior are outside the bound.

- **CorrectAccount** (expected hold) targets the installing token's account for both principal and trigger, or the current hive for Run. A different account would launch another user's resident.
- **InstalledImageOnly** (expected break) requires verification of both selected release images before publication. Define then Install on a partial layout publishes a task even when the companion CLI is missing. Logon may launch a broken installation.
- **ExactRegistration** (expected hold) accepts only equivalent task readback. Drift in the compared fields could otherwise leave a wrong action or user undetected.
- **FailedRegistrationStopsLaunch** (expected hold) prevents failed required registration from publishing success or opening the desktop. Continuing would leave startup incomplete. Registration-only success also exits before the UI.
- **ScopedRemoval** (expected break) protects another account's task and another installation's entries. Remove on otherRoot deletes by name alone. Install can force replacement and WriteRun can displace another root's value.

Covered calls

- `her/src/scheduled_task.rs` — for_install 20, xml 34, compare 89, task_values_match 111, normalized 357, semantics 431, FileScheduler::check 533 (fixture only), native install 627 and remove 665, current_user 724, install_cli 782, run_cli 805, check_at_start 847. Comparison is independent and the startup check advisory. `her/src/entry.rs` run_entry 206 dispatches both commands at 213–217.
- `her/src/desktop.rs` — prepare_logon 67, run_cli 79, register_logon 447, registry write 540, worker 846, run 1003. `her/src/install_root.rs` require_release_image 171 checks containment in the release tree. The lifecycle CLI gates cited above do not surround the native registration commands.

## DependencySupervision

One pinned relay or voice helper, two identities, a prior interval at the two-minute hang threshold, up to three HTTP failures, one configuration or desired-state change and one restart. Probe results distinguish ready, failed and inconclusive observations, with refusal, timeout and request failure separated. Voice accepts an omitted ready field on an otherwise valid response. A missing required length or invalid response is a request failure. A changed configuration can leave the current pass using its captured settings. A changed desired revision blocks the locked effect. Exclude upgrade publication, ACL implementation, retry jitter and unrelated dependencies.

- **ForeignListenerPreserved** (expected hold) permits retirement only for a matching instance after a definitive locked refusal. A changed holder or unverified identity must survive to avoid stopping another service.
- **AbsenceRequiresEvidence** (expected break) requires an empty listener and conclusive process scan before launch. Take Ensure with no listener, Scan with skipped, Gate with no listener and Spawn successfully. Repeated access denial can skip a matching non-listener and permit a duplicate. A health timeout alone never establishes absence.
- **HangBoundToInstance** (expected hold) requires the refusal history to belong to the killed identity. Adoption resets the old timer and probe count so a replacement gets its own grace interval.
- **DurableBackoff** (expected break) preserves applicable delay even across a crash before checkpoint. A failed Spawn, Fail, Crash, Restore loses the in-memory deadline. A rapid restart can retry immediately. A saved deadline is rebased from observed time.
- **ProtectionBeforeLaunch** (expected hold) requires successful relay protection before spawning. A failed sweep must prevent exposing credential files. Assume no tree substitution after the sweep.

Covered calls

- `her/src/supervisor_dependencies.rs` — remember 182, backoff_ms 196, restore_timers 204, failed 239, healthy 262, matching 410 (skip at 426–435), same_desired 490, prepare 774, inspected 789, holder 813, publish 826, ensure 830, listening 956, check_port 974, classify_probe 996, stage_relay_refusal 1102, stop_hung 1157, reconcile_one 1335, checkpoint 1447, reconcile 1717. The launch gate surrounds the pass. The desired gate covers the final holder check and spawn at 869–952 or retirement at 1172–1229. The later checkpoint publishes changed state at 1532. The restart cut models a failed spawn or retirement before or after that checkpoint.
- `her/src/supervisor_relay.rs` — probe_with 76 requires authorization, inspect_with_guard 300, protect 413, restrict 431, sweep_inner 470. Vanished listed entries can be skipped. `her/src/supervisor_voice.rs` — probe_with 43, validate_health_json 88. `her/src/dependency.rs` on_failure 169 and run_with_retry 218 are separate request retries and do not supply the durable restart timer.

## DependencyUpgradeRecovery

One old and one new version, a SnowLuma feed or local CLI transaction, or the independent voice package installer. One interruption can occur between journal, package, pin, start, judgment and rollback steps. The active transaction owns the installation, turn and launch gates. A prior supervisor pass may have read old configuration and empty process state before the CLI obtained those locks. Assume stable storage, successful unrelated copies, one mutable tree, no third-party pin edits and no unrelated launch. HER release selection and archive parser internals are excluded.

- **ApprovedCandidateOnly** (expected break) requires the selected version and verified package evidence. With Voice selecting an old helper for the new folder, CopyBinary followed by a successful model Digest and Place can publish the wrong executable. The model archive checksum does not verify the helper. SnowLuma approval means the selected archive digest and candidate metadata.
- **OldPinRecoverable** (expected hold) keeps the previous config in every unfinished journal and the prior voice tree under its backup name during the move gap. Losing either could make rollback impossible. A voice interruption after Move can leave the target absent. The backup permits manual recovery and the script has no automatic pin recovery.
- **NoMixedPaths** (expected break) requires program, script and working directory to identify one version. With an old bundled interpreter and no new bundled interpreter, Pin keeps the old program. Removing the previous folder would break startup.
- **HealthBeforeCompletion** (expected hold) requires a verified installation, ready listener and successful shared health check before successful transaction completion. After a crash, require surviving candidate evidence again. Publishing pending or started status does not prove health. Premature success could strand an unhealthy service.
- **RecoveryBeforeReconciliation** (expected break) prevents ordinary launch against an unfinished transaction or stale pin. Snapshot before a CLI upgrade, then Pin, Crash before candidate startup, Race and Ordinary can use the old configuration. The supervisor's earlier idle decision predates the new transaction. A fresh pass observes the block.

Covered calls

- `her/src/dependency_upgrade.rs` — checkpoint 78, save 107, name 114, source 121, discover 182, approve 352, valid 448, stop_selected 466, change_pin 519, ready_and_healthy 566, install_snow 670, transaction_barrier 805 (fixture), transaction 837, rollback 926, recover 1014, apply_pending 1064, run_transaction_and_finish 1157, blocked 1182, finish 1188, execute_cli_upgrade 1671. The CLI checks the digest at 1688 and installation checks again at 709. Local archives omit the feed policy check. The folder rename at 789 precedes the old process stop. Pin updates use the social gate and one atomic config write. Optional auxiliary paths change only if still matching. Rollback passes no expected desired read at 950 and still rejects unreadable state. A relay has no installer in transaction 853–859.
- `her/src/supervisor_dependencies.rs` — pinned_version 95, configuration 508, start 1307, reconcile 1717. Configuration and status reads at 1724–1733 precede the launch gate at 1740 and blocked-name check at 1777.
- `scripts/voice/install-voice-helper.ps1` — Assert-Sha256 37, staging from 60, executable copy 68, archive verification 98, manifest 165 and separate directory moves 169 and 171. The voice path assumes a valid license and omits optional VAD. It never enters the Rust upgrade journal.

## GatewayRecovery

Two connection generations, up to two heartbeat frames and one delayed status result with three-valued online and good fields. Login evidence is separate. The endpoint scenario follows one discovered HTTP change with following enabled by default or explicitly disabled. The episode scenario starts with an outstanding SnowLuma login incident. Exclude inbound message recovery, credential storage internals and native login UI control.

- **ConnectionIsNotReadiness** (expected hold) requires positive login or online evidence in addition to a socket. Treating a connected socket alone as ready would hide an offline account.
- **CurrentGatewayEvidence** (expected break) requires online evidence from this connection and a current published generation. Connect, Poll, Disconnect, Connect, Reply with online true can mark the replacement ready. The health mutex protects updates but carries no request generation.
- **CompatibleHealing** (expected break) requires a SnowLuma selection and endpoint following at publication. Discover and Plan under SnowLuma, Reconfigure to OneBot, then Commit writes the earlier plan. This can overwrite settings for the wrong selection. Gateway kind applies on restart. The witness concerns persisted configuration.
- **CoherentMirror** (expected hold) requires loaded configuration to use authoritative settings. Active SnowLuma mirror drift after load must be reported. A crash after Commit can leave old JSON until Repair. Failed mirror writes log a warning. Silent fallback to stale JSON could reconnect to the wrong gateway.
- **LoginEpisodeIntegrity** (expected break) forbids unknown evidence from clearing an active episode or marking it notified. LoginProbe returning unknown under OneBot followed by Episode does both. An outstanding notice can be lost.

Covered calls

- `her/src/gateway_health.rs` — published_snapshot 69, publish 78, published_status 93, published_status_for 123, note_connected 170, note_disconnected 179, note_login 187, is_ready 191, note_status_ok 215, snapshot 241. Publication checks age and live PID on read. They do not distinguish reconnects inside one live process.
- `her/src/dependency_watch.rs` — note_frame 17, probe_status 65, poll_status 88, run 105, adopt_heal 128. `her/src/live_bridge.rs` calls mirror reconciliation and loads settings at 1729–1738, starts the watcher at 1828, connects at 1983 and disconnects at 3157.
- `her/src/snowluma_heal.rs` — discover 133, plan_endpoints 224, heal 237. Absent discovered WebSocket URL preserves the current URL. `her/src/config_tx.rs` persist_snowluma_endpoint 380 holds configuration and authority gates across the settings commit and separate JSON write at 499. reconcile_snowluma_mirror 520 checks the selected kind at 531. `her/src/settings/store.rs` snowluma_overrides 359, persist_snowluma_settings 3077 and commit 3210. `her/src/settings/registry/alerts.rs` GATEWAY_KIND 5–15.
- `her/src/qq_login.rs` — observe 90, probe_with 182, verified_target 286. Process eligibility for opening a window is distinct from episode classification.

## AlertDeliveryClaims

Use `AlertDeliveryClaims.cfg` for all channels. Pair the same module and view with `AlertDeliveryClaims.AtMostOnce.cfg` for backup, route and dependency or `AlertDeliveryClaims.Confirmed.cfg` for login and update. Predictions refer to the combined configuration. Both the combined and confirmed configurations exercise a nonvacuous confirmation rule; only the at-most-once configuration makes it vacuous.

Two incident IDs, two workers, two recipients, one later claim and one hourly slot per process budget class. A second runtime can share the same process. Restrict the second worker to claiming while the first job is outstanding. Continue tracking the first job to settlement. Assume distinct incident IDs, intact records and a successful dependency gateway preflight. Transport results are sent, definitely refused and unknown. Domain incident detection, remote deduplication and queue throughput are excluded.

- **OneOutstandingClaim** (expected break) prohibits two jobs holding the same notice. Expire then Reclaim can issue another claim while an earlier worker is delayed. A wait timeout does not cancel its thread. The route send checkpoint still guards the actual send. Overlapping claims alone do not prove duplicate delivery.
- **ConfirmationBeforeNotified** (expected break) requires a confirmed send to close a delivery-confirmed episode. Inspect on login can apply the OneBot unknown branch to a pending notice and mark it notified without sending. Ordinary waiting failures leave it pending. This exception can suppress later delivery.
- **CurrentRecipient** (expected break) requires the administrator at submission time. Check, Rotate, Checkpoint, Send can deliver to the previous owner after the last config read. Dependency delivery uses its captured configuration directly. A superseded recipient could see a private alert.
- **BudgetIsolation** (expected break) protects runtime and class capacity. Other with notice then Admit blocks the first runtime. The hourly list is shared within a process class even though key deduplication includes scope. JS and memory spending use separate limiters.
- **StaleCompletionIgnored** (expected hold) leaves a new incident intact when a delayed completion names the old ID. Clearing it would suppress a legitimate future alert.

Covered calls

- `her/src/admin_alert.rs` — check_with 73, limiters 156–170, admit_with_limits 183, submit 288, deliver_private_with 417, recipient check 446–494, send 534–536, drain 609 (scenario only), send_private_job 636, notify_with 685, notify_route_alert 827, notify_notice_wait 849. Background admission and a waiting worker's confirmation differ. The wait at 751 can time out after 35 seconds.
- `her/src/qq_login.rs` — load_episode 53, save_episode 85, observe 90. The authority gate protects the retry write, drops at 131 and is reacquired for the numbered completion at 147–151. `her/src/update.rs` claim_alert 714, complete_alert 737 use separate alert-gate spans. A pending rollback with a contended restore gate defers when the caller's release is omitted or failed. `her/src/release.rs` 1141–1156 waits before completion.
- `her/src/backup.rs` — claim_notice 205, update_notices 219, monitor_notices 296, monitor_notices_with 307. Seen keys commit under the backup gate before enqueue. `her/src/harness/route_health.rs` — claim_expired 93, with_state 195, alert_if_owed 248, begin_alert_delivery 295, release_alert_delivery 314, reconcile_startup 332, claim_owed 393, settle 407. Startup can clear an offer. A definite pre-send refusal releases the matching alerted episode.
- `her/src/supervisor_dependencies.rs` — record_notice 1558, deliver_notice 1577. The dependency worker persists attempting before send. Only a definite pre-send failure restores pending. Unknown is terminal for that notice.

## Scratch mutations

Use one literal replacement per fresh scratch copy. Check the named invariant in isolation so earlier expected witnesses cannot mask the mutation. For TypeOK check the mutated initial state. The predicted failures above serve as baseline witnesses for the other rules.

### SupervisorDesiredState

- **TypeOK** `retired = 0` -> `retired = 3`
- **UnknownFreezesMutation** `phase' = IF seen = "unknown" THEN "next"` -> `phase' = IF seen = "unknown" THEN "spawn"`
- **MaintenanceRespected** `effect' = IF Effective = "run" THEN "start" ELSE "none"` -> `effect' = IF Effective \in {"run","maint"} THEN "start" ELSE "none"`
- **RestartConsumedOnce** `claimed' = TRUE` -> `claimed' = FALSE`

### WindowsStartupRegistration

- **TypeOK** `principal = "A"` -> `principal = "C"`
- **CorrectAccount** `principal' = user` -> `principal' = "B"`
- **ExactRegistration** `accepted' = (readback \in {"same","alias"})` -> `accepted' = (readback \in {"same","alias","extraAction"})`
- **FailedRegistrationStopsLaunch** `phase' = IF failed' THEN "end" ELSE "write"` -> `phase' = IF failed' THEN "open" ELSE "write"`

### DependencySupervision

- **TypeOK** `owner \in 0..1` -> `owner = 3`
- **ForeignListenerPreserved** `check' = "refused"` -> `check' = "foreign"`
- **HangBoundToInstance** `history' = IF owner' # owner THEN 0 ELSE history` -> `history' = history`
- **ProtectionBeforeLaunch** `phase' = IF kind = "voice" \/ acl' THEN "backoff" ELSE "end"` -> `phase' = "backoff"`

### DependencyUpgradeRecovery

- **TypeOK** `script = "old"` -> `script = "other"`
- **OldPinRecoverable** `previous' = TRUE` -> `previous' = FALSE`
- **HealthBeforeCompletion** `phase' = IF healthy' THEN "success" ELSE "why"` -> `phase' = "success"`

### GatewayRecovery

- **TypeOK** `frames = 0` -> `frames = 3`
- **ConnectionIsNotReadiness** `Ready == connected /\ (login = "yes" \/ online = "yes")` -> `Ready == connected`
- **CoherentMirror** `loaded' = db` -> `loaded' = mirror`

### AlertDeliveryClaims

- **TypeOK** `job = 1` -> `job = 3`
- **StaleCompletionIgnored** `matches == job = incident` -> `matches == TRUE`
