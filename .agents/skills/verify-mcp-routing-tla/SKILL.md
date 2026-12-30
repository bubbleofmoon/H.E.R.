---
name: verify-mcp-routing-tla
description: "Model-check HER MCP tool authority, model route failover, harness streaming tool loop, search authority settlement, and transport confinement with TLA+."
---

# Verify authority from tool admission through transfer

Sync commit: 6e2795e2

Use this skill when changing MCP discovery or dispatch, route walks, stream validation, tool persistence, search grants, or HTTP transport. Start with the model that owns the changed boundary. Follow a call across models using its admitted menu, submitted route, attempt and run identity, search grant, and validated destination. Each model checks a separate finite projection. There is no joint state space or liveness claim.

## Verification procedure

1. Compare the changed Rust functions with the anchors below. Identify the last permission read, the first call capable of an effect, and every independently committed record between them. Keep a missing optional argument distinct from an explicit denial.
2. Pair each `model/<Name>.tla` with its matching `.cfg` for TLC 2.19. Keep deadlock checking on. A terminal prefix stutters through `Done`. Use /statechart with the matching `.view.mjs` to inspect the trace. The phase groups aid navigation and the label retains every variable.
3. Measured baseline at `6e2795e2` (WSL TLC 2.19, `CHECK_DEADLOCK TRUE`, all 5 models deadlock-free with 0 unfired `Next` actions; 24/24 isolated holding-invariant mutations caught, 0 missed):

| Model | Strict gen / dist / depth | Full `TypeOK` gen / dist / depth | `NoDeadlock` | `Next` coverage (excl. `Init`) | Holding | Broken (shortest steps) | Mutations |
| --- | --- | --- | --- | --- | --- | --- | --- |
| `McpToolAuthority` | 3,058 / 2,264 / 8 | 3,510 / 2,460 / 11 | pass | 11/11 non-`Done` + `Done` (508) | `TypeOK`, `NegotiatedProtocol`, `RegisteredToolsOnly`, `CapturedMenuIsCeiling`, `NoInvalidRequestEffect`, `NoDeadlock` | `LiveDenialWins` (7), `TargetBinding` (7) | 5/5 caught |
| `ModelRouteFailover` | 705 / 467 / 8 | 7,994 / 5,305 / 22 | pass | 18/18 non-`Done` + `Done` (1,717) | `TypeOK`, `NoUnsafeRetry`, `NoDeadlock` | `AuthorizedDestination` (7), `BoundedWalk` (7), `CancellationStopsWalk` (7), `CurrentHealthOnly` (9), `CorrectPoolBackoff` (11) | 2/2 caught |
| `HarnessStreamToolLoop` | 1,946 / 1,202 / 25 | 1,946 / 1,202 / 25 | pass | 19/19 `Next` (17 distinct-producing; `NextModel` 18; `Done` 506) | 8/8 hold | none | 7/7 caught |
| `SearchAuthoritySettlement` | 405 / 277 / 5 | 3,988 / 2,928 / 19 | pass | 18/18 non-`Done` + `Done` (814) | `TypeOK`, `ManagedApprovalRequired`, `NoLateCapabilityExpansion`, `ObservedSearchIsEvidence`, `UnknownUsagePreserved`, `NoDeadlock` | `NarrowestPermission` (4), `CredentialPoolGeneration` (6) | 5/5 caught |
| `TransportConfinement` | 95 / 81 / 3 | 2,605 / 1,426 / 20 | pass | 9/9 non-`Done` + `Done` (643) | `TypeOK`, `DestinationClassPreserved`, `ValidatedConnectionBinding`, `RedirectRevalidation`, `NoCrossDestinationCredentials`, `NoDeadlock` | `BoundedFraming` (2), `SingleDeadline` (4) | 5/5 caught |

Check the original configuration first. **Witness** rows identify violations of the strict property in the source model. If a first failure masks others, check each property separately with `TypeOK` in disposable copies.
4. Run the scratch mutations below separately. Record the smallest witness and its Rust boundary, including the order of competing events. Distinguish an outgoing handoff from successful downstream delivery. Preserve the strict checks when reporting a discrepancy.

