----------------------- MODULE VoiceDeliveryFallback -----------------------
(* One group reply at 34a298c8. The transcription listener is independent
 * of say_voice. The two forward callers share Recorded, not their guards.
 * Keep attempt writes separate from OneBot calls: neither send_chain nor
 * a successful append excludes a concurrent mute or permission change.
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
  /\ authority \in (IF Voice THEN {"allowed", "withdrawn", "suspended", "secret_refused"}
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

\* One effective mute and one loss of permission, with no lift or regrant.
\* Changes after dispatch can be deferred to the next decision.
CanChange ==
  phase \in {"voiceGuard", "begin", "check", "log", "dispatchCheck",
             "dispatch", "decide", "textAdmission"}

RecordMute ==
  /\ (phase = "admit" \/ CanChange)
  /\ mute = "unmuted"
  /\ mute' \in {"personal_muted", "whole_group_muted"}
  /\ UNCHANGED <<inputs, authority, voiceTool, items, reply, outputs, phase,
                 synth, textRoom, charged, onText, refusal>>

LosePermission ==
  /\ CanChange
  /\ authority = "allowed"
  /\ authority' \in (IF Chat THEN {"withdrawn"} ELSE {"withdrawn", "suspended"})
  /\ UNCHANGED <<inputs, voiceTool, mute, items, reply, outputs, phase,
                 synth, textRoom, charged, onText, refusal>>

DisableVoice ==
  /\ Voice
  /\ phase \in {"voiceGuard", "begin", "log", "dispatch"}
  /\ voiceTool
  /\ voiceTool' = FALSE
  /\ UNCHANGED <<inputs, authority, mute, items, reply, outputs, phase,
                 synth, textRoom, charged, onText, refusal>>

\* The Chat caller checks the group at Recorded::begin. Mimic also checks
\* before the initial content audit. A failed voice budget never calls TTS.
AdmissionError ==
  IF authority \in {"withdrawn", "suspended"} THEN "policy"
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

\* send_processed maps 409 to Plain and 403 to Refused. say_voice routes
\* Plain to tts_fallback_to_text even when the original reason was policy.
VoiceGuard ==
  /\ phase = "voiceGuard"
  /\ refusal' = IF authority # "allowed" \/ ~voiceTool THEN "policy"
                ELSE IF mute # "unmuted" THEN "mute" ELSE "none"
  /\ phase' = CASE refusal' = "policy" -> "decide"
                 [] refusal' = "mute" -> "finish"
                 [] OTHER -> "begin"
  /\ UNCHANGED <<inputs, policy, items, reply, outputs, synth, textRoom,
                 charged, onText>>

\* Recorded::begin checks active before writing intent. Only voice has
\* its last caller guard before begin. Other callers guard after intent.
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
  /\ phase' = IF Chat THEN "dispatchCheck" ELSE "dispatch"
  /\ UNCHANGED <<inputs, policy, reply, outputs, synth, textRoom,
                 charged, onText, refusal>>

\* chat::send_recorded_inline calls the reply guard again after syncing.
\* send_chat_text_probe checks authority and media Stop, not group_mute.
CheckDispatch ==
  /\ phase = "dispatchCheck"
  /\ IF authority # "allowed"
        THEN StopItem("policy", "cancelled")
        ELSE /\ phase' = "dispatch"
             /\ UNCHANGED <<inputs, policy, items, reply, outputs, synth,
                            textRoom, charged, onText, refusal>>

Dispatch ==
  /\ phase = "dispatch"
  /\ phase' = "wire"
  /\ fallback' = IF onText THEN "sent" ELSE fallback
  /\ UNCHANGED <<inputs, policy, items, reply, alert, synth, textRoom,
                 charged, onText, refusal>>

\* Classify one request. A missing forward outcome append is material to
\* fallback even though the caller knows that QQ refused the request.
SettleReply ==
  /\ phase = "wire"
  /\ \E result \in {"confirmed", "not_committed_tech", "not_committed_policy",
                    "not_committed_mute", "unknown"} :
       /\ SetItem(result)
       /\ phase' = IF result = "unknown" THEN "history" ELSE "decide"
       /\ mute' = IF result = "not_committed_mute" /\ mute = "unmuted"
                  THEN "personal_muted" ELSE mute
       /\ IF ~Voice /\ ~onText /\ result = "not_committed_tech"
             THEN /\ formatRejected' \in BOOLEAN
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

\* No primary outbox exists on synthesis failure or late Plain failure.
\* Voice ignores the forward-only format bit on non-mute gateway refusals.
VoiceEligible == primary \in {"none", "not_committed_tech", "not_committed_policy"}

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
  ELSE IF Voice /\ mute # "unmuted" THEN "mute"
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
  /\ (refusal \in {"policy", "mute"} \/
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
  \/ DisableVoice
  \/ Admit
  \/ Synthesize
  \/ VoiceGuard
  \/ BeginItem
  \/ PassGuard
  \/ CancelItem
  \/ SupersedeItem
  \/ WriteAttempt
  \/ CheckDispatch
  \/ Dispatch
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
                "dispatchCheck", "dispatch", "wire", "history", "decide",
                "textAdmission", "finish", "done"}
  /\ sidecar \in {"listening", "ready", "busy", "stopped"}
  /\ synth \in {"none", "ready", "synth_failed", "auth_rejected"}
  /\ authority \in {"allowed", "withdrawn", "suspended", "secret_refused"}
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
