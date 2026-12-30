---
name: verify-outbound-interactions-tla
description: "Model-check HER multi-item send batch attribution, group mute episodes, sticker reservation settlement, feedback publication, and owner interaction mailbox with TLA+."
---

# Verify outbound interactions

Sync commit: 6e2795e2

Choose the model for the changed Rust boundary. In `model/`, use its same-named `.tla` and `.cfg` together with TLC 2.19. Use the matching `.view.mjs` with /statechart to inspect traces. Each label includes the full valuation. Keep evidence and modified copies outside the checkout.

1. Recheck the anchors against the working revision. Start with the complete strict configuration, including deadlock checks.
2. Record the first failing transition and replay it against the Rust paths below. A first failure can hide others. In scratch, check each property separately with TypeOK and explore the full graph with TypeOK for reachability, deadlocks, depth and state counts. Keep every strict check in the shipped configuration.
3. Check that all `Next` actions fire, including terminal `Done`. Measured baseline at `6e2795e2` (WSL TLC 2.19, `CHECK_DEADLOCK TRUE`, all 5 models deadlock-free with 0 unfired `Next` actions; 26/26 isolated holding-invariant mutations caught, 0 missed):

| Model | Strict gen / dist / depth | Full `TypeOK` gen / dist / depth | `NoDeadlock` | `Next` coverage (excl. `Init`) | Holding | Broken (shortest steps) | Mutations |
| --- | --- | --- | --- | --- | --- | --- | --- |
| `SendBatchAttribution` | 90 / 78 / 8 | 6,539 / 3,722 / 25 | pass | 17/17 non-`Done` + `Done` (696) | `TypeOK`, `ExclusiveBatchClaim`, `ConfirmedPrefixPreserved`, `UniqueHistoryEvidence`, `IntentCrashSafety`, `NoDeadlock` | `QuotaConservation` (7), `ExactAttribution` (15) | 5/5 caught |
| `GroupMuteEpisodes` | 11,890 / 2,188 / 13 | 11,890 / 2,188 / 13 | pass | 9/9 non-`Done` + `Done` (31) | 7/7 hold | none | 6/6 caught |
| `StickerReservationSettlement` | 260 / 190 / 5 | 4,139 / 1,814 / 13 | pass | 12/12 non-`Done` + `Done` (134) | `TypeOK`, `ReserveBeforeEffect`, `ExactSettlement`, `IncompleteSyncPreservesEntries`, `NoDeadlock` | `LocalEditsSurviveRefresh` (4), `NoQuotaResetEscape` (6) | 4/4 caught |
| `FeedbackPublication` | 37 / 34 / 3 | 10,284 / 5,694 / 24 | pass | 9/9 non-`Done` + `Done` (326) | `TypeOK`, `RetryReauthorizes`, `SingleChargePerRequest`, `ClearAndAppendSerialize`, `NoPrematureNotice`, `NoDeadlock` | `QuarantinePreservesEvidence` (2), `AuthorityAtAppend` (5) | 5/5 caught |
| `OwnerInteractionMailbox` | 4,638 / 1,754 / 9 | 32,108 / 9,308 / 19 | pass | 13/13 non-`Done` + `Done` (367) | `TypeOK`, `OneMailboxOwner`, `ReplyIdentity`, `ApprovalCannotBecomeOrdinaryText`, `SingleUseGroupApproval`, `RestartDoesNotResumeLostContinuation`, `NoDeadlock` | `ExpiredMeansClosed` (8) | 6/6 caught |
4. Try the scratch mutations independently. Revisit the abstraction if a targeted mutation survives or a trace relies on an impossible input.

These are finite safety checks in one selected runtime. Gateway outcomes and time changes are inputs. A step represents a call, a protected section, a publication or an environmental event. Local bookkeeping in the same step records what that boundary observed. No fairness, eventual delivery, real network, process launch or production data is required. Unless mentioned, use well-formed stores, fresh identities and successful I/O. No modeled endpoint takes an expectedRevision argument.

