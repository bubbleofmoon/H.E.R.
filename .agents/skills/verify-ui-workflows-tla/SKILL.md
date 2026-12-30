---
name: verify-ui-workflows-tla
description: "Model-check HER console UI schedule timing transactions, policy editors, and administrative action confirmation/recovery protocols with TLA+."
---

# Verify console workflows

Sync commit: 799517c8

Use this skill when a console change can alter a linked timing write, an editor's authority to save, or the effect of an administrative callback. Compare each changed handler, its actual request builder and every continuation after an await against the actions below. Keep the strict checks even when a counterexample is expected.

## Run and interpret

Each basename under `model/` has a TLA+ module, a strict `.cfg` and a matching `.view.mjs` for /statechart. Use TLC 2.19 with the matching configuration. Review traces at the first divergent callback. In separate scratch copies, isolate individual rules and explore the full graph with only `TypeOK` and deadlock checking to measure reachability, including `Done`. Keep all shipped configurations strict. Record distinct states, depth, deadlocks, action coverage and mutation outcomes after measurement. Revisit bounds above 15,000 distinct states and keep each configuration within 25,000.

| Model | Strict gen / dist / depth | Full `TypeOK` gen / dist / depth | `NoDeadlock` | `Next` coverage (excl. `Init`) | Holding | Broken (shortest steps) | Mutations |
| --- | --- | --- | --- | --- | --- | --- | --- |
| `UiScheduleTimingTransaction` | 864 / 549 / 5 | 34,147 / 16,818 / 19 | pass | 18/18 TLC counters (18 named `Next` disjuncts; 16 distinct-producing; `CancelStale` 378; `Done` 5,972) | `TypeOK`, `OriginalTriplePreserved`, `OneTimingWriter`, `ExplicitConflictReview`, `UncertainWriteReadback`, `NoRepeatedCommittedTime`, `NoDeadlock` | `IndependentDraftPreserved` (4) | 6/6 caught |
| `UiPolicyEditors` | 805 / 516 / 4 | 4,156 / 2,090 / 15 | pass | 23/23 TLC counters (23 named `Next` disjuncts; 22 distinct-producing; `Done` 586) | `TypeOK`, `ReviewedEndpointOnly`, `ExplicitInheritance`, `NoMutationReplayOnReadFailure`, `NoDeadlock` | `RestrictionBeforeRelaxation` (3), `OriginalScopedRevision` (3), `LaterTypingPreserved` (7) | 4/4 caught |
| `UiAdministrativeActions` | 1,074 / 578 / 3 | 12,180 / 3,816 / 12 | pass | 23/23 TLC counters (23 named `Next` disjuncts; 21 distinct-producing; `RejectPreview` 16; `Done` 1,936) | `TypeOK`, `ExactActionTarget`, `PreviewStillCurrent`, `CursorContinuity`, `InspectionHasNoEffects`, `QueuedIsNotCompleted`, `NoDeadlock` | `SessionScopedContinuation` (2) | 6/6 caught |

Measured baseline at `799517c8` (WSL TLC 2.19, `CHECK_DEADLOCK TRUE`, all 3 models deadlock-free with 0 unfired `Next` actions; 16/16 isolated holding-invariant mutations caught, 0 missed). All **16 holding checks and 5 failures** reflect the checked-in strict models. Each model has one configuration. Initial alternatives separate workflows in one graph, so a family-specific implication can be vacuous on other branches.

Actions represent a synchronous handler up to a wait, a single request or response observation, or an independent environment change. A server result abstracts the request's observable effect. Delayed reads, checks and later dispatches do not share a lock. Browser termination ends the trace. No persistent browser replay log is assumed. `Done` stutters at a completed or bounded observation. These checks concern safety, with no fairness or eventual network success assumed.

The existing `verify-console-ui-state-tla` covers generic drafts, refresh ordering, participation and session recovery. It excludes the timing groups, specialized policy editors and administrative continuations covered here. Server transaction atomicity, durable recovery, scheduling, transport, release installation and the effects of actual restore or replay belong to their backend models. All identities, times and destinations below are synthetic symbols. Use offline source and scratch copies only.

## UiScheduleTimingTransaction

