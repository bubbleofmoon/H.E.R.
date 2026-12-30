---
name: verify-voice-delivery-tla
description: "Model-check HER's outgoing speech, forward delivery and text fallback with TLA+. Use when changing voice admission, the transcription listener boundary, group mutes, send guards, forward rejection classification, history proof or Chat failure notices."
---

# Verify voice delivery and text fallback (TLA+)

Follow one group reply from admission through its gateway result and, if requested, one replacement text item. Check what can change while a caller waits for the send chain, writes an attempt or switches to text.

## Plain-language property and harm

- **FallbackRequiresDefiniteFailure** allows replacement text only after failed synthesis or a definite technical refusal, with a saved format rejection required for a forward, so a recipient cannot get a duplicate or a message the gateway denied.
- **GuardRefusalPreserved** keeps a local refusal from starting replacement delivery or raising a technical failure notice, so cancellation cannot be mistaken for an outage.
- **NoMutedDispatch** forbids submitting audio, forwarded messages or replacement text while a recorded mute is active, so the bot respects the group's restriction.
- **AuthorityAtDispatch** requires permission to remain current at handoff, so a pause or withdrawal cannot be overtaken by a queued reply.
- **LostReplyNeedsProof** leaves a lost reply unverified until one unclaimed history match proves delivery, so an uncertain message is neither repeated nor falsely reported as delivered.
- **AdmissionAndBudget** requires admission before speech generation, quota for each applicable send and a confirmed voice delivery before charging, so blocked content cannot be spoken and failed audio cannot consume a voice slot.

## Tool choice

Use **TLA+ / TLC** via `/statechart` to explore the order of guard checks, independent state changes, durable writes and gateway calls. Keep charts and reports in a scratch directory outside the checkout.

- Spec — `.agents/skills/verify-voice-delivery-tla/model/VoiceDeliveryFallback.tla`
- Config — `.agents/skills/verify-voice-delivery-tla/model/VoiceDeliveryFallback.cfg`
- View — `.agents/skills/verify-voice-delivery-tla/model/VoiceDeliveryFallback.view.mjs`

## Coverage record

- **Sync commit:** `34a298c8` (`her/verify-skills`)
- **Baseline and deadlock freedom** — Full `TypeOK` exploration: 34,008 generated, 20,100 distinct, depth 22, `NoDeadlock: PASS`, `TypeOK: PASS`. Via `/statechart`: the generated bug-path chart draws 21 states and 18 arrows (over the chart budget). `LostReplyNeedsProof` and `AdmissionAndBudget` pass; 4 strict invariants fail on `34a298c8` code:
  - `GuardRefusalPreserved` (4 steps): Chat `RecordMute` → `Admit` → `BeginItem` → `Finish` requests a failure notice after a local mute block.
  - `FallbackRequiresDefiniteFailure` (5 steps): Voice `Admit` → `Synthesize` → `LosePermission` → `VoiceGuard` → `DecideFallback` enters text fallback after permission withdrawal.
  - `NoMutedDispatch` (6 steps): Mimic forward `Admit` → `BeginItem` → `PassGuard` → `RecordMute` → `WriteAttempt` → `Dispatch` submits after mute onset.
  - `AuthorityAtDispatch` (6 steps): Mimic forward `Admit` → `BeginItem` → `PassGuard` → `LosePermission` → `WriteAttempt` → `Dispatch` submits after permission withdrawal (and disabling `sendVoice` between `VoiceGuard` and `Dispatch` is also reachable in 7 steps).
- **Enum and reason reachability** — 85/85 declared enum, boolean and item-state probes reachable (59 via transitions, 26 satisfied in `Init`, 0 unreachable).
- **Mutation results** — Both passing invariants caught: `LostReplyNeedsProof` (7 steps) and `AdmissionAndBudget` (1 step). Already-failing invariants are non-vacuous by their baseline traces; scratch mutations also produced distinct witnesses for `NoMutedDispatch` (6 steps, `RecordMute` before `PassGuard`) and `AuthorityAtDispatch` (6 steps, `LosePermission` before `PassGuard`), while `FallbackRequiresDefiniteFailure` (5 steps) and `GuardRefusalPreserved` (4 steps) hit the shorter baseline trace first.

### Covered files and functions

Line numbers refer to the sync commit. The contracts are in `docs/agents/media-transport.md` (72–83, 90) and `docs/agents/social-state.md` (35–38).

