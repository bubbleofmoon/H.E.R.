---
name: verify-media-voice-tla
description: "Model-check HER visual input admission, bounded media validation, voice transcription pipeline, and voice resource reservations with TLA+."
---

# Verify media and voice handling

Sync commit: 799517c8

Use this skill when changing automatic visual reads, parsers, transcript settlement or shared voice resources. Measured baseline at `799517c8` (WSL TLC 2.19, `CHECK_DEADLOCK TRUE`, all 4 models deadlock-free with 0 unfired `Next` actions; 20/20 isolated holding-invariant mutations caught, 0 missed). All **8 strict failures and 20 holds** (including four `TypeOK` checks) matched source predictions.

## Run and interpret

Use TLC 2.19 via `/statechart` with each matching `model/<name>.tla`, `.cfg` and `.view.mjs` triplet. Keep all evidence and scratch copies outside the checkout. Start with the shipped strict configuration. A first counterexample can hide later ones. Check each rule separately on scratch copies, then explore the complete graph with just `TypeOK` and deadlock checking. Record distinct states, depth and action coverage including terminal `Done`. Target at most 15,000 distinct states and split a profile if it exceeds 25,000. Recheck all actions across any split.

| Model | Strict gen / dist / depth | Full `TypeOK` gen / dist / depth | `NoDeadlock` | `Next` coverage (excl. `Init`) | Holding | Broken (shortest steps) | Mutations |
| --- | --- | --- | --- | --- | --- | --- | --- |
| `VisualInputAdmission` | 1,198 / 753 / 25 | 1,386 / 854 / 34 | pass | 24/24 TLC counters (24 named `Next` disjuncts; 23 distinct-producing; `Done` 236) | `TypeOK`, `OriginalAdmissionCeiling`, `ExactSourceBinding`, `PrimaryRouteOnly`, `CompleteOfferRequired`, `NoRetiredVisualReplay`, `NoDeadlock` | `SharedCapacityConserved` (24) | 6/6 caught |
| `MediaBounds` | 3,351 / 2,367 / 8 | 3,351 / 2,367 / 8 | pass | 12/12 TLC counters (12 named `Next` disjuncts; 11 distinct-producing; `Done` 912) | `TypeOK`, `BoundedExtents`, `CheckedCapacity`, `CompleteSamples`, `ValidPresentationClock`, `BoundedDecodedOutput`, `CancellationPreservesBounds`, `NoDeadlock` | none | 7/7 caught |
| `TranscriptionPipeline` | 123 / 79 / 5 | 8,699 / 3,894 / 24 | pass | 31/31 TLC counters (31 named `Next` disjuncts; 30 distinct-producing; `Done` 293) | `TypeOK`, `BoundedAdmission`, `CorrectTranscriptTarget`, `CancellationDominatesLateResult`, `CoherentTranscriptCache`, `NoDeadlock` | `ShutdownContractExplicit` (4), `DeadlinePreserved` (5) | 5/5 caught |
| `VoiceResourceReservations` | 223 / 149 / 5 | 5,484 / 2,865 / 22 | pass | 19/19 TLC counters (19 named `Next` disjuncts; 18 distinct-producing; `Done` 407) | `TypeOK`, `CorrectBudgetScope`, `NoDeadlock` | `ValidatedLibrarySource` (4), `ProcessingFailureIsTerminalForArtifact` (5), `TemporaryLifetime` (6), `SafeSweeping` (6), `ConcurrentQuotaConservation` (16) | 2/2 caught |

In **each model**, **TypeOK** checks the declared phase, identifiers, flags, collections and numeric ranges. An impossible state can conceal a missing transition or create a false witness. **Done** stutters only at a terminal boundary. These are safety checks without a progress guarantee. Each scenario projects selected calls, lock spans or transactions. Environment changes can intervene between observations and use. A prefix can end before the next write. Recovery across a process restart is outside these graphs.