Shared boundaries in `her/src/conversation_state.rs` are update_document 1687, update_document_locked 1696, write_console_document 2080 and acquire 2178. The social gate spans read, mutation and publication. In `her/src/runtime.rs`, try_authority_gate 1139, authority_gate 1148 and write_atomic_from 1172 serialize social, configuration and mode replacement with transport authority. In `her/src/recorded_send.rs`, guarded_submission 46 holds authority through the last check and transmission. Response handling occurs after release.

## SendBatchAttribution

**Bound and steps.** One process, two turns with distinct epochs, two two-item text batches, one original run, one resume and a competing claim. A uses slots 1 and 2, B uses 3 and 4. Each pair stands for Rust indices 0 and 1. B is folded prior input. The initial mode selects another key, a normal prior batch, a recent unresolved competitor or a colliding reservation timestamp. Rows applies the key, epoch and inclusive time filters. A missing token ends preflight. A wrong key or epoch ends resume after folding.

The original starts inside the send chain, reserves quota, claims, appends intent, then logs each attempt before transmission. A stopped suffix is cancelled one index per write. Crash drops volatile claims and keeps the last complete fold, including the case of an EOF-truncated next line. An attempt alone remains uncertain. A partial line is separated from later appends. Resume claims before the chain and verifies uncertain indices before planning. Verify records a candidate separately from RecordProof. Assume immediate history was unavailable and at most one identified matching message is visible on resume, dated late enough for both identical items. The other batch's unresolved attempt is inside 24 hours. All direct confirmations have distinct IDs.

The settlement sample uses cancellations, no protected sticker stamp and a distinct retry timestamp. Labels on numeric slots track provenance only. Original settlement follows chain release, while resume retains the chain through settlement. No other chain user writes in this interval. Restrict the model to valid text intents, two phases of reservation and one crash. Exclude forwarding, revision supersession, history projection retries, single-item voice fallback and whole-turn recovery.

**Source anchors**

- `her/src/send_outbox.rs` append_record 79, resendable 115, merge_record 134 (forward identifiers only), fold_batch 309, fold_matching_batch 314, claim_batch 425 and BatchClaim::drop 431. `her/src/runtime.rs` parse_evidence_jsonl 258 and append_bytes_inner 916, especially 958–983.
- `her/src/recorded_send.rs` begin 246, resume 292, append 328, attempt 343, confirm_from_history 408, settle 434, confirmed_since 528, other_unresolved_recent 564 and history_evidence_with_excludes 591.
- `her/src/console_agent.rs` execute_send 1119, chain 1133, reservation 1247–1261, intent 1295–1299 and settlement 1329–1343. `her/src/console.rs` reserve_send_quota_with_init 6057, release_reserved_times 6123, finish_send_batch 6184, run_send_items 6401, resume_send_batch 6573 and send_message_inner 6777. The helper permits an absent expected epoch, but both text callers pass Some. Refund precedes the epoch mismatch return at 6217–6223.
- `her/src/console_send_guard.rs` admit_in_scope 24 and repeat counting 151–164. `her/src/settings/registry/send.rs` REPEAT 40 defaults to two. `her/src/turn_ledger.rs` batches_of_turn 3531. `her/src/turn_recovery.rs` sends_of 911 uses that projection. reconcile_outbox_with_state 1483 advances the maintenance checkpoint after successful history recovery and supplies no gateway proof.

**Properties and harm**

- **TypeOK** Keep item states, claims and counts valid so an impossible plan cannot hide a bad retry.
- **ExclusiveBatchClaim** Only one runner may own the batch so racing callers cannot both resend it.
- **ExactAttribution** Match evidence to its actual conversation, turn, batch and index so one delivery cannot falsely complete another item.
- **ConfirmedPrefixPreserved** Never attempt a confirmed item again so retrying the suffix cannot duplicate the prefix.
- **UniqueHistoryEvidence** Use a gateway message at most once so one observation cannot clear two uncertainties.
- **QuotaConservation** Refund only unused reservations of this batch so a cancellation cannot remove another send's charge.
- **IntentCrashSafety** Keep unsent plans distinct from attempted items across a crash so replay cannot assume possible delivery was harmless.

