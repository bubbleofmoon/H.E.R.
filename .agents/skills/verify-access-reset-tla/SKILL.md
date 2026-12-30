---
name: verify-access-reset-tla
description: "Model-check HER's access revocation, pending repair, restore reconciliation and conversation resets with TLA+. Use when editing policy publication, token rotation, restore, history clear, reset markers or turn-ledger cutoffs."
---

# Verify access revocation, restore and conversation resets (TLA+)

Checks how one conversation survives an interrupted policy write, a pending revocation, a restored turn and a reset across the social document, settings store, turn ledger and inbound journal.

## Plain-language property and harm

- **Repair before removal.** Forgetting a request before the cutoff, token cleanup and turn cancellation succeed could leave old work running with no retry.
- **Restore identity.** A conflicting retained key or backend must stop restore, and rotating a matching conversation before pause must preserve its initialization so the wrong conversation does not lose its setup.
- **Published reads.** A successful read needs permission, a current token and a published document so callers cannot read the old conversation during a clear or whole reset.
- **Clear follows commit.** A committed clear must expose only a fresh conversation when the notice disappears, or deleted history could reappear.
- **Held input.** Every committed cutoff drops earlier held input so a discarded message cannot be replayed.
- **Reset cutoff.** Every committed session reset, clear or whole reset ends earlier turns and spares newer ones; a whole reset also retains its notice through inbound settlement so a restart cannot lose new work or replay old input.

## Tool choice

Use TLA+ / TLC via `/statechart` to explore crash and retry ordering across independent durable writes.

- Spec — `.agents/skills/verify-access-reset-tla/model/AccessRevocationReset.tla`
- Config — `.agents/skills/verify-access-reset-tla/model/AccessRevocationReset.cfg`
- View — `.agents/skills/verify-access-reset-tla/model/AccessRevocationReset.view.mjs`

Direct `/statechart` output to a scratch directory outside this repository.

## Coverage record

- **Sync commit:** `34a298c8`
- **Baseline and deadlock result** — Full `TypeOK` exploration: 12,439 generated, 5,336 distinct, depth 24, `NoDeadlock: PASS`, `TypeOK: PASS`. Via `/statechart`: the generated bug-path chart draws 3 states and 2 arrows (over the chart budget). `RepairBeforeRemoval`, `RestoreChecksIdentity`, `OnlyPublishedReads`, `ClearFollowsCommit` and `BoundaryDropsHeld` pass; 1 strict invariant fails on `34a298c8` code:
  - `ResetCutoff` (2 steps shortest): `SessionReset` → `Crash` leaves a committed session reset idle with an earlier turn still `open` (the same recovery gap also hits `MarkClear` → `CommitClear` → `Crash` → `PublishLocal`, and the 4-step `SessionReset` → `PublishLocal` → `BeginFresh` → `SweepLocal` cancels a turn opened after the cutoff because the post-publication scan runs without the social gate or a sequence filter).
- **Reachability result** — 62/62 declared enum, boolean and state probes reachable (43 via transitions, 19 satisfied in `Init`, 0 unreachable).
- **Mutation result** — All 5 passing invariants caught by their single-line scratch mutations: `RepairBeforeRemoval` (7 steps), `RestoreChecksIdentity` (2 steps), `OnlyPublishedReads` (3 steps), `ClearFollowsCommit` (4 steps), `BoundaryDropsHeld` (1 step). `ResetCutoff` is non-vacuous by its 4-step baseline trace, and scoping `ResetCutoff` to `boundary = "global"` catches the `SweepGlobal` mutation in 5 steps (`MarkGlobal` → `CommitGlobal` → `PublishWipe` → `BeginFresh` → `SweepGlobal`).

### Covered files and functions