## VisualInputAdmission

Follow one opening receipt and one live arrival through separate preparations. The opening represents a first generation with no previous epoch. The live row must carry a matching epoch. Cases vary one mismatch at a time, including missing admission, a reply wait without origin evidence and a replay. One policy revision can supersede the initial snapshot even after final validation. The model records permission at the actual reads and makes no claim of a lock through transmission.

- **OriginalAdmissionCeiling** keeps every grant, acquired original and submission inside the original live intake. Enabling a feature later must never disclose a denied message.
- **ExactSourceBinding** rejects a different conversation, receipt, generation, sequence or visible row and respects the read mask. A mismatch could attach someone else's picture.
- **PrimaryRouteOnly** keeps automatic originals off a fallback wire and out of its submissions. A retry could otherwise disclose data to another provider.
- **CompleteOfferRequired** keeps the live receipt through one clipped projection and permits a single take after an exact complete offer. An early take would lose the next legitimate read.
- **SharedCapacityConserved** requires one shared count plus two symbolic raw-byte and preparation units across reads. Excess work could accumulate across tool calls. **Expected failure** in `both` after opening submission, `Arrival` and the second `AppendItem`. Two distinct items fit the shared bytes and time. Each append starts its own count and the wire still fits only one. The strict turn-wide count exceeds the documented per-request contract.
- **NoRetiredVisualReplay** keeps echo evidence for every submission and excludes archived material from live selection and ordinary replay. Losing evidence could leak original bytes in a reply.

`prepared`, `consumed` and `sent` survive trimming. Compare them with live receipts, retained items, the wire and the archive. `Trim` represents successful proof reservation under pressure. Keeping the prior original represents a skipped or failed eviction. Echoes are exact symbolic payloads. Complete compact picture previews with matching segment metadata differ from clipped tool output. Opening descriptors have only the first preparation opportunity. Urgent confirmation, token arithmetic and encoded memory contention are outside this slice.

### Rust anchors

- `her/src/media/visual.rs` — `capture` 95, `replay` 127, `grant` 191, `note_submission` 413, `revoke` 426, `current` 434, `permitted` 505, `check_grant` 525, `Slots::admit` 554, `prepare` 564 and `Batch::append` 588. Lines 598–619 carry elapsed time and raw charges but set a fresh item baseline. Lines 782–794 charge retained results and elapsed time.
- `her/src/media/visual/wake.rs` — `Grant::bind` 23, `Inbox::admit` 58, `Receipt::new` 100, `sources` 136, channel `bind` 174, `publish` 206, `take` 234, `unchanged` 314, `observe` 338 and `restrict` 343. `her/src/social_state.rs` `capture_admission_with_epoch` 840–881 permits absence. `her/src/live_bridge.rs` 2710–2722 binds only live Mimic admissions. `her/src/reserved2.rs` 1483–1505 and 1550–1563 distinguish live publication from unread admission.
- `her/src/harness/visuals.rs` — `read` 70, `Wake::bind` 101, `result` 126, `visible` 185, `trim` 247, `prepare` 313, `position` 508, selection 734–737 and `fit` 860. Position precedes take, then exact receipt equality and source checks follow. `her/src/harness/visual_echo.rs` `remember` 57 and `refuses` 91 protect displaced originals. `her/src/harness.rs` 3137–3143, 3321–3334, 3411–3415, 3509–3511 and 3812 cover primary selection, revalidation, submission and echo refusal.
- `her/src/settings/store/conversation.rs` 752–765 permits omitted byte and count limits. `her/src/settings/registry/media.rs` 31–35 allows an explicit count of one, used here. Adjacent paths are `her/src/media/incoming.rs` `model_parts` 12 and `her/src/turn_engine.rs` `media_token_snapshot` 554 and `finish_media_stop` 2336. Legacy preparation, durable turn recovery and explicit image tools are separate.

## MediaBounds