One primary page, drawer, backup, Reset or Undo path competes with one Schedule digest editor. Start after the first checked edit, or with a restore candidate. A triple represents daily digest time, backup time and check minute. Zero is the original value in each position. The page submits backup and minute together, the other primary paths change backup time. A peer changes digest time and another client can change the minute across the check and request. Only equality is significant. One generation-zero read can arrive late. `writers` tracks the common schedule fence, which includes readback. A digest-only peer can overlap a policy-only retry. The backup save counter ends before the schedule read completes. Directory and unrelated settings writes are outside this slice.

Bound the main proposal to two submissions, with the second requiring a fresh decision after a conflict and complete read. A new restore decision captures a new triple. Schedule uses its original triple until conflict review. Drawer and backup compare their original and current triples before submission. Incomplete reads stop the retry in this trace. One review can go stale through another write, draft retirement or a session change. Post-dispatch reconciliation assumes the session survives. Superseded callbacks can return early in the source. One additional digest edit and one continuing backup edit are distinct from every saved value. A changed proposal after conflict ends this attempt. Discard and re-creation with a fresh backup ID are separate transactions. `sends`, `allCleared` and the edit flags survive draft retirement.

A missing or malformed receipt allows either commit outcome. `verified` is a separate checked timing read, and `backupVerified` independently models the backup settings refresh (`her-ui/src/pages/SystemPage.tsx:192–205,271–275`). A backup conflict retry requires both `verified` and `backupVerified` (`her-ui/src/pages/system/BackupsTab.tsx:113–114,166–171`), whereas retiring an uncertain backup draft uses `backupVerified` alone (`BackupsTab.tsx:273–282`, `SystemPage.tsx:271–275`). A matching read can retire a draft without proving which writer changed it. The follow-up view refresh runs outside the schedule fence for drawer, restore and backup. Secondary toast fallback reads and their display differences are abstracted. A partial backup result represents a matching committed-time echo with a failed policy file write. The single policy field can be retried once.

| Check | Required behavior and harm |
| --- | --- |
| TypeOK | Keep triples, generations, phases, outcomes and histories in range so an impossible receipt cannot masquerade as a valid save. |
| OriginalTriplePreserved | Keep the first verified triple in every submission's edit history and the live baseline until an acknowledged rebase. Silent replacement hides another editor's changes. |
| OneTimingWriter | Register exactly the active timing writer through its readback. Overlap can publish an obsolete baseline. |
| ExplicitConflictReview | A new expected triple, conflict retry or restore needs a current review. A retired or replaced proposal must never be sent from an old dialog. |
| UncertainWriteReadback | Start reconciliation on an ambiguous response and freeze the timing send count. Automatic replay could apply an unintended second change. |
| IndependentDraftPreserved | Keep later peer and continuing backup values live and account for removals. An older completion could erase unsaved input. |
| NoRepeatedCommittedTime | Clear the acknowledged time from the original backup patch and omit it from the policy retry. Repeating it could overwrite a newer schedule. |

### Source anchors

- `her-ui/src/api/timingValues.ts` — `readTiming` 15–33 and `sameTiming` 35–37. `her-ui/src/api/scheduleTiming.ts` — `timingReview` 17, `completeReceipt` 35, `saveTiming` 47, `timingRequest` 58, `publishTiming` 74, `restoreTiming` 78 and `runTimingWrite` 92–112.
- `her-ui/src/api/system.ts` — `saveBackupSettings` 453, `getSettingsWriteGen` 540, `beginScheduleWrite` 564, `finishScheduleWrite` 570, `commitSharedSettingsRead` 575, `refreshSharedScheduleSettings` 607, `hasActiveBackupSaves` 668, `beginExternalBackupTimeSave` 680, `finishExternalBackupTimeSave` 687, `beginBackupSave` 696 and `finishBackupSave` 708. `her-ui/src/stores/consoleStore.tsx` — settings subscription 519–529 and `refreshLiveData` 531–540, 614–635.
- `her-ui/src/pages/SchedulePage.tsx` — retirement 118–125, `reconcileTimingRead` 128, `handleDraftChange` 363, `verifyLiveScheduleBaseline` 396, `handleResetSetting` 406, `submitSchedule` 471–565 and `handleSaveScheduleSettings` 567–590. `her-ui/src/pages/schedule/UpcomingScheduleTab.tsx` — editable field 777–782.
- `her-ui/src/pages/system/BackupsTab.tsx` — `pruneRevertedBackupDirty` 72, `updateBackupField` 129, `handleSaveBackupSettings` 146–302, including `submit` 188 and `clearSubmitted` 210, time ID capture 467–483. `her-ui/src/pages/SystemPage.tsx` — settlement listener 239–253 and pruning 271–276.
- `her-ui/src/components/InspectorDrawer.tsx` — `reconcileTiming` 84, `handleDraftChange` 95, `handleSaveSetting` 119–177, `executeSave` 190 for standalone settings and `handleResetSetting` 266. `her-ui/src/pages/settings/SettingsHistoryTab.tsx` — `handleUndo` 165–178. `her-ui/src/utils/useTimingRestore.ts` — `useTimingRestore` 18–71.
- `her-ui/src/api/client.ts` — `resetSettingValue` 381–395. `her-ui/src/api/config.ts` — `undoGlobalSetting` 477–493. Timing callers supply the optional triple, including Reset without a row revision. A policy-only backup omits both time and triple.

