----------------------- MODULE VoiceDeliveryFallback -----------------------
(* One group reply at 458fa401. Each durable attempt precedes transport
 * authority. The final check and transmit share that gate. Mute publication,
 * ordinary tool settings and the media deadline have independent ordering.
 *)
EXTENDS Naturals

VARIABLES
  route,          \* say_voice, Mimic forward, or Chat forward without/with media
  phase,          \* point in the caller or Recorded::settle
  sidecar,        \* independent her-voice listener or health observation
  synth,          \* outgoing GPT-SoVITS result
  authority,      \* conversation generation, pause or initial content audit
  voiceTool,      \* sendVoice can be disabled independently of sendMessage
  mute,           \* group_mute::effective
  room, textRoom, \* budget_check or reserve_send_quota result for each batch
  charged,        \* commit_budget called
  primary, textItem, onText,
  formatRejected, recordError, \* forward reply classification and append error
  evidence,       \* history candidate for the one lost reply
  refusal,        \* first local reason for stopping
  fallback, alert \* text dispatch and worker turn-failure notice decision

inputs == <<route, sidecar, room>>
policy == <<authority, voiceTool, mute>>
items == <<primary, textItem>>
reply == <<formatRejected, recordError, evidence>>
outputs == <<fallback, alert>>
vars == <<inputs, policy, items, reply, outputs, phase, synth, textRoom,
          charged, onText, refusal>>

Voice == route = "voice"
Chat == route \in {"chat", "media"}
Item == IF onText THEN textItem ELSE primary
SetItem(value) ==
  /\ primary' = IF onText THEN primary ELSE value
  /\ textItem' = IF onText THEN value ELSE textItem

Init ==
  /\ route \in {"voice", "tool", "chat", "media"}
  /\ phase = "admit"
  /\ sidecar = "listening"
  /\ synth = "none"
  /\ authority \in (IF Voice THEN {"allowed", "withdrawn", "suspended", "uncovered", "secret_refused"}
                     ELSE {"allowed", "secret_refused"})
  /\ voiceTool = TRUE
  /\ mute = "unmuted"
  /\ room \in (IF Chat THEN {TRUE} ELSE BOOLEAN)
  /\ textRoom = TRUE
  /\ charged = FALSE
  /\ primary = "none"
  /\ textItem = "none"
  /\ onText = FALSE
  /\ formatRejected = FALSE
  /\ recordError = FALSE
  /\ evidence = "none"
  /\ refusal = "none"
  /\ fallback = "none"
  /\ alert = "none"

\* Optional observation before admission. No outbound step reads this result.
ObserveListener ==
  /\ phase = "admit"
  /\ sidecar = "listening"
  /\ sidecar' \in {"ready", "busy", "stopped"}
  /\ UNCHANGED <<route, room, policy, items, reply, outputs, phase, synth,
                 textRoom, charged, onText, refusal>>

\* Phase encodes exclusive ownership. "wire" observes the first request
\* write, before releasing the gate. Later changes cannot revise this sample.
TransportHeld == phase \in {"dispatchCheck", "dispatch", "wire"}
CanChange ==
  phase \in {"voiceGuard", "begin", "check", "log", "acquire",
             "dispatchCheck", "dispatch", "pending", "writeUnknown",
             "connectFailed", "history", "decide", "textAdmission"}

RecordMute ==
  /\ (phase = "admit" \/ CanChange)
  /\ mute = "unmuted"
  /\ mute' \in {"personal_muted", "whole_group_muted"}
  /\ UNCHANGED <<inputs, authority, voiceTool, items, reply, outputs, phase,
                 synth, textRoom, charged, onText, refusal>>

LosePermission ==
  /\ CanChange
  /\ ~TransportHeld
  /\ authority = "allowed"
  /\ authority' \in (IF Chat THEN {"withdrawn"} ELSE {"withdrawn", "suspended", "uncovered"})
  /\ UNCHANGED <<inputs, voiceTool, mute, items, reply, outputs, phase,
                 synth, textRoom, charged, onText, refusal>>