Three input families keep unrelated parsers independent. ISO uses four payload cells, two samples, a variable second offset and size, a whole-picture flag, two unit runs and two possible declared durations. Images use three to five input cells, a four-cell limit plus one overflow probe, dimensions up to four by two and two to four declared frames. SILK uses a symbolic packet extent, DTX, malformed tails and up to two decoded frames of one to three units each. The four-unit PCM cap represents duration times sample rate. Interrupts occur at stream, normalization and video boundaries. The SILK decoder has no cancellation parameter.

- **BoundedExtents** keeps admitted ranges within their object. An invalid offset or oversized stream could read outside the payload.
- **CheckedCapacity** checks input, area, working memory and cumulative frame work. Excess allocation could exhaust a worker.
- **CompleteSamples** requires distinct accounted bytes, complete picture and packet framing, and every frame of the planned prefix. A short or reused sample could pass as intact data.
- **ValidPresentationClock** allows reordered decoding only if presentation intervals cover the declared duration exactly. Gaps or duplicate timestamps could disguise playback length.
- **BoundedDecodedOutput** checks cumulative PCM against the retained cap and retained samples against all decoded frames. Excess output could overrun duration or memory allowances.
- **CancellationPreservesBounds** requires checked, complete output without an observed stop at publication. Interrupted work must never be returned as valid.

`allFrames` records the full decoded prefix even when only endpoints survive. `allPcm` counts offered samples before clipping. Both are checked against retained output. The plan can intentionally exclude a long suffix. Its validity makes no claim about unsampled bytes beyond the preflight contract.

### Direct Rust bounded test / Kani companion

Kani is unavailable locally. TLA+ abstracts bit-level integer and codec internals. Use the existing Rust tests for concrete buffers and boundary arithmetic. The following functions and tests were inspected in source only. Keep external codecs and FFI behind separately tested contracts.

- `her/src/media.rs` — `admit_source` 60, `read_image_stream` 84, `try_media_sources` 517, `charge` 778. `a_delayed_file_read_cannot_continue_or_reach_the_decoder_after_stop` 890 checks stop and the 16/17-byte boundary. The model assumes a configured limit for which the extra probe fits and an already bounded running total.
- `her/src/media_normalize.rs` — `normalize_inner` 217, `sample_frames` 349, `gif_frame_count` 477, `webp_frame_count` 728. Compare `corrupt_bombs_and_excessive_frames_fail_without_panicking` 1057 with `long_animations_sample_bounded_prefix_instead_of_failing` 1167.
- `her/src/media/still.rs` — `inspect` 12, `heic` 452, `check_grid` 637 and `heic_metadata_must_describe_the_local_primary_image` 904. `her/src/media/video.rs` `inspect` 23 brackets container checks. `her/src/media/video/iso.rs` `inspect` 129, `samples` 340, `verify_timing` 423 and `variable_frame_movie_uses_local_samples_and_real_presentation_time` 682 cover physical extents and clocks.
- `her/src/media/video/containers.rs` — `inspect` 15 and `Timeline::verify` 66. Under `her/src/media/video/containers/`, inspect `asf.rs` 177, `avi.rs` 92, `flv.rs` 113 and `mkv.rs` 343 at each `inspect`, plus `avc.rs` `dimensions` 57 and `avc_sample` 138. See `tests.rs` `avi_requires_matching_frame_data_clock_and_index` 29. `her/src/media/visual/animation/avi.rs` `timeline` 7 and `encode` 59 check rounded spans and output size. Format-specific tolerances, grid arithmetic and encoder sizing need these direct checks. The symbolic clock uses the ISO contract.
- `her-voice/src/silk.rs` — `PacketIter::next` 66, `validate_stream` 94, `push_pcm_samples` 110 and `decode_silk_to_16k_f32` 122. Use `caps_decoded_output_at_max_seconds` 376, `rejects_malformed_silk_streams` 384 and `rejects_packet_exceeding_max_packet_bytes` 432 for real framing, sample counts and the 1020-byte packet boundary.