**Expected witnesses**

- **ExactAttribution** fails when both identical items are uncertain and only the second arrived. The first verification takes the sole matching message. The exclusion prevents a second use but cannot identify which index actually sent it.
- **QuotaConservation** fails in collision mode. B's earlier slots share A's millisecond. Cancel A and settle. The first matching position belongs to B. The aggregate count can still be correct despite the provenance error.

## GroupMuteEpisodes

**Bound and steps.** One admitted group starts with an active personal, whole-group or combined restriction and episode 1 claimed. One sequence snapshot and parsed refresh race one personal notice, learned refusal or whole-group invalidation. A timed personal mute can reach its exact end. Unknown represents the indefinite sentinel. A missing field keeps its prior dimension. Exemption and a readable group lift both yield false. A readable zero with group evidence may clear an unknown personal restriction. Relearning after that clear suppresses a new episode in this horizon.

Apply is one gated file update. The notification attempt is outside it. ClearClaim rereads both revisions under the gate. Flush models the gated recheck and claim, with one failed completion awaiting cleanup at a time. Restart loses volatile notification work and an outstanding query, leaving persisted claims intact. ResetConversation projects a separate social reset. This checks claim ownership, excluding eventual notification, invalid-file repair, subsequent blind refresh cycles, queue overflow and voice dispatch.

**Source anchors**

- `her/src/group_mute.rs` effective 51, gate 70, change_from_notice 107, apply_at 128, clear_notice_claim 221, record 270, note_whole_group_notice 295, on_self_notice_at 307, flush_pending_notices 328, parse_refresh 392, seq_of 401, mark_deferred_notice_retry 447 and refresh_batch 569 (sequence read before requests at 611–618).
- `her/src/live_bridge.rs` mute_group_admitted 903, push_pending_mute 983, pending-event drain 2189–2243 and notice flush 2245. UnreadableRefusals::flush 1032 counts unrelated refusals. `her/src/social_state.rs` reset_projection 2968 and reset_session 3023 operate on conversation state.

**Properties and harm**

- **TypeOK** Keep time, observation and revision values within their domains so impossible episodes cannot appear.
- **IndependentRestrictions** A whole-group lift or exemption alone must preserve personal restrictions so a muted bot cannot resume early.
- **FreshObservationWins** Reject a stale refresh so it cannot replace a newer ban or lift.
- **UnknownDurationPreserved** Time alone cannot end an indefinite ban, preventing invented expiry.
- **EpisodeNotificationIntegrity** An old failed notice cannot change a newer claim and trigger duplicate alerts.
- **ResetIndependence** Resetting the conversation must leave both restrictions intact so a reset cannot evade a mute.

All six checks are expected to hold. To exercise stale cleanup, lift the first restriction, create episode 2 and then fail episode 1's notice.

## StickerReservationSettlement

**Bound and steps.** One conversation, two identities, one hourly slot and two operations ordered by admission. Run the shared quota logic separately for agent collection, console collection, agent sending and a send missing its token. Collection without a header skips the epoch test and still reserves. Sending without a token stops before fetching. New admitted calls have current credentials. The final transport guard checks a matching nonrevoked pending ID. A failed fetch or definite refusal releases it. A possible or confirmed effect retains its original timestamp. A later reservation after one hour prunes expired entries. A delayed retained settlement can use the old fallback time without removing the replacement ID.

Reset represents publication of the replacement social document. Pending IDs survive revoked. A global reset may drop an empty conversation, and subsequent calls assume a conversation exists again. Spent tracks the numeric windows used in admission. The protected send list prevents ambiguous text refunds and does not enter those counts. Confirmed sends settle in the social update, other paths use standalone settlement. Exclude abandoned-release cleanup, failed social commits and generic outbox evidence.

