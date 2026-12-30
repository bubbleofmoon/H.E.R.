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

Use **TLA+ / TLC** to explore the order of guard checks, independent state changes, durable writes and gateway calls. Keep charts and reports in a scratch directory outside the checkout.

- Spec — `.agents/skills/verify-voice-delivery-tla/model/VoiceDeliveryFallback.tla`
- Config — `.agents/skills/verify-voice-delivery-tla/model/VoiceDeliveryFallback.cfg`
- View — `.agents/skills/verify-voice-delivery-tla/model/VoiceDeliveryFallback.view.mjs`

## Coverage record

- **Sync commit:** `458fa401`
- Measured baseline at `458fa401` (WSL TLC 2.19): strict run stopped on `GuardRefusalPreserved` (1,131 generated, 860 distinct, depth 5). Full-graph `TypeOK`-only exploration: 64,432 generated, 32,388 distinct, depth 28 (above the 25,000 target budget, still completes in seconds), `NoDeadlock` pass, 24/24 non-`Done` `Next` actions fired plus `Done` stuttering (8,104 transitions), 0 unfired.
- Holding rules: `TypeOK`, `LostReplyNeedsProof`, `AdmissionAndBudget`, `NoDeadlock`. Isolated single-line mutations on holding rules: 2/2 caught, 0 missed (`LostReplyNeedsProof`, `AdmissionAndBudget`).
- Broken rules (shortest traces):
  - `GuardRefusalPreserved` (4 steps: `RecordMute -> Admit -> BeginItem -> Finish`).
  - `NoMutedDispatch` (8 steps: `Admit -> BeginItem -> PassGuard -> RecordMute -> WriteAttempt -> AcquireAuthority -> CheckDispatch -> Dispatch`).
  - `AuthorityAtDispatch` (8 steps: `Admit -> BeginItem -> PassGuard -> WriteAttempt -> AcquireAuthority -> CheckDispatch -> ExpireMedia -> Dispatch`).
  - `FallbackRequiresDefiniteFailure` (11 steps: `Admit -> Synthesize -> VoiceGuard -> BeginItem -> WriteAttempt -> AcquireAuthority -> CheckDispatch -> Dispatch -> ReleaseAuthority -> SettleReply -> DecideFallback`).

### Covered files and functions

All anchors refer to `458fa401`. See `docs/agents/media-transport.md:69,81–84` and `docs/agents/social-state.md:50–54`.

