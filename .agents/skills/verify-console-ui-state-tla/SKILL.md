---
name: verify-console-ui-state-tla
description: "Model-check HER console sessions, refresh ordering, settings retries, confirmation and participation changes with TLA+. Use when changing the console store, client response handling, page editors, modal callbacks or mode write verification in her-ui."
---

# Verify console edits and session recovery (TLA+)

Checks two settings drafts across overlapping refreshes, partial writes, conflicts and a login redirect, plus the Security switch and Overview mode transactions.

## Plain-language property and harm

- **NoStalePublication** requires the console to ignore an older refresh and preserve both local edits so operators never work from obsolete values.
- **PartialSaveKeepsFailures** requires a mixed result to clear only the accepted edits so a retry neither loses failed input nor repeats a saved change.
- **ConfirmationRequired** requires approval before a protected write or a dirty page or tab departure so an operator cannot accidentally change policy or lose work.
- **SessionChangePreservesInput** requires a current 401 to end the session without losing unsaved input and an old 401 to leave the new session alone so operators can resume work.
- **ConflictKeepsDraft** requires a 409 to show failure and retain rejected edits so operators can review them without mistaking a conflict for success.
- **ModeRequiresVerification** requires a matching fresh mode and preset with no hard rejection before declaring success so operators can trust the displayed participation state.

## Tool choice

Use **TLA+ / TLC** to explore the order of browser events and asynchronous completions. Keep generated charts and reports in scratch space outside the checkout.

- Spec `.agents/skills/verify-console-ui-state-tla/model/ConsoleUiStateTx.tla`
- Config `.agents/skills/verify-console-ui-state-tla/model/ConsoleUiStateTx.cfg`
- View `.agents/skills/verify-console-ui-state-tla/model/ConsoleUiStateTx.view.mjs`

## Coverage record

- **Sync commit:** `458fa401`
- Measured baseline at `458fa401` (WSL TLC 2.19): strict run stopped on `SessionChangePreservesInput` (48 generated, 45 distinct, depth 3). Full-graph `TypeOK`-only exploration: 18,061 generated, 4,418 distinct, depth 20, `NoDeadlock` pass, 24/24 non-`Done` `Next` actions fired plus `Done` stuttering (670 transitions), 0 unfired.
- Holding rules: `TypeOK`, `NoStalePublication`, `PartialSaveKeepsFailures`, `ConfirmationRequired`, `ConflictKeepsDraft`, `ModeRequiresVerification`, `NoDeadlock`. Isolated single-line mutations on holding rules: 5/5 caught, 0 missed (`NoStalePublication`, `PartialSaveKeepsFailures`, `ConfirmationRequired`, `ConflictKeepsDraft`, `ModeRequiresVerification`).
- Broken rule: `SessionChangePreservesInput` (2 steps: `Edit -> Unauthorized`, unchanged `her-ui/src/` since `34a298c8`).

**Covered files and functions**

- `her-ui/src/stores/consoleStore.tsx` — `ConsoleProvider` owns `saveDirtyPage` and one `dirtyEntry` (298–323), `applyNavigation`, `navigateWithGuard`, `navigate` and `setActiveTab` (385–474), session subscription, `refreshLiveData`, `current` and `observe` (497–669), `readLiveData` and `commitMode` (672–724), `cancelRefresh`, `clearSession`, `refreshAuthAndShell`, `authenticate`, the unauthorized callback and polling effects (785–918), `openConfirm` and `closeConfirm` (1041–1051).
- `her-ui/src/api/client.ts` — `subscribeSession`, `getSessionRevision`, `markSessionChanged`, `setUnauthorizedHandler` (109–126), `apiRequest` (184–271), `fetchAuthStatus` and `submitPasswordLogin` (273–296), `fetchSettingsList`, `runWithSettingWriteLock` and `saveSettingValue` (315–379).
- `her-ui/src/App.tsx` — `ConsoleRouter` selects login or the mounted workbench (22–95).
- `her-ui/src/utils/herHelpers.ts` — `isSettingDraftDirty` (124–150), `haveCurrentSettings` and `formatSettingWriteError` (239–262), `useSettingsDrafts` cleanup, `dirtyKeys`, `setDraft` and `discardAll` (264–403), `executeSaveBatch`, `stillCurrentDraft` and `saveOne` (405–646), `saveAll`, its `onConfirm` and the dirty entry's `onSave` (648–874), `useGuardedTab.handleTabChange` (970–1001).
- `her-ui/src/pages/SettingsPage.tsx` — `SettingsPage` (14–33) and `her-ui/src/pages/settings/SettingsRegistryTab.tsx` — `SettingsRegistryTab` (19–36, 124, 211–237).
- `her-ui/src/pages/ModelsPage.tsx` — `ModelsPage` (14–33) and `her-ui/src/pages/models/ModelRoutesTab.tsx` — `ModelRoutesTab` and `onModelSettingSettled` (64, 165–175, 373–396, 872–878).
- `her-ui/src/components/Primitives.tsx` — `ConfirmModal.runConfirm`, busy buttons, cancellation and inline errors (876–988).
- `her-ui/src/pages/SecurityPage.tsx` — `SecurityPage.toggleSecuritySwitch` and its `onConfirm` (786–821), with `her-ui/src/api/security.ts` — `saveSecuritySwitches` (218–225).
- `her-ui/src/pages/OverviewPage.tsx` — `OverviewPage` registers and submits the mode draft (77–80, 106–113, 607–656).
- `her-ui/src/stores/useModeEditor.ts` — `submitted`, `matchesCommittedDraft`, `useModeEditor`, `change`, `discard`, eligibility and `save` (13–64).
- `her-ui/src/api/run.ts` — `fetchStatusDetail`, `normalizeModeSelection`, `selectionOf`, `sameSelection` and `saveMode` (349–390).