All models use synthetic identities. A transition represents one call boundary, local decision, lock span, transaction or external event. Unrelated successful work between observations is omitted. No locks are assumed across independent calls. A completed check records the evidence available then. A handoff samples the world again for the invariant, without inventing an extra runtime check. No real credentials, providers, network, or production runtime are needed.

## McpToolAuthority

The scope is registration and invocation. The core stdio server and frozen auxiliary search server share envelope handling. A harness turn uses captured definitions. The projection takes Chat and Reserved2 profiles, `memory_write`, `qq_send_message`, `web_fetch`, conversations A and B, two learning generations, one switch in either direction and one independently scheduled list snapshot. Other profile switches, service availability, participation, mode and token generation stay valid. The host server follows the same frozen registration pattern. Its status handler is outside the three-name projection.

An omitted id, invalid id or malformed metadata drops the envelope. A null call payload gets an error. Missing arguments pass the envelope but fail the object schema. A missing required key or token also fails, while an empty string can reach defaulting. See `her/src/mcp.rs` lines 55–88 and `her/spec/tools-snowluma-safe.json` lines 547–621. The examples assume usable session defaults for QQ and matching tokens for explicit targets. The closed-agent image token exception at `her/src/harness/tools.rs` lines 476–485 does not apply to these names. The auxiliary tool has no conversation field. An optional list cursor, call task and initialization history are unnecessary for the sampled calls. The model assumes worker capacity and successful output writes.

| Property | Expectation, harm and source witness |
| --- | --- |
| TypeOK | Hold. Keep request, decision, target and reply values in their declared domains so an impossible state cannot disguise a dispatch error. |
| NegotiatedProtocol | Hold. Silence invalid envelopes and notifications, echo a supported version, use the first supported fallback and return the correct reply class. An unsolicited or wrong reply can mislead the client. |
| RegisteredToolsOnly | Hold. Require registration, profile eligibility and successful authorization before invoking a handler. A failed gate must not expose a capability. |
| CapturedMenuIsCeiling | Hold. A turn cannot gain a function by enabling it after capture. A stale turn could otherwise exercise a newly granted permission. A concurrent stdio list is informational. |
| LiveDenialWins | **Witness.** A revoked write must not enter store execution. Capture an enabled turn with current learning, authorize the write, disable learning, then invoke. The turn releases the social gate after preparation and carries the restore lease and prepared action to the store. A write can outlive consent. |
| TargetBinding | **Witness.** The discovery conversation and executed key must agree. A core Mimic call discovered under A can carry explicit B fields. QQ defaults fill empty fields only, and the outgoing call uses B. This can misdirect a request. The model stops before console authorization or delivery. |
| NoInvalidRequestEffect | Hold. Invalid envelopes, missing arguments and malformed schema inputs cannot reach an effectful handler. Such a call could otherwise trigger an unintended write or transfer. |

The direct memory path holds the social gate through the operation in `handle_inner` lines 1017–1044. The harness path returns an authorized operation at lines 352–370 of the same file, then calls the store separately. The switch cannot intervene inside the direct gate. The harness checks its own key and token even for memory calls. Individual database transactions, reminder approval, QQ delivery and subsequent recovery belong to their respective owners.

### Source anchors for McpToolAuthority

- `her/src/mcp.rs` — `discovered_tools_for_runtime` 207, `call_tool_with_source` 307, `call_tool_with_source_and_store` 323, `request_issues` 530, `handle_request` 566, `prepare_call` 606, `call_registered` 641, `call_prepared_inner` 754, `serve_handlers` 790, `serve_stdio` 848.
- `her/src/mcp_validate.rs` — `validate` 62, `check` 72.
- `her/src/aux_mcp.rs` — `call_tool` 39, `serve_web_search` 66, `serve_host` 176.
- `her/src/harness/profile.rs` — `menu` 217, `allows_tool_for_runtime` 230, `allows_tool_with_learning` 242, `allows_configured_tool` 256.
- `her/src/harness/tools.rs` — `capture_with_learning` 149, `check_dispatch_authority` 255, `prepare` 436, `dispatch_for_turn` 528, `definitions` 810, `check_with` 842, `definitions_for_menu` 893.
- `her/src/qq_tools.rs` — `call_classified` 438, `request` 471, `call_tool_inner` 770.
- `her/src/memory_actions.rs` — `tool_action_with_status` 120, `admit_action` 270, `prepare_tool_action` 323, `execute_tool_action_with_store` 375, `handle_inner` 991, `parse_and_authorize` 1066.
- `her/src/harness.rs` — `execute_tool` 106.