- `her/src/config_tx.rs` — `PendingAccess::prepare`, `abort`, `store_failed`, `published` (765–836) and `commit_access_lists` (924–1029) order intent, policy commit, gate release and immediate repair.
- `her/src/social_state.rs` — `session_allowed`, `access_allowed` (500–517, 580–585), `set_mode_with`, `set_mode_isolated_locked` (1017–1157), `ensure_or_rotate`, `ensure_or_rotate_admitted`, `rotate_if_epoch` (1330–1413), `token_ok` and `authorize_read` (1467–1506) cover the selected mode, token and read branches.
- `her/src/social_state.rs` — `candidate_keys`, `cancel_ledger_turns`, `cancel_ledger_turns_before`, `cancel_ledger_turns_with_filter` (3386–3510), `revoke_key_with`, `reconcile_policies` (3580–3682), `entry_targets`, `pending_revocations`, `record_targets` (3732–3786), `begin_access_change`, `forget_access_change`, `finish_access_change_with` (3832–3934), `finish_pending_revocations_locked`, `finish_pending_before_change_with` and `finish_pending_revocations_with` (4005–4240) cover selection, repair and retention.
- `her/src/social_state.rs` — `reset_conversation_with`, `clear_history`, `reset_projection`, `finish_clear_locked`, `recover_history_clear`, `reset_session` (2685–2862), `wipe_doc_for_global_reset`, `reset_all_v2_with`, `finish_committed_global_reset`, `recover_global_reset_with` (2903–3161) and `settle_global_reset_inbound_with_hook` (3196–3219) cover markers, replacement and cleanup.
- `her/src/conversation_state.rs` — `Conversation::new_with_config`, `rotate_token` (1052–1083, 1169–1173), `SocialDocument::rotate_all_tokens`, `replace_all_with_reset` (1454–1469), `ConversationState::update_existing`, `ensure_or_rotate_agent_token` (1586–1602, 1661–1675), `published`, `read_document`, `read_optional_document`, `pending_clear_document` and `write_console_document` (1708–1772).
- `her/src/backup.rs` — `runtime_inventory` (1833–1853) and `create_snapshot` (2017–2037) include state JSON and reject either reset notice during the pre-restore backup.
- `her/src/restore.rs` — `writer_gate_shared`, `writer_gate_exclusive` (453–503), `quiesce` (707–743), `stop_and_replace`, `apply_with_staged_memory`, `reconcile_conversations` (1089–1470) and the refusal or rollback handoff in `execute_with` (1580–1655).
- `her/src/harness/store.rs` — `Store::unfinished` (620–634) and `revocation_sessions` / `read_sessions` (751–776) distinguish the archive generation from the current key and token inventory.
- `her/src/turn_ledger.rs` — `apply_reset_in_tx`, `clear_held_on_reset` (453–501), `record_reset`, `record_session_reset`, `record_global_reset`, `try_latest_global_reset`, `record_reset_why` (1198–1333), `snapshot_live`, `restore_live_snapshot` (1860, 1970–2220), `Recorder::begin_record_checked`, `try_cancel_revoked`, `end_inner`, `unknown` (2715–2742, 2833–2961) and `blocking_turn_for` (3179–3200).
- `her/src/harness/store/verbatim.rs` — `clear_epoch` (406), `reset_in_tx` and `global_reset_in_tx` (465–519) supply the history commit boundary.
- `her/src/inbound.rs` — `pending_for_clear` (1008) and `Journal::settle_for_global_reset_inner` (1588–1642) cover clear preflight and the old inbound event.
- `her/src/turn_engine.rs` — `run_chat` (1297–1314) and `begin_ledger_turn` (1361–1521) can publish a fresh turn before `her/src/harness.rs` takes its owner lock in `admit_with_delivery` (1874–1889), which matters for `resolve_reset` and `resolve_interrupted` (2166–2187).

## Scope, bounds, and assumptions