The library case isolates two QQ stickers and a response containing only the first. Model nonempty remote descriptions, one successful note and one remark alias. The remark gateway call and local save are separate. Merge rereads under the sticker lock after fetch. Completeness is the implementation's count comparison. Exclude malformed entries and unreported upstream truncation.

**Source anchors**

- `her/src/sticker.rs` normalize 42, apply_note 182, merge 277 (description 331, note 332, pruning 357), mutate_for_runtime 406, acquire_sticker_mutation_gate 421 and sync_for_runtime 472.
- `her/src/console.rs` handle_collect_sticker_with_fetch 4389, reserve 4448, fetch 4509, guarded add 4537 and settlement 4593. handle_stickers_note 4705, handle_sticker_alias 4763 and handle_stickers_remark 5626 (gateway 5666, local mutation 5685–5694).
- `her/src/console.rs` handle_send_sticker_selected 5111, handle_send_sticker_selected_with_fetch 5122, token check 5166, reserve 5242, guarded submission 5358, response 5372, social settlement 5536 and fallback 5592. require_sticker_reservation 5839, sticker_pending_counts 5849, reserve_sticker_quota 5863, settle_sticker_quota 5883, apply_sticker_settlement 5900, settle_sticker_quota_best_effort 5959, collect_sticker_guard 5966 and guarded_qq_submission 6011.
- `her/src/social_state.rs` preserve_reset_sticker_liabilities 2936 and reset_projection 2968. `her/src/social_state/global_reset.rs` replacement 186 and run 211, publication 281. `her/src/conversation_state.rs` new_with_config 1080 initializes empty sendTimes at 1098.

**Properties and harm**

- **TypeOK** Keep IDs, windows and library phases valid so a fabricated reservation cannot mask a bug.
- **ReserveBeforeEffect** Reserve before fetching and require the live unrevoked ID at submission so work cannot skip admission.
- **ExactSettlement** Remove only the caller's pending ID and retain only its own charge so a late completion cannot spend or release a replacement slot.
- **NoQuotaResetEscape** Preserve pending and still chargeable usage through either reset so a fresh session cannot bypass the limit.
- **IncompleteSyncPreservesEntries** Retain unseen stickers after a truncated fetch so a partial list cannot cause deletion.
- **LocalEditsSurviveRefresh** Preserve saved notes and remarks against an earlier fetch so concurrent edits do not silently disappear.

**Expected witnesses**

- **NoQuotaResetEscape** fails after a retained settlement followed by either reset before the hour ends. The replacement omits the counted sendTimes or stickerCollectTimes entry, freeing a slot early.
- **LocalEditsSurviveRefresh** fails when FetchList sees the old description, ChangeRemark and SaveRemark finish, then Merge replaces the saved description. The local note survives.

## FeedbackPublication

**Bound and steps.** Two submissions have passed initial checks. Request 1 is an agent, request 2 is an agent or an authenticated console caller without the agent header. Include one console clear, one initially valid empty or damaged store, one authority withdrawal and one transient read, rename or precommit write failure, giving at most two attempts per operation. Both posts are eligible for owner notification and the rate table has room.

Acquire represents both feedback locks. Agent authorization obtains the nonblocking authority guard through the write. A console post receives no such guard. Each retry reacquires the feedback locks and runs the closure again. The per-request charge survives release. ReadLocked includes the damaged-read rename, which may survive a later write failure. Publish is replacement. CheckTarget records the independent postcommit check and releases guards. Request 1 may fail that check without retry. Notify uses successful returns even if a later clear has removed the entry. Exclude limiter window rollover, list eviction, external writers and alert transport.

**Source anchors**

- `her/src/feedback.rs` acquire 36, retry_feedback 58, quarantine_once 73, read_locked_once 101, write_locked_once 129, append 152 (closure 160–170), clear 174 and allow 211.
- `her/src/console_feedback.rs` clear 27 and post_inner 48, optional header 65, per-request state 81–82, authority 93–111, charge 112–118 and notification 125–127. `her/src/console_front.rs` route policy 406–410 and v2_agent_global_gates 2144. `her/src/console.rs` dispatch 9055–9065.
- `her/src/runtime.rs` write_feedback_once 1255, staged commit 1282, directory sync exception 1288 and fatal final target check 1299.