Authorization, network destination policy and decoder memory safety inside native libraries lie outside MediaBounds.

## TranscriptionPipeline

Use two event and conversation identities with different sanitized text, emotion and event tags. One message misses preflight. In `overlap` the peer competes for the same runtime permit. In `cached` it can read an earlier cache record, mirror it after eviction and race a token change. In `shutdown` a separate client may occupy the last helper slot. One free slot abstracts the server's limit of 16. The runtime guard and the server guard have independent lifetimes. A busy rejection never counts as admitted work.

- **BoundedAdmission** permits at most one runtime job and one helper in the modeled slots. Double admission could overload the decoder.
- **DeadlinePreserved** keeps the attempt including grace, download and helper inside the caller's total hold. **Expected failure** after `Submit`, two `Delay` steps, `Claim` and `StartAttempt`. The hold ends at four but the new attempt plus grace ends at five. A third delay puts even the inner deadline beyond the hold. Waiting can consume time allocated to another turn.
- **CorrectTranscriptTarget** requires the original event, conversation and expected generation at patch time. A stale label could overwrite a different message.
- **CancellationDominatesLateResult** prevents a removed job from routing a queued completion or patching the old conversation. A late result could otherwise restart cancelled activity.
- **CoherentTranscriptCache** preserves the original structured record across the transaction, eviction and later event mirror. Divergent cues or identities would corrupt replay.
- **ShutdownContractExplicit** tests the strong claim that a returned listener join means every worker has finished. **Expected failure** when `Spawn`, `Stop` and `Join` precede `WorkerExit`. Treating shutdown as drain could release resources still in use. Rust provides listener termination only.

The two-unit attempt and one unit each of grace and margin scale the deadlines. Queue time can pass before a new attempt clock starts. The download reserves a helper share and the client forwards the remaining budget. The helper's socket timer is independent. Success assumes valid response framing, including mandatory length. Failure includes missing length, malformed output or engine refusal. The hub drains ready results before scanning expiry. A blocked operation can finish after handle removal. No cancellation rolls back a completed journal transaction.

A one-row cache forces eviction. `allStored` retains both identities, including an event-only mirror. `dualWrite` distinguishes an atomic store from later repair. Assume existing event rows, one result per key and no ID wrap. Legacy admission can be absent. The modeled patch still supplies the expected token. A rotation can occur after observation, before the patch or after it. The patch records its own token. `verify-wake-wait-tla` owns first-wake consequences, scheduling and leases.

### Rust anchors

- `her/src/voice_stt.rs` — HTTP `transcribe_structured` 286, `transcribe_record_structured` 701, `RunningGuard::claim` 760, `drop` 768, backend `resolve` 781, `cached_record` 873, `settle` 918, `for_message_detailed` 1027, `preflight_detailed` 1218 and `submit` 1259. Compare 1055–1076 with 1270. The guard travels with the blocking task. `drain_settled_internal_at` 1343 and `cancel_conversation` 1373 own handles. `settle_outcome` 1416 is test-only.
- `her/src/inbound.rs` — `write_voice_transcript_event_tx` 2147, `write_voice_transcript_cache_tx` 2162, `set_voice_transcript_record_inner` 2186 and `store_voice_transcript_record_inner` 2207–2234. The combined transaction prunes and updates the event before commit. `her/src/reserved2.rs` 615–617 clears holds, `drain_stt` 2025 matches key, token and job ID, and `settle_stt_item` 2076–2169 checks admission, mirrors and patches.
- `her-voice/src/server.rs` — `start` 255 saves one listener handle. `stop_inner` 289–294 signals, wakes and joins it. `accept_loop` 325 checks shutdown, increments the active count and rejects overflow. Lines 352–359 move the guard into a spawned worker without retaining its handle. `handle_connection` 524 sets a read deadline, then 703–720 decode and invoke inference. `her-voice/src/sherpa.rs` `load` 39 and `transcribe` 123–150 delimit the ready-engine assumption and serialized recognition. Health notices, inference quality and native model loading are outside the graph.