- **One key.** Start with an explicitly allowed conversation, a sent first wake and either no turn or one open turn with one held input. The proposed change removes access in a companion mode with implicit admission disabled. A successful mode change between companion modes preserves this access decision. Only its social write is observable here.
- **One pending entry.** `none`, `intent` and `target` mean absent, saved before/after policies and saved target key respectively. Publication changes `allowed` independently. The attempt's error flag is volatile. Even a failed ledger write can be followed by token rotation and cancellation. An unpublished change can be withdrawn, while an interrupted change can be retried against its saved policies. A later policy edit first finishes outstanding repair.
- **Epochs.** `e1` denotes the original token, `e2` any fresh successor and `none` an absent conversation after a whole reset. Each rotation mints a fresh token even when both sides display a successor. `retiredReplacement` remembers a revocation against a successor. Only the original turn's conditional rotation tests its epoch. The two initialization fields model the sent first wake and presence of a legacy handover.
- **Restore.** One state-including archive brings back a target saved by an interrupted pre-publication retry, an allowing policy, both initialization fields and an unfinished turn with a retained ID. The fixture precedes any ledger reset. The retained backend either conflicts or matches the archive's harness backend. In the matching case the social token may already be newer than the archived session. `binding` describes this comparison during reconciliation and disappears on return. The conflict trace ends at the error handed to rollback.
- **One administrative cutoff.** Choose ordinary session reset, clear with an existing projection, or whole reset. A missing or different SQL nonce is equivalent to no matching commit. A clear publishes and removes its notice in one write. A whole reset publishes the top-level nonce and `wiped: true` together, retaining a fresh conversation only for sticker liabilities. Readers check the bit. The matching nonce follows from the writer in these traces. Global settlement handles one prior inbound event, separate from the held ledger row.
- **One indivisible step** is one visible file replacement, SQLite commit, failed operation or control decision. Unobserved work inside a gate is folded into the adjacent action. The stopped restore prefix through live ledger replacement is one observation because the participating writers are excluded. Rotation and pause are separate writes. Crashes outside restore lose the caller and its errors, preserving durable facts. An idle state permits a retry, a reset or a sampled successful read. Read success ends that observation.
- **Concurrency.** The interaction lock serializes policy changes, repair, mode changes and the locked reset paths. The social gate is released between revocation operations and before the local turn scan. A fresh, admitted turn may commit in that gap after local publication or before whole reset cleanup when no earlier turn blocks it. The local scan models an available turn owner lock. Crashing before the scan also covers the unchanged ledger outcome of a skipped cancellation.
- **Excluded.** Multiple keys or simultaneous reset requests, history-only projections, malformed records, finalization claims, new wake claims, stop callback delivery, affinity state, implicit-policy fences, restore crashes and rollback internals, and failures inside atomic writes. Assume successful preflight, inventory and auxiliary writes except for the modeled failures. This is a safety check with no retry fairness assumption.

## Reading results and distinguishing bugs from model drift

Run `/statechart` and read the shortest trace alongside the covered functions. Check all enum values, both outcomes of a committed whole reset, and each retained-error branch. A clean result covers only the configured properties. Check these stronger expectations separately in the graph.

- **Late local cancellation (`ResetCutoff`, TLC-confirmed at `34a298c8`).** Follow `SessionReset` → `PublishLocal` → `BeginFresh` → `SweepLocal`. The local scan runs after releasing the social gate and applies no cutoff sequence, cancelling the newer turn before its handler acquires ownership. The same window follows a normal clear. Pending access alone does not block either reset path.
- **Replacement retirement (diagnostic witness).** Follow `PrepareAccess` → `Crash` → `RetryAccess` → `RecordTarget` → `Crash` → `ModeRotation` → `RetryAccess` → `RecordTarget` → `FenceAccess` → `InvalidateCurrent`. The saved key can reach a successor and clear its initialization. `retiredReplacement` is intentionally left as a diagnostic witness rather than a hard invariant at `34a298c8` because `her/src/access_pending_tests.rs` (146–166) explicitly expects key-based pre-publication retry before epoch-bound repair exists; promote `~retiredReplacement` once epoch-bound repair lands.
- **Restored initialization (diagnostic witness).** Follow `RestoreArchive` with an older session → `RotateRestored` → `PauseRestored` → `RetryAccess` → `RecordTarget` → `FenceAccess` → `InvalidateCurrent`. Restore itself preserves the flags during rotation. The subsequent key-only retry can erase both. A key or backend disagreement instead goes to `RefuseRestore`.

At this revision the access and global reset implementations are in `social_state.rs`. There is no durable outage epoch list, repair completion tag, archive access lease or general pending-access check. Do not infer those protections from a green result.

If Rust permits the trace, report the exact steps and harm without weakening the property. If a lock, branch or transaction forbids a step, correct the model and rerun. A tool error leaves the result unknown.

## Keeping the sync commit honest

Before advancing the sync commit, compare every action and guard with the new source, including lock lifetimes, field preservation and the SQL commit points. Rerun `/statechart`, record the measured baseline and enum coverage, then check each fault separately in a scratch copy.

- `RepairBeforeRemoval` — remove `~failed` from `ForgetAccess`.
- `RestoreChecksIdentity` — remove `binding # "bound_conflict"` from `RotateRestored`.
- `OnlyPublishedReads` — remove `Published` from `AuthorizeRead`.
- `ClearFollowsCommit` — change the `UndoMarker` guard to `boundary # "global"` so a committed clear can roll back.
- `BoundaryDropsHeld` — replace `held' = FALSE` with `UNCHANGED held` in `SessionReset` to defer deletion past commit.
- `ResetCutoff` — in a scratch copy scoping `ResetCutoff` to `boundary = "global"`, use `turn' = IF Open THEN LocalEnd ELSE turn` in `SweepGlobal` to prove the global arm independently of the baseline local-reset failure.