## ModelRouteFailover

Use two primary positions sharing a pool and a backup in a separate pool after preference ordering. The initial position can be sticky for the current generation and chain. Assume a valid chain, available failover credit, successful persistence and one competing event. A decision job starts after its generation, throttle and mutex-protected rate checks, runs once and skips route health. Other cases cover a retry-enabled one-shot walk and a turn before or after dispatch or successful send. A missing route list uses the implicit route in Rust. The sampled walk uses explicit routes. Missing submission authority uses the cancellation check alone.

The two-attempt bound cuts off a second miss before another transition. It is a trace bound, separate from the two failover credits in `her/src/harness/routes.rs` line 37. A first 429 fits the remaining time. A positive wait hint is actionable, while omitted retry headers use the default delay and defer the bare signal on retry. Refusal can advance the walk without marking the route failed. A transient network miss after dispatch stops. The hosted drop represents a native search whose replay guard was set. Frame parsing and tool effects belong to HarnessStreamToolLoop.

| Property | Expectation, harm and source witness |
| --- | --- |
| TypeOK | Hold. Keep route positions, counters, outcomes and pool state in bounds so impossible transitions cannot look like a legitimate retry. |
| NoUnsafeRetry | Hold. A sealed submission cannot retry or fail over, a dispatched tool blocks network replay, and a successful send prevents switching routes. Repeating the request could duplicate work or charges. |
| AuthorizedDestination | **Witness.** Each submission must still match route policy and binding. Edit the route after its check, or rotate the account after binding validation, then submit. A stale provider could receive the payload. |
| BoundedWalk | **Witness.** Respect attempt limits and the deadline at handoff. Advance the clock after the final time check and before submission. Work can start too late even if a later timeout stops waiting. |
| CorrectPoolBackoff | **Witness.** Only the originating pool and account generation should inherit the quota signal. Submit, rotate to a different account under the same endpoint and pool name, then commit the old 429. The pool key has no credential generation. This can throttle the replacement. The strict check treats a replacement account as a new generation even where operators intend a shared pool. |
| CurrentHealthOnly | **Witness.** A delayed answer must preserve a newer failure or throttle. Commit a newer failure before the old health update, or a newer quota hit before the old pool removal. Either write can hide the incident. |
| CancellationStopsWalk | **Witness.** Cancellation must precede any further handoff. Signal it after the last cancellation read and before submission. A cancelled job can acquire another attempt. |

The submission boundary is `StepContext::submit`, before the client call. A handoff alone proves no network delivery. Compare the one-shot checks and submission at lines 1636–1667 of `her/src/harness/routes.rs` and the turn checks at lines 3250–3281, 3438–3493 and 3527 of `her/src/harness.rs`. The strict checks include changes in these short synchronous gaps. Sticky memory uses its own mutex. Health and quota serialize separate read-modify-write operations under separate file gates with atomic writes. No attempt freshness comparison spans them. Token accounting, alert delivery, scheduling and longer retry sequences are outside this projection.

### Source anchors for ModelRouteFailover

- `her/src/harness/routes.rs` — `chain` 168, `conversation_order` 297, `decide` 389, `retry_after` 432, `on_failover` 497, `on_completed` 514, `validate_binding_with_deadline` 829, `current` 881, `current_one_shot` 886, `observe` 1042, `select_start` 1050, `classify_genai_error_with_quota` 1197, `authorized` 1275, `submit` 1408, `prevent_replay` 1412, `step` 1510, `observe_quota_signal` 1911, `observe_quota_answered` 1935, `next_answer` 1975.
- `her/src/harness/one_shot.rs` — `run_walk_with_route_async` 668, `run_walk_failure_with_usage_async` 738.
- `her/src/harness/decision.rs` — `reserve_rate_slot` 234, `run_one_shot` 253, `prepare_call` 572.
- `her/src/harness/route_health.rs` — `apply` 111, `with_state` 195, `observe` 225.
- `her/src/quota_backoff.rs` — `resolve_pool_key` 150, `route_pool_key` 167, `with_state_inner` 223, `record_quota_signal` 276, `check_backed_off` 322, `try_record_healthy_completion` 368.
- `her/src/harness.rs` — `step` 2808, `check_time` 3905.