## VoiceResourceReservations

Two concurrent callers can be operators, library callers in the same or different conversations, or one of each. Use one runtime and one available slot per scope with no window rollover. Separate `speech` and `retry` cases follow one artifact and the competing filesystem actor. The first path can change between any two calls through consumption. The other source stays fixed. These scenarios separate scheduling facts from assumptions about external actors.

- **ConcurrentQuotaConservation** limits both confirmations and charges to one per scope. **Expected failure** when two same-scope callers finish `Check` before either commits, then each locks, transmits and confirms in order. The first commits and unlocks before the second locks. The second confirmation exceeds the allowance even before its charge.
- **CorrectBudgetScope** keeps operator traffic in the shared operator bucket and AI traffic in the requested conversation bucket. Charging the wrong scope could block an unrelated conversation.
- **ValidatedLibrarySource** requires object identity from resolution through processing or reference use. **Expected failure** if a writer replaces a file after `Resolve` or `Inspect` and before `Process`, or before `Synthesize` opens the reference. Path validation alone cannot pin the admitted audio.
- **TemporaryLifetime** requires the created WAV to survive its consumer and reach cleanup on return. **Expected failure** after `Create`, `Age` and a foreign `Sweep` while active. The consumer may lose its input.
- **SafeSweeping** permits removing a dead owner's file and protects active and unrelated entries. **Expected failure** on that same foreign sweep. An old timestamp can override a live owner, so another process could delete work in progress.
- **ProcessingFailureIsTerminalForArtifact** requires inspected, successfully processed material before staging or sending. **Expected failure** in `retry` if a failed first conversion leaves nonempty output and the WAV retry exits zero with no WAV at the existence check. The original path remains selected and can pass the final size check. A partial file could reach the gateway.

The last three witnesses depend on a second process sharing the staging directory past the age threshold, or a tool or filesystem that can leave inconsistent retry output. They do not establish a production occurrence. Same-PID, unrelated and linked entries are excluded from removal. Ordinary drop models a successful best-effort unlink. Synthesis allows an absent length header and rejects a supplied mismatch. Probe success is independent of file creation. The operator can choose a local path outside the library and omit the agent header. AI admission requires a valid token from body or header. Only the AI path supplies the epoch guard. Dry runs stop before sending. Optional readback and verification happen after settlement. `verify-voice-delivery-tla` owns single-send authority, recorded outcomes, forwards and fallback to text.

### Rust anchors and outer serialization