## UiPolicyEditors

Choose a whitelist batch, model setting operation, conversation policy, scoped history entry, removal, rule toggle or audit Undo. A competing editor can change the row, route chain, credential, destination or admission while a check or write is pending. Two conversation identities and two revision classes suffice. Zero encodes an omitted JSON member. The second revision represents a different version even when visible values match. A global promise chain serializes the individual key's request. It covers neither its preflight nor another key. Scoped requests bypass that chain.

- Whitelist starts from the live confirmed spec with one restriction, target and relaxation. A failed prerequisite stops dependent phases. The local saving ref prevents edits and discard during the loop. These writes omit revisions. `wl.sent`, `wl.ok` and `wl.bad` survive cleanup of `wl.dirty`. The ordering guarantee applies within one batch. Independent clients do not share a batch lock.
- One model credential may use the existing endpoint or a pending endpoint saved first, individually or in a batch. Destinations 1, 2 and 3 denote original, planned and competing canonical values. Assume a valid resolved URL or fallback and faithful success receipts. The model credential carries its reviewed endpoint even if its revision is absent. Clearing uses the captured revision and sends no credential. Move checks the route row. Pin checks both rows and posts only the first-route revision. A changed chain after preflight can race the write.
- Scope starts from an admitted checked row. Route reset means explicit null, search reset resumes inheritance, and temporary and visual edits send booleans. Undo uses the entry identity and old storage kind. One later choice differs from the submitted and observed values. `allDropped` records removed draft generations. The model excludes legacy voice and forwarding controls, arbitrary raw credential content and a new operator-initiated save after a failed read.
- Rule and audit paths start at an authorized action. A confirmation-required audit refusal can lead to one fresh forced decision. After acknowledgement, a failed refresh permits one read retry. `failedAt` retains the send count even after successful recovery.

| Check | Required behavior and harm |
| --- | --- |
| TypeOK | Bound editor identities, revisions, storage kinds, request counts and phases so malformed snapshots cannot pass as real edits. |
| RestrictionBeforeRelaxation | Dispatch a dependent phase only after its prerequisites succeeded and keep failed fields dirty. Otherwise access can widen after a failed restriction. |
| ReviewedEndpointOnly | Freeze the reviewed destination and credential revision through dispatch and binding. A mismatch could associate a credential with an unintended service. |
| OriginalScopedRevision | Require the exact conversation and a present original edit revision on each scoped policy POST. An omitted guard permits a concurrent edit to be overwritten. |
| LaterTypingPreserved | Keep newer typing live and out of the cumulative deletion history. Clearing it loses work that was never submitted. |
| ExplicitInheritance | Preserve storage kind through reset, history restoration, readback and draft cleanup. An inherited route and a configured null can select different models. |
| NoMutationReplayOnReadFailure | Retry the read with the mutation count unchanged. Repeating an accepted change can duplicate an audit or undo a newer choice. |

### Source anchors