**Properties and harm**

- **TypeOK** Keep operation IDs, counters and storage phases in range so invalid retry histories cannot pass as evidence.
- **AuthorityAtAppend** Require a current agent guard for every append so a writer cannot publish without agent authority.
- **RetryReauthorizes** Check an agent again on retry so a withdrawn grant cannot be reused.
- **SingleChargePerRequest** Charge each admission at most once so storage contention cannot exhaust a session's allowance.
- **ClearAndAppendSerialize** Match the ordered file contents to the serial publication order so a clear cannot resurrect or lose a concurrent post.
- **QuarantinePreservesEvidence** Keep damaged bytes in place or in a backup so replacing the list cannot destroy diagnostic evidence.
- **NoPrematureNotice** Require a committed and successfully checked entry before notifying the owner so a failed write cannot be reported as saved.

**Expected witnesses**

- **AuthorityAtAppend** fails when request 2 uses the authenticated console path. It can publish without agent authority. This is a difference between the strict requirement and console policy, with no implication of unauthenticated access.
- **QuarantinePreservesEvidence** fails when clear publishes an empty array over the damaged store before any read. Append would quarantine the same bytes first.

## OwnerInteractionMailbox

**Bound and steps.** One live hub, two owners, one question and one immutable reviewed group operation in either order. Reserve holds the closed-agent gate and the slot mutex. Confirm requires completed delivery and publishes the snapshot under the mutex before opening. Owner-private text has no caller-supplied request ID. ReadSlot captures the open lease before waiting. Answer checks current ownership, the same request and expiry under the gate and mutex. Deferred approvals carry sender and mode stamp. Only matching lowercase commands decide the preview. Wrong IDs and mixed case remain commands. One pending ingress may span retirement and a new reservation.

Owner change stands for invalidating the old owner binding. Hold mode, session generation and live turn fixed otherwise. Interrupt separates the inner timer, explicit cancellation and turn deadline. Take can leave display data on cleanup failure. Crash loses live handlers, and Start clears display before serving again. The group worker rechecks authorization before the send and at handoff. Assume approved group policy, unchanged message and no new lease while that worker runs. Bound restart to one live-slot crash. Exclude persistent reminder decisions, timeout notice delivery, downstream turn execution and transport retries.

**Source anchors**

- `her/src/harness/interactions.rs` verified_current 106, owner_verified 124, pending_view 162, Mailbox::start 242, answer 249, answer_deferred 253, answer_checked 269, reserve 333, confirm_delivery 366, take 379, group_send 427, wait 484, deliver 547 and wait_for_reply 582.
- `her/src/closed_agent.rs` pending_view 71 and Hub::start 123. `her/src/schedule.rs` is_approval_command 1724 and resolve_owner_approval_command 1734. `her/src/chat.rs` approval_reply_guard 198, reminder routing 1655–1666 and mailbox consumption 1686–1733.
- `her/src/console_agent.rs` approved_group_pre_send_guard 650 and execute_send 1184–1191 (function starts at 1119). `her/src/console.rs` send_guard_for 6321 and guarded submission 6493–6496.

**Properties and harm**

- **TypeOK** Keep request, owner, reply and worker values valid so an invalid lease cannot look like an answer.
- **OneMailboxOwner** Reserve only an empty slot so a second interaction cannot displace a waiter.
- **ReplyIdentity** Accept only the captured open request for its current owner and match a decision ID so a delayed reply cannot decide another request.
- **ApprovalCannotBecomeOrdinaryText** Keep consumed commands out of chat and question answers so an approval cannot double as user input.
- **ExpiredMeansClosed** Prevent continuation after cancellation, expiry or owner change so a stale choice cannot drive more work.
- **SingleUseGroupApproval** Send the exact reviewed operation once at most so consent cannot be transferred or replayed.
- **RestartDoesNotResumeLostContinuation** Never restore a lost waiter from display data so stale UI cannot create authority.