## Scope, bounds, and assumptions

- **One indivisible step** is a user event or a request continuation through its next modeled wait, including the resulting render and cleanup. The two independent writes join at `Promise.all`. Their individual completion order is invisible here. A successful subset starts a separate refresh before cleanup. The mode POST and its accepted status read are separate steps.
- **Sessions and polls.** Start on one authenticated browser page with checked rows and a timer read in flight. `r1` is that first request and `r2` represents the latest later generation, including a visibility refresh or post-write read. Retain at most one delayed first reply. A complete success resets the failure count and two consecutive total failures show the disconnect banner. A 401 uses the request session even when its poll has been overtaken. `expired_401` is login after the redirect and `reconnecting` is the auth check after successful password submission. Stop at verified re-entry after draining the old reply. Assume no concurrent logout, setup, schedule writes or other navigation during login.
- **Two keys.** `a` and `b` represent valid, independent, nonsecret rows. Choose two protected registry rows or two ordinary model rows with no dependent reload. Each gets one distinct edit. Background data stays different from unsaved values. `entries` summarizes the hook's draft values, pending snapshots and outcomes. Clean and committed rows are absent from the dirty count. Failed rows still have their original edit revisions. There is no store-wide dirty map. Exclude later typing, resets, timing groups, endpoints, credentials and the separate Security whitelist algorithm.
- **Save and retry.** A preflight can fail or verify the captured baselines. Each POST carries its original revision. A 409 can reject one or both rows. `partial_fail` denotes a mixed result with an ordinary error. Assume a complete post-write refresh when it returns normally. A protected error leaves the same request open for another decision. Cancel and save again to capture the remaining dirty keys. A retry can write only if the original baseline still checks out.
- **Other pages.** Security models one ready switch through its confirmed request and result. Overview models one supported mode edit, the eligibility check against its original selection, one POST and the latest status read. A timeout may be verified by reading. A 409 overrides even a matching read. Exclude retired-mode repair, concurrent typing, inspector edits, history traversal and overlapping modal requests. Ordinary page and tab departures start from idle controls.
- **Observations.** `staleRows`, `beforeExpiry` and `leftDirty` record obsolete publication or draft replacement, input still awaiting acceptance at redirect, and an ordinary departure with undiscarded input. These witnesses never authorize an action. `Done` stutters at ordinary departure, completed switch or mode result, or settled re-entry.

## Reading results and distinguishing bugs from model drift

Compare the shortest report trace and chart with the handlers above. A clean result covers only these bounds. If the code permits the trace, report the bug and retain the invariant. If a real branch prevents a step, correct the model and rerun.

- **Session loss at `458fa401`.** `api/client.ts:196,255` compares the request revision with the current session. A current 401 reaches `stores/consoleStore.tsx:882–892`. Navigation to login bypasses the dirty guard at 428–434. `App.tsx:40–47,58–95` replaces the workbench with login. The local drafts at `utils/herHelpers.ts:279` disappear on unmount and cleanup at 306–314 unregisters the editor. `stores/useModeEditor.ts:28,37–38` also discards its draft on session change. Preserve the pre-redirect input witness and both clauses of `SessionChangePreservesInput`.
- **Protected retry risk.** After one success and one failure, settlement deletes the successful baseline without advancing its revision. The same modal callback still captures both snapshots. The missing baseline short-circuits the next check before the failed row can be retried. Compare this path with canceling and starting a fresh save.
- If a known failure stops exploration, check the remaining properties individually in scratch copies and record their results separately. Keep the original failing trace and config intact. Inspect both key orders, an old reply after re-entry, all enum values and a matching mode read after rejection.

## Keeping the sync commit honest

Compare the covered branches and view with the revision before advancing the sync commit. Have the lead run the original configuration first, then check deadlocks and reachability with `TypeOK` alone if a failure stops exploration. Isolate each strict property with `TypeOK` in scratch. Compare its original trace with the mutated trace and record measurements separately.

For the session mutation, retain a delayed first request across login. Look for `Refresh → Unauthorized → Reconnect → EnterWorkbench → Unauthorized` with no edits. The shorter draft-loss path can mask this stale-session failure.

### Single-line scratch mutations

Apply one `find -> replace` pair at a time to the spec. Match the entire line, including indentation. Keep the properties unchanged.

- `NoStalePublication` — `    /\ request = epoch` -> `    /\ TRUE`
- `PartialSaveKeepsFailures` — `                  ELSE IF k \in batch THEN "failed_dirty" ELSE entries[k]]` -> `                  ELSE IF k \in batch THEN "clean" ELSE entries[k]]`
- `ConfirmationRequired` — `  /\ phase' = IF Protected THEN "prompt" ELSE "checking"` -> `  /\ phase' = "checking"`
- `SessionChangePreservesInput` — `  /\ reqSession = session` -> `  /\ TRUE`
- `ConflictKeepsDraft` — `  /\ entries' = [k \in Keys |-> IF k \in batch THEN "failed_dirty" ELSE entries[k]]` -> `  /\ entries' = Empty`
- `ModeRequiresVerification` — `  /\ notice' = IF outcome # "conflict_409" /\ seen' = "match" THEN "success" ELSE "failure"` -> `  /\ notice' = IF outcome # "conflict_409" THEN "success" ELSE "failure"`