- `her-voice/src/lib.rs` (1–5) exports the transcription modules. `her-voice/src/server.rs` covers `ServerHandle::start`, `shutdown`, `stop_inner` (254–295), `accept_loop` (325–361) and `handle_connection` (625–652). `her-voice/src/engine.rs` defines `SttEngine::is_ready` and `transcribe_structured` (109–116). `ObserveListener` samples a ready health response, saturation at 16 workers or listener shutdown before admission. Outbound steps never consult this observation.
- `her/src/voice_delivery.rs` covers `send_voice_tool_enabled` (324), `admit_ai_voice` (1520–1592), `say_voice` (1750–1976), `send_voice_core` (1067–1127), `reserved2_voice_guard` (1035–1065), `send_processed` (1133–1217), `commit_budget` (1129) and `tts_fallback_to_text` (1718–1743). `Admit`, `Synthesize` and `VoiceGuard` separate the entry check from the late check under the send chain.
- `her/src/voice_tts.rs` covers `is_opted_in` (97–105), `GptSoVitsClient::synthesize` (140–189), `http_failure` (191–204) and `record_event` (296–298). The outbound service accepts a separate speech request. A valid inspected clip, timeout and HTTP 401 or 403 represent `ready`, `synth_failed` and `auth_rejected`. All non-200 responses take the same `TtsFailure::Refused` branch. This service refusal differs from a conversation denial. The failure event goes to the run log.
- `her/src/voice.rs` covers `budget_check` and `budget_commit` (939–959). `her/src/console_voice.rs` covers `ConsoleVoiceDelivery::check_mute` and `send_fallback_text` (21–38). `her/src/qq_tools.rs` covers the same methods on `RuntimeVoiceDelivery` (1146–1163) and `say_voice_direct` (1166–1185). Both adapters route replacement text to the same console handler.
- `her/src/console.rs` covers `send_message_inner` (6638–6738), `mute_send_denial` (3421–3439), `say_voice_fallback_text` (6962–6996), `reserve_send_quota`, `reserve_send_quota_with_init` (5901–5987), `finish_send_batch` (6051–6171), `send_guard_for` (6188–6224) and `run_send_items` (6267–6386). `guarded_qq_submission` (5879–5897) is used here only for approved groups, which cannot take this forward path. Ordinary Mimic text calls `send_one_outcome` directly.
- `her/src/console_agent.rs` covers `execute_send` (1107–1179, 1227–1331), `try_forward_send` (686–1102) and `prepare_text_batch` (1460–1494). `her/src/console_reply.rs` covers `hold` (154–245). The Mimic forward reserves one slot, checks around the hold, writes the attempt and calls the gateway. A qualifying rejection releases the reservation and chain before text reacquires the chain and reserves its own slots. A revision supersedes the plan.
- `her/src/chat.rs` covers `reply_plan_with_audit` (779–805), `SendReport::record_cancellation` (841–847), `send_recorded`, `send_recorded_with_chain` and `send_recorded_inline` (869–1150), plus `worker_with_defer_counter` (1910, 2072–2138). Chat keeps the chain for the split, checks permission again after each attempt write and has no Mimic quota or pause check.
- `her/src/turn_engine.rs` covers `TurnEngine::run_chat` (1206–1231), `check_authority_probe` (1684–1711), `send_chat_text_probe` (2075–2112), `deliver_chat_reply` (2183–2273), `chat_delivery_outcome` and `deliver_reply_outcome` (2275–2341), `TurnProbe::check_media_stop` (3754), `ActiveTurn::probe` (3868) and `TurnOutcome::bridge_failure` (3913). `her/src/pipeline.rs` covers `outbound_secrets`, `configured_outbound_violation`, `outbound_violation` (115–145) and `is_cancellation_error` (256–273). `her/src/admin_alert.rs` supplies `notify_notice` (728–730).
- `her/src/recorded_send.rs` covers `send_chain` (36), `Recorded::begin` (231), `attempt`, `cancelled`, `superseded`, `confirmed_with_forward_ids` (328–387), `confirm_from_history`, `settle` (393–507), `confirmed_since`, `other_unresolved_recent`, `history_evidence_with_excludes` (513–620), `forward_ids_of_message`, `proof_matches_with_ob` and `history_text_matches` (628–721). The callers own the fallback decision.
- `her/src/onebot.rs` covers `split_message` (161), `is_mute_reply`, `is_mute_refusal`, `classify_send_reply_detail` (268–370), `send_record_outcome` (1161), `post_classified_outcome_detail` (1272), `send_one_outcome` (1363) and `send_forward_outcome` (1384). `her/src/forward_fmt.rs` covers `should_forward_long_reply`, `prepare_forward_parts` (483–534), `forward_node_digest` and `extract_forward_node_texts` (621, 635).
- `her/src/group_mute.rs` covers `effective` (51), `active`, `active_at` (82–89), `apply_at` (128–219), `record` (270), `on_self_notice_at` (307), `learn_from_refusal` (314), `parse_refresh` (392) and `refresh_batch` (569–620). `RecordMute` represents a personal ban or a current non-exempt whole-group refresh. A gateway mute refusal learns a personal mute of unknown duration only when no mute was active.
- `her/src/social_state.rs` covers `set_paused` (1250) and `rotate_if_epoch` (1396). `her/src/settings/store.rs` supplies `apply_checked` (3509) and `her/src/settings/registry/tools.rs` supplies `tool_enabled` (61). `LosePermission` represents pause or generation loss. `DisableVoice` turns off the live voice tool while text remains enabled.