## HarnessStreamToolLoop

Follow one tool-bearing assistant message with two calls in Chat Completions or Responses. Sample two proposal fragments and a terminal frame, or a drop after zero to two fragments. One pre-dispatch drop can retry with a new attempt. A mismatched reconstruction fails the frame check. Duplicate identifiers fail the batch check. Chat may preserve exact malformed argument text for a paired refusal. Responses requires completed items and an ended response. A text-only job uses the independent nonstreaming validator. An empty submitted menu in a turn can still produce refusal records.

The frame mutex protects observation and finish. It is released before recording provider observations. Response quota headers may be absent and are taken before finish. Receipt, assistant completion, tool intent and result each have distinct commits under the store connection mutex. Each run identity is represented by its unique attempt and slot. A refused call also gets a start. Wake confirmation is optional in that transaction. The worker can decline before dispatch, return success or refusal, or leave delivery unknown. An interruption can stop the trace with a running attempt, a committed assistant, an outstanding intent or a returned but unsettled effect. Cancellation after dispatch leaves settlement ahead of the next authority check.

| Property | Expectation and harm |
| --- | --- |
| TypeOK | Hold. Limit fragments, identities, outcomes and ledger counters to the modeled ranges. A spurious identity could hide a cross-attempt result. |
| CompleteFrameBeforeDispatch | Hold. Only a complete, independently verified stream may reach a handler. Partial arguments could execute the wrong operation. A malformed first call cannot execute even when its valid sibling can. |
| AssistantBeforeTools | Hold. Commit the receipt and entire assistant batch for this attempt before starting tools. Recovery otherwise loses the context for an effect. |
| DurableIntentBeforeEffect | Hold. Each handler invocation needs its own prior committed start. An untracked effect could repeat after interruption. |
| ResultPairsExactlyOnce | Hold. Each result closes its own running identity once, in call order. A repeated or foreign result could make another call appear settled. |
| UnresolvedEffectsBlockContinuation | Hold. Resume the model only with the full result set and no uncertainty. Inventing success could cause a second delivery or charge. |
| ToolFreeJobsStayToolFree | Hold. A provider cannot create dispatch authority when the submitted menu is empty. A background text job could otherwise perform side effects. |

The successful prefix ends at the next model boundary. Terminal text settlement in `finish_checked` is separate from intermediate `complete_step`. Final-copy filtering may omit the expected view in `finalize_model_messages`. The conditional blacklist comparison at lines 4445–4450 of `her/src/harness.rs` is outside these ordering claims. Route selection, actual handler transactions, restart reconciliation and replay of stored history are separate concerns.

### Source anchors for HarnessStreamToolLoop

- `her/src/harness.rs` — `tool_loop` 2222, `step` 2808, `on_miss_transition` 3888, `take_stream_quota` 3940, `model_step` 3948, `finalize_model_messages` 4428, `finalize_model_messages_with_expected` 4438.
- `her/src/harness/frames.rs` — `observe` 56, `chat` 80, `responses` 128, `item` 207, `finish` 230, `matches_arguments` 291, `finish` 304, `tool_free_text` 351.
- `her/src/harness/wire.rs` — `tool_free_request` 7, `payload` 27, `assistant` 152.
- `her/src/harness/store.rs` — `complete_step` 1919, `fail_attempt` 1933, `next_attempt` 1945, `model_receipt` 2056, `attempt_fact` 2096, `tool_start_confirming_briefing` 2136, `settle_tool` 2196, `finish_checked` 2339, `end_attempt` 2651.
- `her/src/harness/tools.rs` — `dispatch_for_turn` 528.

## SearchAuthoritySettlement