- `her-ui/src/pages/SecurityPage.tsx` — `buildDirtyWhitelistSpec` 188, classification and ordering 273–326, `applyWhitelistBaseline` 425, `commitWhitelist` 555–659, dependency checks 577–598, `requestSaveWhitelist` 661, `discardWhitelist` 700 and `updateWlField` 729.
- `her-ui/src/pages/models/ModelRoutesTab.tsx` — editable keys 46–62 and 165–176, `setSecretDraft` 230, `persistValidatedSecret` 244, `prepareSecretSave` 272, `saveAllSecrets` 328, `handleSaveSecret` 419–505, `handleMoveRoute` 548, `handlePinFirstRoute` 574, `handleClearSecret` 597, controls 780–786, 872–878 and 954–962. `her-ui/src/components/Primitives.tsx` — `SettingField` 240, 663–685.
- `her-ui/src/utils/herHelpers.ts` — `resolveActiveModelEndpoint` 171, `haveCurrentSettings` 239, `requireCurrentSetting` 249, `setDraft` 346, `clearDraft` 373, `executeSaveBatch` 405–645 and endpoint capture 674–691. `her-ui/src/api/client.ts` — `runWithSettingWriteLock` 333, `saveSettingValue` 359 and `resetSettingValue` 381. `her-ui/src/stores/consoleStore.tsx` — `saveSetting` 1302 and `resetSetting` 1325. `her/src/settings/store.rs` — `store` 4060, 4078–4079 and 4135–4164, conditional endpoint comparison under the configuration gate.
- `her-ui/src/components/ConversationPolicy.tsx` — `matchesPolicy` 17, `policyChoiceSettled` 22 and `readPolicyValues` 49–79. `her-ui/src/components/ConversationInspector.tsx` — `loadAll` 308, reconciliation 455–473, `handleSaveAll` 557, preflight and POST 644–673, `handleUndoSettingEntry` 818, `handleRemoveFromScope` 853 and edit controls 1164–1251. `her-ui/src/components/InspectorDrawer.tsx` — keyed conversation mount 394.
- `her-ui/src/api/run.ts` — `undoSetting` 634, `fetchConversationSettings` 643, `setConversationSetting` 662 and `resetConversationSetting` 674. `her/src/settings/store/conversation.rs` — `edit_conversation` 423–457, `undo_entry` 490–539 and revision publication 879–888. The current server publishes tokens. The missing-token branch tests a response the client accepts, without assuming a normal server omission.
- `her-ui/src/pages/RulesPage.tsx` — `readRules` 93, `commitToggle` 139 and `handleToggle` 176. `her-ui/src/components/AuditInspector.tsx` — `loadEntry` 55, `executeUndo` 81–121 and `requestUndo` 123.

## UiAdministrativeActions

Choose one recovery, restore, lifecycle, restart, workspace, update, schedule or retained-inspection family. Two identities and two option values represent immutable request tuples such as a dependency and version, a turn and decision, or a timer and its scheduled instant. A list refresh can replace the visible item. The original handler retains its arguments. Model one protected decision except for direct approval and inspection. Timer cancellation can stop for a missing timestamp. System run includes the generated request ID. Ordinary retry can omit the confirmation member. Identity validation and deduplication by the server are outside the model.

The initial session is 1. Rotation to 2 can preserve a mounted dialog, while clearing the session dismisses it. Count a new mutation at dispatch, irrespective of eventual acceptance. An in-flight operation may still complete after rotation. The decision lock and live settled set are reset by the session listener. The cumulative set survives. The release read checks generation, mount, policy and, for HER itself, pending approval. There is no lock from that observation through approval. Restore uses a checked sequence and the preview's archive, scope and confirmation, assuming a faithful preview response. A changed scope or directory invalidates the preview. Expiry, server-side confirmation validation and archive contents are excluded.

Receipts separate submission, queueing, unavailable operations, desired-state updates and uncertain results. A successful toast about a request or desired state supplies no evidence of job completion. Lifecycle's optional `applied` can be absent. Only explicit false produces the waiting message. A missing flag falls through to the target-updated message. Assume server-provided restore text describes acceptance accurately.