- `her-voice/src/lib.rs` (1–5) exports the transcription modules. `her-voice/src/server.rs` covers `ServerHandle::start`, `shutdown`, `stop_inner` (255–295), `accept_loop` (325–361) and `handle_connection` (524, 625–652). `her-voice/src/engine.rs` defines `SttEngine::is_ready` and `transcribe_structured` (109–116). `ObserveListener` samples a ready health response, saturation at 16 workers or listener shutdown before admission. Outbound steps never consult this observation.
- `her/src/voice_delivery.rs` — `send_voice_tool_enabled` (324–326), `admit_ai_voice` (1538–1610) and `say_voice` (1775–1834, 1934–2004) check the token, mode, service coverage, opt-in, mute, content and voice budget. `send_voice_core` (1073–1133) reaches `send_processed` (1139–1235) with a guard epoch (1953–1966). It runs `reserved2_voice_guard` (1038–1071) under the chain at 1148–1152 and under transport authority at 1189–1203. Confirmation calls `commit_budget` (1135–1137, 1213–1216).
- `her/src/voice_delivery.rs:1043–1069,1151,1197–1202,1969–2004` — late cancellation preserves 409 for a stale generation, pause or disabled tool and 403 for missing Mimic admission or mute. A failed cancellation append returns 503. `Failure::Cancelled`, `Refused` and unknown delivery stop. `tts_fallback_to_text` (1736–1768) rechecks the original epoch and live voice guard before calling the text adapter.
- `her/src/voice_tts.rs` covers `is_opted_in` (97–105), `GptSoVitsClient::synthesize` (140–189), `http_failure` (191–204) and `record_event` (296–298). The outbound service accepts a separate speech request. A valid inspected clip, timeout and HTTP 401 or 403 represent `ready`, `synth_failed` and `auth_rejected`. All non-200 responses take the same `TtsFailure::Refused` branch. This service refusal differs from a conversation denial. The failure event goes to the run log.
- `her/src/voice.rs` covers `budget_check` and `budget_commit` (939–959). `her/src/console_voice.rs` covers `ConsoleVoiceDelivery::check_mute` and `send_fallback_text` (21–38). `her/src/qq_tools.rs` covers the same methods on `RuntimeVoiceDelivery` (1146–1163) and `say_voice_direct` (1166–1185). Both adapters route replacement text to the same console handler.
- `her/src/console.rs` — `send_message_inner` (6777–6875), `mute_send_denial` (3553), `say_voice_fallback_text` (7101–7135), `reserve_send_quota` and `reserve_send_quota_with_init` (6034, 6057–6121), `finish_send_batch` (6184), `guarded_qq_submission` (6011–6030), `send_guard_for` (6321–6358) and `run_send_items` (6401, 6446–6510). Each ordinary text item rechecks generation, tool, participation, silence and mute after its durable attempt. Voice replacement uses `sendMessage` with forwarding disabled.
- `her/src/console_agent.rs` — `try_forward_send` (687, 806–860, 929–942, 1002–1022), `execute_send` (1119–1175, 1247–1262, 1299–1339) and `prepare_text_batch` (1472). The forward checks around `her/src/console_reply.rs:154–245` (`hold`), appends an attempt and rechecks via `guarded_qq_submission`. A saved format refusal with no active mute releases the forward reservation and chain. Text reacquires the chain and reserves again. A revision supersedes the plan.
- `her/src/chat.rs` — `reply_plan_with_audit` (791), `SendReport::record_cancellation` (853–859), `send_recorded` and `send_recorded_with_chain` (881–911), `send_recorded_inline` (913, 945–967, 1014–1078, 1120–1178) and `worker_with_defer_counter` (1973, 2189–2202). Chat keeps the chain across a split. The same submit closure checks the caller and mute before the attempt, then only the caller under authority.
- `her/src/turn_engine.rs` — `run_chat` (1221), `check_authority_probe` (1714–1740), `send_chat_text_probe` (2113–2145), `deliver_chat_reply` (2222–2311), `chat_delivery_outcome` (2313–2323), `deliver_reply_outcome` (2344–2379), `TurnProbe::check_media_stop` (3792–3799), `ActiveTurn::probe` (3906–3916) and `TurnOutcome::bridge_failure` (3951). See `her/src/pipeline.rs:115,131,146,256–273` for outbound checks and `is_cancellation_error`, and `her/src/admin_alert.rs:776` for `notify_notice`.
- `her/src/recorded_send.rs` — `send_chain` (36–40), `guarded_submission` (42–55), `Recorded::begin` (246–257), `attempt`, `cancelled`, `superseded` and `confirmed_with_forward_ids` (343, 350, 359, 368), `confirm_from_history` (408–430), `settle` (434–522), `confirmed_since`, `other_unresolved_recent`, `history_evidence_with_excludes` (528, 564, 591–635), `forward_ids_of_message`, `proof_matches_with_ob` and `history_text_matches` (643, 664–730, 732).
- `her/src/onebot.rs` — `transmit_record` (1202–1214), `transmit_payload` (1436–1459), `transmit_raw` (1272–1287) and the selected adapter (451–473, 489–496) write through `her/src/loopback_http.rs:623–743` (`transmit`). `PendingResponse::{read,outcome,forward_outcome}` (785–824) read later. See `split_message` (161), refusal codes, mute detection and `classify_send_reply_detail` (252–370). History uses `request` (1068–1089) at `recorded_send.rs:599,613,712`. `request_with_deadline` (1121–1154) is a separate strict request helper. Neither helper defines the guarded send boundary.
- `her/src/forward_fmt.rs` — `should_forward_long_reply` and `prepare_forward_parts` (483–534), `forward_node_digest` and `extract_forward_node_texts` (621, 635) supply eligibility and proof.
- `her/src/runtime.rs:1139–1158,1184–1196,1228–1240` — transport authority covers publication of config, social state, mode and role files. `her/src/social_state.rs:634–636,1247–1259,1404–1422,1571–1612` covers `mimic_admitted` (inbound access and service coverage), mode publication, pause and epoch rotation.
- `her/src/group_mute.rs:15–17,51,70–89,128–219,270,307,314,392,569–620` — `gate`, `active`, `apply_at`, `record`, self notices, refusal learning and refresh use a separate mute file and writer lock. The target at 217 falls outside the transport file list. `RecordMute` represents a personal ban or a current non-exempt whole-group refresh.
- `her/src/settings/registry/tools.rs:5–17,30,50,61–63` and `her/src/settings.rs:257–269` classify the live tool switches. Follow an ordinary console write through `her/src/console_settings.rs:201–223`, `her/src/console_front.rs:969–979`, `her/src/config_tx.rs:843–849` and `her/src/settings/store.rs:3544–3555,4060–4079,2965–2991,3028`. When no rollout migration is pending, a lone `sendVoice` setting can commit in SQLite without taking transport authority. A later config file scrub cannot protect that earlier commit.

## Scope, bounds, and assumptions