**Expected witness**

- **ExpiredMeansClosed** fails when an open question accepts text, the inner timer expires, then Take returns the accepted answer. The accepted state wins over the interrupt at 593–597. The tests in `her/src/harness/interactions.rs` at 817, 831 and 858 explicitly preserve accepted replies. This witness concerns waiter continuation. Group transmission still rechecks cancellation, owner and the turn deadline.

## Scratch mutations

Use a fresh copy for each line. Substitute the literal left substring once with the right substring on that line. Check the named property with TypeOK, or TypeOK alone for its own mutation. An unrelated baseline failure can otherwise hide the result.

### SendBatchAttribution.tla

- **TypeOK** `idx = 1 /\ attempted = {}` -> `idx = 4 /\ attempted = {}`
- **ExclusiveBatchClaim** `IF holders = {} THEN {3} ELSE holders` -> `holders \cup {3}`
- **ConfirmedPrefixPreserved** `items[i] \in Retryable}` -> `items[i] \in Retryable \cup {"confirmed"}}`
- **UniqueHistoryEvidence** `origin # 0 /\ evidence = {}` -> `origin # 0`
- **IntentCrashSafety** `![2] = "pending"` -> `![2] = "attempt"`

### GroupMuteEpisodes.tla

- **TypeOK** `seq = 0 /\ seen = 2` -> `seq = 0 /\ seen = 4`
- **IndependentRestrictions** `p == IF keep THEN personal` -> `p == IF keep THEN "off"`
- **FreshObservationWins** `IF seen = seq` -> `IF seen <= seq`
- **UnknownDurationPreserved** `personal' = personal  \* clock only` -> `personal' = "off"  \* clock only`
- **EpisodeNotificationIntegrity** `IF rev = failed /\ noticed = failed` -> `IF noticed = rev`
- **ResetIndependence** `whole' = whole /\ personal' = personal` -> `whole' = FALSE /\ personal' = personal`

### StickerReservationSettlement.tla

- **TypeOK** `hour = 0 /\ stamp =` -> `hour = 2 /\ stamp =`
- **ReserveBeforeEffect** `IF i \in pending \ revoked` -> `IF i \in pending`
- **ExactSettlement** `pending' = pending \ {i}` -> `pending' = {}`
- **IncompleteSyncPreservesEntries** `IF complete THEN {1} ELSE library` -> `IF complete THEN {1} ELSE {1}`

### FeedbackPublication.tla

- **TypeOK** `stage = "free" /\ revoked` -> `stage = "idle" /\ revoked`
- **RetryReauthorizes** `![gate] = @ + 1] ELSE checks` -> `![gate] = 1] ELSE checks`
- **SingleChargePerRequest** `IF charges[gate] = 0` -> `IF charges[gate] < 2`
- **ClearAndAppendSerialize** `snapshot' = disk` -> `snapshot' = <<>>`
- **NoPrematureNotice** `(verified \cap Posts) \ notices` -> `(finished \cap Posts) \ notices`

### OwnerInteractionMailbox.tla

- **TypeOK** `owner = 1 /\ bound = 1` -> `owner = 3 /\ bound = 1`
- **OneMailboxOwner** `worker = "idle" /\ slot = 0` -> `worker = "idle" /\ slot \in 0..2`
- **ReplyIdentity** `matches == slot = peek /\ status = "open"` -> `matches == status = "open"`
- **ApprovalCannotBecomeOrdinaryText** `forward == input = "text"` -> `forward == TRUE`
- **SingleUseGroupApproval** `Append(sent, Group)` -> `Append(sent, Question)`
- **RestartDoesNotResumeLostContinuation** `slot' = 0 /\ status' = "empty"  \* startup` -> `slot' = display /\ status' = "empty"  \* startup`