Inspect either a direct key and turn ID or at most two distinct rows, one per page. Follow the actual last ID, then event positions 2 and 5, with one delayed live poll and one retry from the retained cursor. Model wrong conversation, turn, cursor, order, tail and empty continuation responses. Schema details, additional pages, invalid-list restart and legacy ledger rendering are excluded. The UI supplies the conversation and cursor even though the Rust timeline accepts an omitted conversation and defaults an absent cursor to zero. A target change represents cancellation or a new keyed mount. `allRows` and `allEvents` track accepted evidence alongside the rendered sequences. No backend history pruning is modeled.

| Check | Required behavior and harm |
| --- | --- |
| TypeOK | Bound the request, session, preview and cursor values. Invalid identities or positions could make a trace misleading. |
| ExactActionTarget | Send the captured tuple and settle only that decision. A changing list must never redirect approval or recovery to another item. |
| SessionScopedContinuation | Dispatch only under the initiating session and publish decisions only in their own session. A stale callback could exercise a later session's authority. |
| PreviewStillCurrent | Keep the displayed preview current and bind execution to its generation, scope and archive at dispatch. A stale confirmation could restore unintended data. |
| CursorContinuity | Keep both historical and live rows and events tied to the exact target and prior cursor. Mixed evidence could lead an operator to resolve the wrong incident. |
| InspectionHasNoEffects | Issue no mutation or settlement while reading retained history. Inspection must never resend or replay a turn. |
| QueuedIsNotCompleted | Keep queued, uncertain and unavailable results distinct from completed work. A premature success claim can cause an operator to skip recovery. |

### Source anchors

- `her-ui/src/components/RetainedTimeline.tsx` — `readTimeline` 18–45, `Timeline` 107, `read` 121–145, `retry` 153 and `RetainedTimeline` 199. `her-ui/src/components/RetainedTurnList.tsx` — `readPage` 21, `load` 49, `InspectTurnButton` 106, `openTimeline` 142 and session gate 204–215.
- `her/src/console/inspector.rs` — `conversations` 50–83 and `timeline` 85–133. The turn read precedes event inspection. `her/src/turn_ledger.rs` — `inspector_conversations_and_page` 983–1138, read-only conversation cursor checks and limit handling. These reads do not form a single snapshot transaction.
- `her-ui/src/pages/audit/RecoveryTab.tsx` — `handleResolveTurn` 117 and `handleRetryGap` 151. `her-ui/src/api/security.ts` — `changePassword` 177, `resolveGlobalTurn` 330 and `retryGlobalInboundGaps` 345. `her-ui/src/pages/SecurityPage.tsx` — `handleChangePassword` 745–784.
- `her-ui/src/pages/system/BackupsTab.tsx` — `invalidatePreview` 346, `handlePreviewRestore` 351, `handleExecuteRestore` 372 and scope switch 536–542. `her-ui/src/pages/SystemPage.tsx` — unmount 96–103, `loadAll` 105 and `onBackupDirStarted` 240.
- `her-ui/src/pages/system/RuntimeControlTab.tsx` — `handleLifecycle` 55, `handleQueueRestart` 108 and `handleWorkspaceReset` 129. `her-ui/src/pages/system/UpdatesTab.tsx` — `verifyLiveReleasePolicy` 232, `handleApproveRelease` 269 and `handleApproveDep` 312. `her-ui/src/api/system.ts` — `runScheduleAction` 268, `setLifecycleState` 371, `queueRestart` 389, `optionalWorkspaceReset` 422, `previewBackupRestore` 463, `executeBackupRestore` 474, `approveRelease` 497 and `approveDependency` 518.
- `her-ui/src/pages/schedule/UpcomingScheduleTab.tsx` — `handleScheduleAction` 109–184. `her-ui/src/stores/consoleStore.tsx` — `runScheduleDecision` 479, session subscription 497, `refreshAfterDecision` 507, `clearSession` 792, unauthorized handler 881, `openConfirm` 1041 and `setInspector` 1068. `her-ui/src/components/Primitives.tsx` — `runConfirm` 912. `her-ui/src/api/client.ts` — `markSessionChanged` 119 and `apiRequest` 184–271. The optional desktop header and same-origin credentials do not carry the UI revision. The revision comparison at 255 guards unauthorized redirects.

## Scratch mutations