The numeric order is Off, Managed, Native. Sample one binding restriction at a time across global, conversation, task, admitted menu and route. An absent conversation override preserves the global limit. With no explicit route search selection, `selected` chooses Managed except for the designated Responses default. Unsupported wake origins grant Off. The projection uses a hosted Responses provider and a keyed local provider, two query states, up to two keys, a policy or route edit, one independent pool replacement and a delayed outcome. Assume a cache miss, enough time for rotation and stable query content. The native provider chooses its own query. Only managed proposals pass through the local sanitizer.

Managed Responses first compares destination and credentials, builds the checked payload, records provisional usage, then reconstructs and compares the payload before sending or withdrawing. The keyed path rereads policy and compares the sanitized query at each transfer. Revision 0 models a singleton fallback with no stored rows. An explicit endpoint mismatch fails closed before selection. Revisions 1 and 2 represent stored pools. For competing cooldowns the replacement retains the first key digest. A second key is available only in the stored pools.

| Property | Expectation, harm and source witness |
| --- | --- |
| TypeOK | Hold. Keep modes, revisions, keys, observations and reports in their domains. Confusing an absent snapshot with a selected key could hide a stale dispatch. |
| NarrowestPermission | **Witness.** Every restriction must hold at handoff. Revoke permission after the final check but before the provider call. A query can leave after permission ends. |
| ManagedApprovalRequired | Hold. Managed transfer requires an approved clean query and successful independent recheck. Responses also requires a submission record. An unchecked proposal could expose sensitive text. |
| NoLateCapabilityExpansion | Hold. The grant must be Off or exactly the admitted mode. A route edit cannot introduce a new search capability or silently switch providers. |
| CredentialPoolGeneration | **Witness.** A replaced pool must be insulated from old choices and cooldowns. Rotate after the secret snapshot, then send from the saved list. Alternatively let the new revision cool the shared key before old selection or delayed rejection. The old retain or insert operation can discard the new cooldown and permit premature reuse. |
| ObservedSearchIsEvidence | Hold. Completion, including a search without sources, needs a completed provider event or parsed local result. Native completion also needs its observation record. Assistant claims alone could fabricate evidence. |
| UnknownUsagePreserved | Hold. In-progress or lost operations retain unknown status and possible charge. Treating ambiguity as unused could cause a paid replay. |

`active_pool_keys` and `record_key_cooldown` lock the cooldown map separately. Neither holds the secret snapshot transaction. The final policy callback takes no expected pool revision. Native observation and final report use separate `record_search` transactions. Managed reports travel through `settle_tool`. Sampled evidence writes succeed. The model excludes cache hits, provider result ranking, arbitrary provider chains, network confinement and accounting after a crash.

### Source anchors for SearchAuthoritySettlement

- `her/src/harness/search.rs` — `read_inner` 98, `permitted` 170, `selected` 194, `current_with_deadline` 219, `current_for` 242, `permission_for` 260, `menu` 290.
- `her/src/harness/search/managed.rs` — `prepare_destination` 25, `payload` 46, `execute` 93, `local_report` 228.
- `her/src/harness/search/activity.rs` — `observe` 46, `update` 129, `prevent_replay` 192, `report` 232.
- `her/src/harness/tools.rs` — `dispatch_search` 658, `search_view` 724, `sanitize_query_for_search` 931.
- `her/src/aux_search.rs` — `read_search_secrets_snapshot` 162, `resolve_deepseek_keys_from_snapshot` 221, `active_pool_keys` 628, `record_key_cooldown` 667, `execute_keyed_rotation` 702, `authorized_transfer` 1098, `web_search_system` 1128, `web_search_with_deadline_inner` 1210.
- `her/src/harness/store.rs` — `record_search` 2113, `settle_tool` 2196.

## TransportConfinement

Model two destination classes, an acceptable or rejected resolution, at most two redirects, two body pieces and three clock buckets (start, remaining, expired). Each hop represents a distinct authority. A mixed public answer set belongs to the rejected class. Each selected pin represents one authorized address. Assume the pinned transport honors that selection. Public media has empty headers, an exact fetch follows no redirects, and a credential-bearing search POST rejects redirects. Loopback calls sample both present and absent credentials. No public media path assumes an authorization header. The generic fetcher clones caller headers, so do not generalize the credential claim to arbitrary new callers.