## Scope, bounds, and assumptions

- **One indivisible step** is one observed branch, state publication, outbox operation or gateway handoff. The last successful check, attempt append, dispatch, outcome and history decision are distinct. Repeated successful checks with no intervening change collapse to the final check. The active batch claim and chain are implicit in caller order. Neither serializes mute writes.
- **Bounds** cover one canonical group, one primary item and at most the first fitting replacement part, with one mute onset, one permission loss and one possible voice switch change. The transcription observation is optional. Chat with an attachment carries a Stop probe. Voice fallback passes one canonical string with forwarding disabled. Only the forward callers split. A text attempt has independent settlement and never recursively falls back.
- **Inputs** assume a valid target, enabled speech and opt-in at entry, readable stores, successful staging on the audio success path, available forward author, passing duplicate and repeat checks, and fitting audited text parts. Initial audit refusal is explicit. Quota booleans summarize the applicable rate checks. Chat has no such reservation. Changes during synthesis are sampled before the next decision.
- **Outbox** retains the caller's result for each item. The three refusal labels split `NotCommitted` into technical, access (for example HTTP 403) and mute (result 120). A technical refusal can lack the format bit, for example a failed connection. Only the forward technical refusal varies outcome append failure. That failure leaves the durable attempt unresolved even though the caller knows the rejection.
- **Proof** samples one qualifying match, an already claimed match or no unique usable match. Unreadable history, competing recent attempts, missing IDs and ambiguous matches supply no proof. Live forwards pass empty expected IDs, so the match needs a usable unclaimed forward ID and matching fetched node digest. Voice needs a record segment and replacement text needs canonical equality. The saved unknown precedes any verified confirmation.
- **Outputs** record submission to the gateway and invocation of the Chat turn-failure notice. They do not promise receipt. The first local refusal remains visible even when the caller discards its reason. Private mute notices, content interception notices, rate limiting and speech diagnostics are separate.
- **Outside the bound** are library and operator voice sends, later parts, competing senders, expiry or lifting of mutes, unreadable mute storage (reads fail open), restart, operator retries, other persistence faults, failed cleanup and actual audio or network I/O.

## Reading results and distinguishing bugs from model drift

Use `/statechart` to read the shortest trace. Compare each transition with the named branch at the recorded commit. If the branch permits the trace, report the bug and retain the failing property. If code excludes a step, correct the mismatched guard, order or input abstraction and repeat the run. A clean run covers only these bounds.

Inspect these source paths even if another invariant stops the first run.

- A mute or token rotation can land between the last check and the gateway call. A mute learned from the response itself happens later and does not retroactively invalidate dispatch.
- The late voice guard maps a cancellation to `Failure::Plain`. Disabling only `sendVoice` can leave `sendMessage` available. Even when the text guard stops delivery, the original refusal has already entered fallback. A gateway access rejection also takes the general non-mute voice failure arm.
- An ordinary Chat withdrawal remains `GuardFailure::Refused`. Its wrapped error can miss the cancellation prefix test and request a failure notice. A media withdrawal becomes `Revoked`. A local Chat mute refusal can also reach the failure notice independently of the mute episode notice.

## Keeping the sync commit honest

Re-read the covered branches before moving the sync commit. Run the original configuration first. In scratch copies, isolate each invariant with `TypeOK` and compare its original trace with the deliberately changed trace. Check full enum reachability and deadlocks independently if a safety failure stops exploration. Record measured results, offending traces and the exact revision together.

| Property | Single-line scratch fault |
| --- | --- |
| `FallbackRequiresDefiniteFailure` | Remove `/\ formatRejected` from `ForwardEligible` so a connection failure permits splitting. |
| `GuardRefusalPreserved` | Remove `/\ ~MediaCancelled` from `BridgeFailure` so a revoked media turn requests a failure notice. |
| `NoMutedDispatch` | Replace the definition with `CanAttempt == authority = "allowed"` so an already visible mute passes the item check. |
| `AuthorityAtDispatch` | Replace the definition with `CanAttempt == mute = "unmuted"` so an already paused Mimic forward passes. |
| `LostReplyNeedsProof` | Use `ProofFound == evidence # "missing"` to let an already claimed match confirm delivery. |
| `AdmissionAndBudget` | Delete `ELSE IF ~room THEN "quota"` in `AdmissionError` so speech generation can start over budget. |