\* A media deadline can expire even with all policy files held stable.
ExpireMedia ==
  /\ route = "media" /\ CanChange
  /\ authority = "allowed"
  /\ authority' = "media_stopped"
  /\ UNCHANGED <<inputs, voiceTool, mute, items, reply, outputs, phase,
                 synth, textRoom, charged, onText, refusal>>

DisableVoice ==
  /\ Voice /\ CanChange
  /\ voiceTool
  /\ voiceTool' = FALSE
  /\ UNCHANGED <<inputs, authority, mute, items, reply, outputs, phase,
                 synth, textRoom, charged, onText, refusal>>

\* The Chat caller checks the group at Recorded::begin. Mimic also checks
\* before the initial content audit. A failed voice budget never calls TTS.
AdmissionError ==
  IF authority \in {"withdrawn", "suspended", "uncovered"} THEN "policy"
  ELSE IF ~Chat /\ mute # "unmuted" THEN "mute"
  ELSE IF authority = "secret_refused" THEN "secret"
  ELSE IF ~room THEN "quota"
  ELSE "none"

Admit ==
  /\ phase = "admit"
  /\ refusal' = AdmissionError
  /\ phase' = IF AdmissionError # "none" THEN "finish"
              ELSE IF Voice THEN "synth" ELSE "begin"
  /\ UNCHANGED <<inputs, policy, items, reply, outputs, synth, textRoom,
                 charged, onText>>

\* HTTP 401/403 is a witness for the same non-200 Refused arm as any
\* other service refusal. A timeout represents a second synthesis failure.
Synthesize ==
  /\ phase = "synth"
  /\ synth' \in {"ready", "synth_failed", "auth_rejected"}
  /\ phase' = IF synth' = "ready" THEN "voiceGuard" ELSE "decide"
  /\ UNCHANGED <<inputs, policy, items, reply, outputs, textRoom, charged,
                 onText, refusal>>

\* Both reserved2_voice_guard failures are Cancelled, including a 409
\* withdrawal or a 403 service denial. Fallback reuses the same guard.
VoiceError ==
  IF authority # "allowed" \/ ~voiceTool THEN "policy"
  ELSE IF mute # "unmuted" THEN "mute" ELSE "none"

VoiceGuard ==
  /\ phase = "voiceGuard"
  /\ refusal' = VoiceError
  /\ phase' = IF VoiceError = "none" THEN "begin" ELSE "finish"
  /\ UNCHANGED <<inputs, policy, items, reply, outputs, synth, textRoom,
                 charged, onText>>

\* Recorded::begin checks active before writing intent. Voice has already
\* checked under the chain. Every path checks again after the attempt.
BeginItem ==
  /\ phase = "begin"
  /\ IF mute # "unmuted"
        THEN /\ phase' = "finish"
             /\ refusal' = IF refusal = "none" THEN "mute" ELSE refusal
             /\ UNCHANGED items
        ELSE /\ SetItem("intent")
             /\ phase' = IF Voice /\ ~onText THEN "log" ELSE "check"
             /\ UNCHANGED refusal
  /\ UNCHANGED <<inputs, policy, reply, outputs, synth, textRoom, charged, onText>>

\* Collapse successful hold polls into the last check. A new arrival can
\* instead supersede the unsent Mimic plan. Chat has no hold.
CanAttempt == authority = "allowed" /\ mute = "unmuted"

PassGuard ==
  /\ phase = "check"
  /\ CanAttempt
  /\ phase' = "log"
  /\ UNCHANGED <<inputs, policy, items, reply, outputs, synth, textRoom,
                 charged, onText, refusal>>

StopItem(reason, outcome) ==
  /\ SetItem(outcome)
  /\ refusal' = IF refusal = "none" THEN reason ELSE refusal
  /\ phase' = "finish"
  /\ UNCHANGED <<inputs, policy, reply, outputs, synth, textRoom, charged, onText>>