Use a clean scratch copy per substitution. Each pair gives the literal single-line `find` -> `replace` text inside the named module. Check the named invariant in isolation when a different violation would stop exploration first. The 16 pairs cover the holding checks. The 5 baseline failures use unmodified witnesses.

### UiScheduleTimingTransaction.tla

- **TypeOK** `/\ generation = 0` -> `/\ generation = 7`
- **OriginalTriplePreserved** `/\ baseline = Initial` -> `/\ baseline = <<1,0,0>>`
- **OneTimingWriter** `/\ writers = {} /\ ~typed` -> `/\ ~typed`
- **ExplicitConflictReview** `reviewed' = (phase = "review")` -> `reviewed' = FALSE`
- **UncertainWriteReadback** `readStarted' = TRUE` -> `readStarted' = FALSE`
- **IndependentDraftPreserved** can fail in 4 steps on `backup`: follow `Submit -> Reply (uncertain) -> Readback (verified=FALSE) -> FinishView (backupVerified=TRUE)`. When the shared timing refresh returns `null` (`her-ui/src/api/system.ts:607–615`), `BackupsTab.tsx:273–282` ignores it while `SystemPage.tsx:192–205,271–275` independently prunes matching backup drafts from `backupSettings`.
- **NoRepeatedCommittedTime** `retryTime' = (own # 0)` -> `retryTime' = TRUE`

### UiPolicyEditors.tla

- **TypeOK** `/\ issued = 0` -> `/\ issued = 4`
- **RestrictionBeforeRelaxation** can fail in 3 steps on `whitelist`: follow `StartWhitelist -> WhitelistReply (ok=FALSE) -> ReadResult (ok=TRUE, matched={1})`. Phase ordering still holds (`({1,2} \cap wl.bad) = {}` guards step 3 while allowing step 3 itself to fail), but `pruneMatchingWlDirty` (`her-ui/src/pages/SecurityPage.tsx:150–156,612–634`) clears a failed field from `wl.dirty` when the subsequent readback matches it.
- **ReviewedEndpointOnly** `IF phase' = "credential" THEN target ELSE 0` -> `IF phase' = "credential" THEN 3 ELSE 0`
- **ExplicitInheritance** `!.mode = CASE flow = "route" -> "null"` -> `!.mode = CASE flow = "route" -> "inherit"`
- **NoMutationReplayOnReadFailure** `phase' = "again" /\ issued' = issued` -> `phase' = "again" /\ issued' = IF flow = "rule" THEN issued + 1 ELSE issued`
- **OriginalScopedRevision** can fail on search or temporary with revision zero in both reads. Follow `BeginCheck -> CheckRow -> PostScoped`. The request has no expected revision. Interpose `Revise` after the check to see why a concurrent change can go undetected. Missing route or visual revisions block earlier.
- **LaterTypingPreserved** can fail on pin. Follow `BeginCheck -> CheckRow -> QueueGlobal -> RunKey -> TypeLater -> Apply -> Settle`. The field stays editable while reordering, and `clearDraft` deletes generation 2 without comparing it to the submitted snapshot.

### UiAdministrativeActions.tla

- **TypeOK** `/\ session = 1 /\ target \in Keys` -> `/\ session = 3 /\ target \in Keys`
- **ExactActionTarget** `dispatch' = [id |-> target` -> `dispatch' = [id |-> live`
- **PreviewStillCurrent** `(family # "restore" \/ generation = ticket.seq)` -> `(family # "restore" \/ generation >= ticket.seq)`
- **CursorContinuity** `ok == conv = target /\ turn = option /\ after = cursor` -> `ok == conv = target /\ after = cursor`
- **InspectionHasNoEffects** `phase' = "timeline" /\ effects' = effects` -> `phase' = "timeline" /\ effects' = effects + 1`
- **QueuedIsNotCompleted** `[] receipt' = "queued" -> "queued"` -> `[] receipt' = "queued" -> "complete"`
- **SessionScopedContinuation** can fail on release. Follow `ConfirmUpdate -> Rotate -> ReadPolicy -> Submit` with an eligible current response. A delayed password change can call `markSessionChanged` before its caller checks the mount. The store subscription clears decisions but leaves the modal in place. The update continuation checks mount and read generation without comparing the initiating session. This witness concerns browser dispatch, independent of server acceptance.