An explicit incoming media deadline bounds DNS and adds late-byte checks. Omission selects per-hop timing. Voice uses a shared Total budget. Loopback includes both an optional total and split timeouts. The console branch starts on an existing inbound stream. The total-deadline assertion applies where the caller supplied one. The abstract byte cap is three units and the framing cap is four, with overhead including the modeled final delimiter and trailers. The console's bounded oversized-body sentinel counts as rejection for body use. Text truncation is a character limit, separate from the byte accounting modeled here.

| Property | Expectation, harm and source witness |
| --- | --- |
| TypeOK | Hold. Keep hop, address, clock and framing state in range. Invalid counters could make an exhausted budget look usable. |
| DestinationClassPreserved | Hold. Public operations use public peers and loopback operations stay local. Crossing classes could expose private data or services. |
| ValidatedConnectionBinding | Hold. The actual peer must equal the selected pin even within one class. A different peer could receive the request without authorization. |
| RedirectRevalidation | Hold. A connected hop needs a validation for that same hop. Reusing the old decision could admit a forbidden redirect destination. |
| SingleDeadline | **Witness.** DNS through body acceptance must share the applicable total limit. Start voice resolution, advance to expiry, then return from DNS. Total passes no remaining DNS limit. The later transfer budget check can refuse the call after the wait has already overrun. A late successful body also lacks the Deadline-only final check. This can occupy work beyond its budget. |
| BoundedFraming | **Witness.** Accepted headers, decoded bytes and framing must fit the cumulative limits. A last read can cross the header cap and supply the separator together. The guarded and console readers can accept the oversized header, consuming more than the stated limit. |
| NoCrossDestinationCredentials | Hold. Credentials may accompany only their original endpoint. Forwarding them on a redirect would disclose them to another authority. |

### Bounded Rust input review

These are source checks for the modeled input classes. No executable tests or live requests are implied.

- In `her/src/guarded_fetch.rs` lines 275–309, recognized embedded IPv4 forms feed the IPv4 classifier. Lines 460–465 reject an empty or mixed answer set. Lines 776–785 bind named hosts to the selected address and port. Literal addresses are already fixed. In `her/src/loopback_http.rs` lines 133–188 the authority parser checks brackets and parses a nonzero decimal u16 port. Zero and 65536 fail. The strict local client disables proxy use and redirects.
- With three decoded units allowed and two consumed, a two-unit next piece exceeds the single remaining unit. Guarded bytes use saturating addition at line 1224. Loopback chunk sizes compare against saturating subtraction at line 1149. In `her/src/console.rs` lines 848–931 hexadecimal accumulation uses checked multiplication and addition. The reader also bounds lines, chunk count, trailers and cumulative framing. With neither framing header present, console length is zero. Loopback falls back to close-delimited data except for empty statuses. Both reject conflicting length and transfer coding.
- Compare the last header read at `her/src/guarded_fetch.rs` lines 898–925 and `her/src/console.rs` lines 529–544 with the final separator check in `her/src/loopback_http.rs` lines 564–594. A prefix at the cap followed by one additional header byte and a separator distinguishes these paths. The guarded test `read_response_rejects_oversized_headers` at line 1911 uses an unterminated prefix. It covers a different case.
- Total and Deadline return different DNS allowances at lines 1033–1042 of `her/src/guarded_fetch.rs`. The voice test `voice_download_shares_one_budget_across_its_redirects` at line 1087 of `her/src/safe_fetch.rs` checks shrinking transfer allowances. It does not bound a slow lookup. The `resolve_public` and `read_chunked_request_body` wrappers below are test-only.

Transport ends at framing and destination enforcement. Release-specific fixtures, console authentication, media decoding, provider semantics, cryptography and the implementation of external clients are outside this model.

### Source anchors for TransportConfinement