CancelItem ==
  /\ phase = "check"
  /\ ~CanAttempt
  /\ StopItem(IF authority # "allowed" THEN "policy" ELSE "mute", "cancelled")

SupersedeItem ==
  /\ phase = "check"
  /\ ~Chat /\ CanAttempt
  /\ StopItem("revision", "superseded")

WriteAttempt ==
  /\ phase = "log"
  /\ SetItem("attempted")
  /\ phase' = "acquire"
  /\ UNCHANGED <<inputs, policy, reply, outputs, synth, textRoom,
                 charged, onText, refusal>>

\* guarded_submission returns an outer error on lock failure. A busy
\* gate is an infrastructure error, distinct from a policy refusal.
AcquireAuthority ==
  /\ phase = "acquire"
  /\ phase' \in {"dispatchCheck", "cancel"}
  /\ UNCHANGED <<inputs, policy, items, reply, outputs, synth, textRoom,
                 charged, onText, refusal>>

\* Chat's final probe checks authority and media Stop. Its separate
\* group_mute::active read was BEFORE the durable attempt.
DispatchError ==
  IF Voice /\ ~onText THEN VoiceError
  ELSE IF authority # "allowed" THEN "policy"
  ELSE IF ~Chat /\ mute # "unmuted" THEN "mute"
  ELSE "none"

CheckDispatch ==
  /\ phase = "dispatchCheck"
  /\ refusal' = DispatchError
  /\ phase' = IF DispatchError = "none" THEN "dispatch" ELSE "cancel"
  /\ UNCHANGED <<inputs, policy, items, reply, outputs, synth, textRoom,
                 charged, onText>>

\* An outer error releases authority before the cancellation append.
RecordCancellation ==
  /\ phase = "cancel"
  /\ StopItem(refusal, "cancelled")

\* A failure before the first write has no pending response or format bit.
ConnectFailed ==
  /\ phase = "dispatch"
  /\ phase' = "connectFailed"
  /\ UNCHANGED <<inputs, policy, items, reply, outputs, synth, textRoom,
                 charged, onText, refusal>>

\* transmit_payload / transmit_record starts writing with authority held.
Dispatch ==
  /\ phase = "dispatch"
  /\ phase' = "wire"
  /\ fallback' = IF onText THEN "sent" ELSE fallback
  /\ UNCHANGED <<inputs, policy, items, reply, alert, synth, textRoom,
                 charged, onText, refusal>>

\* Returning from transmit drops the gate. An attempted write can already
\* be uncertain. Only a complete request yields a PendingResponse to read.
ReleaseAuthority ==
  /\ phase = "wire"
  /\ phase' \in {"pending", "writeUnknown"}
  /\ UNCHANGED <<inputs, policy, items, reply, outputs, synth, textRoom,
                 charged, onText, refusal>>

Outcomes ==
  CASE phase = "connectFailed" -> {"not_committed_tech"}
    [] phase = "writeUnknown" -> {"unknown"}
    [] OTHER -> {"confirmed", "not_committed_tech", "not_committed_policy",
                 "not_committed_mute", "unknown"}

\* Read a pending reply or use the returned transmit error, then append
\* the outcome. An unknown must reach a separate history decision.
SettleReply ==
  /\ phase \in {"pending", "connectFailed", "writeUnknown"}
  /\ \E result \in Outcomes :
       /\ SetItem(result)
       /\ phase' = IF result = "unknown" THEN "history" ELSE "decide"
       /\ mute' = IF result = "not_committed_mute" /\ mute = "unmuted"
                  THEN "personal_muted" ELSE mute
       /\ IF ~Voice /\ ~onText /\ result = "not_committed_tech"
             THEN /\ formatRejected' \in (IF phase = "pending" THEN BOOLEAN ELSE {FALSE})
                  /\ recordError' \in BOOLEAN
             ELSE UNCHANGED <<formatRejected, recordError>>
       /\ IF result = "unknown"
             THEN evidence' \in ({"missing", "claimed"} \cup
                    {IF onText THEN "text" ELSE IF Voice THEN "record" ELSE "digest"})
             ELSE UNCHANGED evidence
  /\ UNCHANGED <<inputs, authority, voiceTool, outputs, synth, textRoom,
                 charged, onText, refusal>>