- `her/src/console.rs` 308, 9496–9508 and `dispatch_accepted_stream` 9559–9575 allow up to 128 connections and spawn separate threads. `handle_conn_with_migration` 9118–9166 releases the startup mutex before routing. `her/src/console_front.rs` `handle_http_request` 2310–2484 calls `her/src/console.rs` `route_with_caller` 7922 and the voice arms at 8963–8974. `her/src/console_voice.rs` `operator_send` 95, `ai_send` 133 and `ai_say_voice` 173 pass requests through without a shared quota lock. Two authorized operator requests suffice for the race.
- `her/src/voice_delivery.rs` — `operator_send_voice` 1393 checks at 1463, `ai_send_voice` 1613 at 1640 and `say_voice` 1775 at 1816. `budget_scope` 1358 prefixes the runtime. `her/src/voice.rs` `budget_check` 939–951 reads under a mutex and `budget_commit` 954–959 later appends under another acquisition. `her/src/recorded_send.rs` `send_chain` 36 serializes only the later part. In `send_processed` 1139 the lock at 1148 covers optional guarded transmission, settlement at 1207 and `commit_budget` at 1214. Confirmation and charging are separate calls. A stop between them can leave a confirmed send without an in-memory charge. Operator charging uses the check timestamp, AI uses commit time.
- `her/src/voice_delivery.rs` — `open_library` 447, `resolve_for_ai` 522, `resolve_for_operator` 613, `check_tts_ref_path_confinement` 662, `validate_emotion_refs_paths` 798, `resolve_tts_ref_audio` 827, `send_voice_core` 1073 and `admit_ai_voice` 1538. `her/src/voice.rs` `resolve_audio_source` 258, `run_tool` 374, `inspect_audio` 641 and `process_audio_volume` 838 pass paths. Lines 859–863 and 880–915 reopen the input pathname on retry (modeled by `RetryWav` updating `used[1]` to the current `version`), switch paths only on a successful existing WAV, and always adopt the retry status.
- `her/src/voice_tts.rs` — `synthesize` 140–187, `parse_temp_name` 213, `TempWav::create` 228, `sweep_stale` 257–287 and `drop` 291. Creation sweeps before exclusive creation and flush. A different PID and age over 600 seconds suffice even when the owner is alive. `her/src/voice_delivery.rs` 1909–1967 stages, inspects, calls the consumer and drops the WAV.

## Scratch mutations

The 8 expected failures have unmodified witnesses above. For the 20 expected holds, apply one literal substitution at a time to a fresh scratch copy of the named module. Check the named rule in isolation so an earlier baseline failure cannot mask the result. Restore the original before the next substitution.

### VisualInputAdmission.tla

- **TypeOK** `/\ revision' = 2` -> `/\ revision' = 3`
- **OriginalAdmissionCeiling** `captured' = IF msg \in Original THEN` -> `captured' = IF TRUE THEN`
- **ExactSourceBinding** `/\ KeyMatches /\ IdMatches` -> `/\ KeyMatches`
- **PrimaryRouteOnly** `IF route = "primary" THEN {msg} ELSE {}` -> `{msg}`
- **CompleteOfferRequired** `/\ phase = "take" /\ verified` -> `/\ phase \in {"take","partial"}`
- **NoRetiredVisualReplay** `archive' = archive \cup {1}` -> `archive' = archive`

### MediaBounds.tla

- **TypeOK** `/\ phase = "start" /\ stopped = FALSE` -> `/\ phase = "lost" /\ stopped = FALSE`
- **BoundedExtents** `last <= 4` -> `last <= 5`
- **CheckedCapacity** `area <= 4 /\ 2 * area <= 8` -> `area <= 8 /\ 2 * area <= 16`
- **CompleteSamples** `second \cap {0,1} = {}` -> `TRUE`
- **ValidPresentationClock** `/\ input.ticks = 2)` -> `/\ input.ticks <= 3)`
- **BoundedDecodedOutput** `Min(input.samples, 4 - pcm)` -> `input.samples`
- **CancellationPreservesBounds** `/\ phase = "ready" /\ ~stopped` -> `/\ phase = "ready"`

### TranscriptionPipeline.tla

- **TypeOK** `/\ token' = 2` -> `/\ token' = 3`
- **BoundedAdmission** `IF running = {} THEN {Peer} ELSE running` -> `running \cup {Peer}`
- **CorrectTranscriptTarget** `IF token = 1 THEN routed ELSE {}` -> `IF routed # {} THEN {Row(Peer)} ELSE {}`
- **CancellationDominatesLateResult** `routed' = IF handle THEN result ELSE {}` -> `routed' = result`
- **CoherentTranscriptCache** `events' = events \cup result` -> `events' = events`

### VoiceResourceReservations.tla

- **TypeOK** `/\ version' = 2` -> `/\ version' = 3`
- **CorrectBudgetScope** `bucket' = [bucket EXCEPT ![i] = Scope(i)]` -> `bucket' = [bucket EXCEPT ![i] = 1]`