- **Ordering.** Each action models one branch, publication, append or transport boundary. `WriteAttempt → AcquireAuthority → CheckDispatch → Dispatch → ReleaseAuthority` holds transport authority from acquisition through the write. `TransportHeld` is encoded by phase. Only independent changes may intervene after the guard. `wire` samples the first write. Later changes are visible from the released state and cannot retroactively invalidate that sample. A busy gate or failed check returns before `RecordCancellation` appends outside the gate.
- **Transmission.** `ConnectFailed` releases authority without writing. A write that started can return uncertain or yield a pending response. `SettleReply` reads only a pending response, otherwise consumes the transmit error. It records unknown before `CheckHistory`. The send chain and batch claim are implicit in caller order. They do not serialize mutes.
- **Bounds.** One canonical group, one primary item and at most the first fitting replacement part, one mute onset, one authority loss or media deadline and one voice switch change. Only the forward callers split. Text has its own settlement and cannot recursively fall back. Chat with media observes a deadline independent of policy publication. Ordinary Chat has no Mimic pause or quota guard.
- **Inputs** assume a valid target, enabled speech and opt-in at entry, readable stores, successful staging on the audio success path, available forward author, passing duplicate and repeat checks, and fitting audited text parts. Initial audit refusal is explicit. Quota booleans summarize the applicable rate checks. Chat has no such reservation. Changes during synthesis are sampled before the next decision.
- **Outbox** retains the caller's result for each item. The three refusal labels split `NotCommitted` into technical, access (for example HTTP 403) and mute (result 120). A technical refusal can lack the format bit, for example a failed connection. Only the forward technical refusal varies outcome append failure. That failure leaves the durable attempt unresolved even though the caller knows the rejection.
- **Proof** samples one qualifying match, an already claimed match or no unique usable match. Unreadable history, competing recent attempts, missing IDs and ambiguous matches supply no proof. Live forwards pass empty expected IDs, so the match needs a usable unclaimed forward ID and matching fetched node digest. Voice needs a record segment and replacement text needs canonical equality. The saved unknown precedes any verified confirmation.
- **Outputs** record submission to the gateway and invocation of the Chat turn-failure notice. They do not promise receipt. The first local refusal remains visible even when the caller discards its reason. Private mute notices, content interception notices, rate limiting and speech diagnostics are separate.
- **Outside the bound** are library and operator voice sends, later parts, competing senders, expiry or lifting of mutes, unreadable mute storage (reads fail open), restart, operator retries, other persistence faults, failed cleanup and actual audio or network I/O.

## Reading results and distinguishing bugs from model drift

Compare the shortest trace with the cited guard, lock and durable write. Correct impossible edges and retain source-supported failures. The following are source observations for the lead to check.

- A generation rotation cannot slip between a successful protected check and the write. A mute can. Chat also has a longer gap from its pre-attempt mute read. A media deadline or an ordinary voice switch update can independently overtake a successful check.
- A local voice cancellation exits directly. A non-mute gateway HTTP 403 still becomes `NotCommitted`, then `Failure::Outcome`, and can request replacement text when the local voice guard passes. This challenges `FallbackRequiresDefiniteFailure`.
- A Chat mute error or wrapped ordinary refusal can reach the worker notice. Only a revoked media probe becomes `GuardFailure::Revoked`. Check `GuardRefusalPreserved` independently of the mute episode notice.

## Keeping the sync commit honest

Compare the covered branches and view with the revision before advancing the sync commit. Have the lead run the original configuration first, then check deadlocks and reachability with `TypeOK` alone if a failure stops exploration. Isolate each strict property with `TypeOK` in scratch. Compare its original trace with the mutated trace and record measurements separately.

Inspect both write errors and all proof types. For existing failures, isolate the distinguishing event in scratch. Look for a pre-write connection error treated as a format refusal, a media withdrawal that alerts, a mute already visible at Chat’s pre-attempt check and a generation change after the final guard.

### Single-line scratch mutations

Apply one `find -> replace` pair at a time to the spec. Match the entire line, including indentation. Keep the properties unchanged.

- `FallbackRequiresDefiniteFailure` — `             THEN /\ formatRejected' \in (IF phase = "pending" THEN BOOLEAN ELSE {FALSE})` -> `             THEN /\ formatRejected' = TRUE`
- `GuardRefusalPreserved` — `  /\ ~MediaCancelled` -> `  /\ TRUE`
- `NoMutedDispatch` — `CanAttempt == authority = "allowed" /\ mute = "unmuted"` -> `CanAttempt == authority = "allowed"`
- `AuthorityAtDispatch` — `  /\ ~TransportHeld` -> `  /\ TRUE`
- `LostReplyNeedsProof` — `ProofFound == evidence # "claimed" /\ evidence # "missing"` -> `ProofFound == evidence # "missing"`
- `AdmissionAndBudget` — `  ELSE IF ~room THEN "quota"` -> `  ELSE IF FALSE THEN "quota"`