\* Live forward calls pass no expected IDs. An unclaimed candidate must
\* have an ID whose fetched nodes match. The other proofs are typed too.
ProofFound == evidence # "claimed" /\ evidence # "missing"

CheckHistory ==
  /\ phase = "history"
  /\ SetItem(IF ProofFound THEN "confirmed" ELSE "unknown")
  /\ phase' = "decide"
  /\ UNCHANGED <<inputs, policy, reply, outputs, synth, textRoom, charged,
                 onText, refusal>>

ForwardEligible ==
  /\ primary = "not_committed_tech"
  /\ formatRejected
  /\ ~recordError
  /\ mute = "unmuted"

\* Only synthesis failure reaches this decision without a primary item.
\* say_voice also sends non-mute gateway denials to tts_fallback_to_text.
VoiceEligible ==
  (primary = "none" /\ synth \in {"synth_failed", "auth_rejected"}) \/
  primary \in {"not_committed_tech", "not_committed_policy"}

DecideFallback ==
  /\ phase = "decide"
  /\ LET start == ~onText /\ (IF Voice THEN VoiceEligible ELSE ForwardEligible)
     IN /\ phase' = IF start THEN "textAdmission" ELSE "finish"
        /\ onText' = (onText \/ start)
        /\ textRoom' \in (IF start /\ ~Chat THEN BOOLEAN ELSE {textRoom})
  /\ charged' = (Voice /\ primary = "confirmed")
  /\ UNCHANGED <<inputs, policy, items, reply, outputs, synth, refusal>>

\* One fitting part. Mimic reserves again and checks the original epoch.
\* Chat keeps the chain and enters a fresh Recorded batch directly.
TextError ==
  IF Chat THEN "none"
  ELSE IF Voice /\ VoiceError # "none" THEN VoiceError
  ELSE IF authority = "withdrawn" THEN "policy"
  ELSE IF ~textRoom THEN "quota"
  ELSE "none"

AdmitText ==
  /\ phase = "textAdmission"
  /\ refusal' = IF refusal = "none" THEN TextError ELSE refusal
  /\ phase' = IF TextError = "none" THEN "begin" ELSE "finish"
  /\ UNCHANGED <<inputs, policy, items, reply, outputs, synth, textRoom,
                 charged, onText>>

\* A Chat guard refusal is wrapped before the worker tests cancellation
\* prefixes. Only a media turn promotes a revoked guard to Cancelled.
\* The alert means notify_notice was invoked, irrespective of rate limits.
MediaCancelled == route = "media" /\ refusal = "policy"
BridgeFailure ==
  /\ Chat
  /\ ~MediaCancelled
  /\ ~recordError
  /\ ((Item = "cancelled" /\ refusal = "none") \/
      refusal \in {"policy", "mute"} \/
      Item \in {"not_committed_tech", "not_committed_policy", "not_committed_mute"})

Finish ==
  /\ phase = "finish"
  /\ phase' = "done"
  /\ fallback' = IF fallback = "sent" THEN "sent" ELSE "suppressed"
  /\ alert' = IF BridgeFailure THEN "alerted" ELSE "suppressed"
  /\ UNCHANGED <<inputs, policy, items, reply, synth, textRoom, charged,
                 onText, refusal>>

Done ==
  /\ phase = "done"
  /\ UNCHANGED vars

Next ==
  \/ ObserveListener
  \/ RecordMute
  \/ LosePermission
  \/ ExpireMedia
  \/ DisableVoice
  \/ Admit
  \/ Synthesize
  \/ VoiceGuard
  \/ BeginItem
  \/ PassGuard
  \/ CancelItem
  \/ SupersedeItem
  \/ WriteAttempt
  \/ AcquireAuthority
  \/ CheckDispatch
  \/ RecordCancellation
  \/ ConnectFailed
  \/ Dispatch
  \/ ReleaseAuthority
  \/ SettleReply
  \/ CheckHistory
  \/ DecideFallback
  \/ AdmitText
  \/ Finish
  \/ Done