- `her/src/guarded_fetch.rs` — `embedded_ipv4` 275, `is_private_ipv6` 289, `ip_allowed` 325, `resolve_media` 383, `system_resolve` 387, `resolve_public_addresses_within` 431, `validate_url_syntax` 521, `validate_and_resolve_within` 580, `build_curl_command_with` 726, `read_response` 878, `run_transfer` 930, `hop` 1033, `attempt_budget` 1085, `fetch_bytes_with_clock` 1144, `fetch_text_with_clock` 1318, `post_json_with_deadline` 1448.
- `her/src/safe_fetch.rs` — `resolve_public` 47, `media_options` 51, `fetch_media_checked` 105, `fetch_exact` 150, `fetch_voice` 174.
- `her/src/loopback_http.rs` — `validate_loopback_url` 53, `validate_loopback_authority` 119, `read_head` 560, `request` 611, `transmit` 623, `parse_headers` 849, `read_chunk` 971, `read_chunked_body` 1094.
- `her/src/local_egress.rs` — `ensure_loopback_only_endpoint` 20, `resolve` 35, `loopback_reqwest_client` 62.
- `her/src/console.rs` — `read_request_with_timeouts` 512, `read_chunked_request_body` 827, `read_chunked_request_body_with_deadline` 841.

## Scratch mutations

Use one literal substitution per fresh scratch copy and keep the paired configuration. The form is `find` -> `replace`. Each original fragment occurs exactly once in the named module. Check the named invariant separately if another witness appears first. The expected result is a violation. For the unmodified failures use the witness rows above. Never apply these edits to the tracked models.

### McpToolAuthority.tla

- `TypeOK` — `edited = FALSE /\ listed = 0` -> `edited = FALSE /\ listed = 3`
- `NegotiatedProtocol` — `OTHER -> "preferred"` -> `OTHER -> "requested"`
- `RegisteredToolsOnly` — `IF checked' THEN` -> `IF TRUE THEN`
- `CapturedMenuIsCeiling` — `THEN captured ELSE Enabled(Learning)` -> `THEN Enabled(Learning) ELSE Enabled(Learning)`
- `NoInvalidRequestEffect` — `registered /\ SchemaOK` -> `registered`

### ModelRouteFailover.tla

- `TypeOK` — `spent = 0 /\ sticky = route` -> `spent = 0 /\ sticky = 4`
- `NoUnsafeRetry` — `/\ ~sealed /\ event` -> `/\ TRUE /\ event`

### HarnessStreamToolLoop.tla

- `TypeOK` — `fragments = 0` -> `fragments = 4`
- `CompleteFrameBeforeDispatch` — `{"complete","duplicate"}` -> `{"complete","duplicate","mismatch"}`
- `AssistantBeforeTools` — `assistant' = Batch` -> `assistant' = {}`
- `DurableIntentBeforeEffect` — `starts' = starts \cup {Run}` -> `starts' = starts`
- `ResultPairsExactlyOnce` — `results' = results \cup {Run}` -> `results' = results \cup {Identity(attempt,2)}`
- `UnresolvedEffectsBlockContinuation` — `IF uncertain \/ cancelled` -> `IF cancelled`
- `ToolFreeJobsStayToolFree` — `prepared' = (menu = "offered"` -> `prepared' = (TRUE`

### SearchAuthoritySettlement.tla

- `TypeOK` — `snapshot = 3 /\ key = 0` -> `snapshot = 4 /\ key = 0`
- `ManagedApprovalRequired` — `IF rechecked' THEN` -> `IF rechecked' \/ grant = 1 THEN`
- `NoLateCapabilityExpansion` — `grant' = Live` -> `grant' = IF edit = "route" THEN 2 ELSE Live`
- `ObservedSearchIsEvidence` — `seen = "unused" -> IF grant = 2 THEN "unused" ELSE "failed"` -> `seen = "unused" -> "completed"`
- `UnknownUsagePreserved` — `OTHER -> "unknown"` -> `OTHER -> "unused"`

### TransportConfinement.tla

- `TypeOK` — `now = 0 /\ hop = 0` -> `now = 3 /\ hop = 0`
- `DestinationClassPreserved` — `pin' = Class /\ ~Expired` -> `TRUE /\ ~Expired`
- `ValidatedConnectionBinding` — `THEN "none" ELSE pin` -> `THEN "none" ELSE IF pin = "public" THEN "alternate" ELSE pin`
- `RedirectRevalidation` — `phase = "redirect" /\ phase' = "syntax"` -> `phase = "redirect" /\ phase' = "connect"`
- `NoCrossDestinationCredentials` — `IF secret /\ ~Expired` -> `IF (secret \/ hop > 0) /\ ~Expired`