Spec == Init /\ [][Next]_vars

\* --- Safety invariants ---

ItemStates == {"none", "intent", "attempted", "confirmed", "not_committed_tech",
               "not_committed_policy", "not_committed_mute", "unknown",
               "cancelled", "superseded"}

TypeOK ==
  /\ route \in {"voice", "tool", "chat", "media"}
  /\ phase \in {"admit", "synth", "voiceGuard", "begin", "check", "log",
                "acquire", "dispatchCheck", "dispatch", "cancel", "wire",
                "pending", "connectFailed", "writeUnknown", "history", "decide",
                "textAdmission", "finish", "done"}
  /\ (TransportHeld => Item = "attempted")
  /\ sidecar \in {"listening", "ready", "busy", "stopped"}
  /\ synth \in {"none", "ready", "synth_failed", "auth_rejected"}
  /\ authority \in {"allowed", "withdrawn", "suspended", "uncovered", "media_stopped", "secret_refused"}
  /\ voiceTool \in BOOLEAN
  /\ mute \in {"unmuted", "personal_muted", "whole_group_muted"}
  /\ room \in BOOLEAN
  /\ textRoom \in BOOLEAN
  /\ charged \in BOOLEAN
  /\ primary \in ItemStates
  /\ textItem \in ItemStates
  /\ onText \in BOOLEAN
  /\ formatRejected \in BOOLEAN
  /\ recordError \in BOOLEAN
  /\ evidence \in {"none", "missing", "claimed", "text", "record", "digest"}
  /\ refusal \in {"none", "policy", "mute", "quota", "revision", "secret"}
  /\ fallback \in {"none", "sent", "suppressed"}
  /\ alert \in {"none", "alerted", "suppressed"}

FallbackRequiresDefiniteFailure ==
  onText =>
    /\ (primary = "not_committed_tech" \/
        (Voice /\ primary = "none" /\ synth \in {"synth_failed", "auth_rejected"}))
    /\ (~Voice => (formatRejected /\ ~recordError))

GuardRefusalPreserved ==
  refusal # "none" =>
    /\ phase # "textAdmission"
    /\ fallback # "sent"
    /\ alert # "alerted"
    /\ (phase = "done" => (fallback = "suppressed" /\ alert = "suppressed"))

NoMutedDispatch ==
  phase = "wire" => mute = "unmuted"

AuthorityAtDispatch ==
  phase = "wire" =>
    /\ authority = "allowed"
    /\ ((Voice /\ ~onText) => voiceTool)

LostReplyNeedsProof ==
  evidence # "none" =>
    /\ phase \in {"history", "decide", "finish", "done"}
    /\ (phase = "history" => Item = "unknown")
    /\ (phase # "history" =>
          Item = (IF evidence \in {"text", "record", "digest"} THEN "confirmed" ELSE "unknown"))
    /\ (evidence = "text" => onText)
    /\ (evidence = "record" => (Voice /\ ~onText))
    /\ (evidence = "digest" => (~Voice /\ ~onText))

AdmissionAndBudget ==
  /\ (phase = "synth" => (Voice /\ authority = "allowed" /\ voiceTool /\ room))
  /\ (synth # "none" => (Voice /\ room))
  /\ (primary # "none" => room)
  /\ (Voice /\ primary # "none" => synth = "ready")
  /\ (authority = "secret_refused" => (synth = "none" /\ primary = "none" /\ ~onText))
  /\ (fallback = "sent" => (room /\ textRoom))
  /\ (charged => (Voice /\ primary = "confirmed"))
  /\ (phase = "done" /\ Voice /\ primary = "confirmed" => charged)

=============================================================================
