-------------------------- MODULE MimicWakeWaitLease --------------------------
(* One conversation at 458fa401. See SKILL.md for the bounds and gate order. *)
EXTENDS Naturals

VARIABLES
  phase, revision, grant, paused, epoch, mode, handover, resetEpoch, resetCount,
  proof, peerWon, sample, manual, bootstrapSent, reason, sameDeadline,
  counted, reachOutPending, pendingWakeRollback, cached,
  requestRevision, receipts,
  booked, waitLen, waits, running, owners, witness, observed

Policy == <<revision, grant, paused>>
Session == <<epoch, mode, handover, resetEpoch, resetCount>>
Read == <<proof, peerWon, sample>>
Job == <<manual, bootstrapSent, reason, sameDeadline>>
Books == <<counted, reachOutPending, pendingWakeRollback, cached>>
Packet == <<requestRevision, receipts>>
Leases == <<booked, waitLen, waits, running, owners, witness, observed>>
vars == <<phase, Policy, Session, Read, Job, Books, Packet, Leases>>

\* Ghost values distinguish writes that truncate the marker. Rust compares
\* the marker bytes and config stamp, not a sampled conversation token.
Stamp == [rev |-> revision, token |-> epoch, pause |-> paused,
          count |-> resetCount, deadline |-> sameDeadline]
InitialStamp == [rev |-> "p1", token |-> "e1", pause |-> FALSE,
                 count |-> 0, deadline |-> TRUE]

BookedCount ==
  (IF "agent_e1" \in booked THEN 1 ELSE 0) +
  (IF "agent_e2" \in booked THEN 1 ELSE 0)

\* Independent entry points avoid crossing two concurrent Hub::tick calls.
\* The saved rollback is an existing record, never fabricated by a failed write.
Init ==
  /\ phase \in {"inbound", "manual", "timer", "reminder", "request", "waiting", "repair"}
  /\ revision = "p1"
  /\ grant = "granted"
  /\ paused = FALSE
  /\ epoch = "e1"
  /\ resetEpoch = 0
  /\ resetCount = 0
  /\ mode = "mimic"
  /\ handover = (phase = "waiting")
  /\ proof = "none"
  /\ peerWon = FALSE
  /\ sample = InitialStamp
  /\ manual = "empty"
  /\ bootstrapSent \in (IF phase = "manual" THEN BOOLEAN ELSE {phase # "inbound"})
  /\ reason \in (CASE phase = "timer" -> {"timeout", "proactiveCheck"}
                   [] phase = "reminder" -> {"reminder"}
                   [] phase = "repair" -> {"atMention"}
                   [] OTHER -> {"none"})
  /\ sameDeadline = TRUE
  /\ counted = (phase = "repair")
  /\ reachOutPending = FALSE
  /\ pendingWakeRollback = (phase = "repair")
  /\ cached = FALSE
  /\ requestRevision = "none"
  /\ receipts = (IF phase = "request" THEN {1} ELSE {})
  /\ booked = {}
  /\ waitLen = 0
  /\ waits = [i \in 1..2 |-> "none"]
  /\ running = {}
  /\ owners = {}
  /\ witness = 0
  /\ observed = 0

\* --- One settings edit or pause, one generation change ---
\* A verified reader retains the social gate until the protected action.
Window ==
  /\ proof # "verified"
  /\ \/ phase = "inbound" /\ proof = "reading"
     \/ phase \in {"voice", "patch", "patched", "first", "ready", "request", "reminder", "queued"}
     \/ phase = "waiting" /\ (waitLen < 2 \/ running # {})

EditPolicy ==
  /\ Window
  /\ revision = "p1" /\ ~paused
  /\ revision' = "p2"
  /\ grant' \in {"granted", "withdrawn", "uncovered", "disabled"}
  /\ UNCHANGED <<phase, paused, Session, Read, Job, Books, Packet, Leases>>

Pause ==
  /\ Window
  /\ revision = "p1" /\ ~paused
  /\ paused' = TRUE
  /\ UNCHANGED <<phase, revision, grant, Session, Read, Job, Books, Packet, Leases>>

Rotate ==
  /\ Window
  /\ epoch = "e1" /\ resetCount = 0
  /\ grant = "granted"
  /\ epoch' = "e2"
  /\ mode' \in {"mimic", "chatonly"}
  /\ UNCHANGED <<phase, Policy, handover, resetEpoch, resetCount, Read, Job, Books, Packet, Leases>>

\* A per-key reset records its ledger row before publishing the projection.
\* Include a failed publication with the old token and a new count.
VoiceWindow == phase \in {"inbound", "voice", "patch", "patched", "first"}

ResetSession ==
  /\ Window /\ (VoiceWindow \/ phase = "waiting")
  /\ epoch = "e1" /\ resetCount = 0 /\ grant = "granted"
  /\ resetCount' = 1
  /\ epoch' \in (IF VoiceWindow THEN {"e1", "e2"} ELSE {"e2"})
  /\ handover' = FALSE
  /\ bootstrapSent' = FALSE
  /\ witness' = 0
  /\ UNCHANGED <<phase, Policy, mode, resetEpoch, Read, manual, reason, sameDeadline,
                  Books, Packet, booked, waitLen, waits, running, owners, observed>>

\* A new reset root replaces the old projection. e2 includes absence of
\* the original conversation here. No wait or new token is minted on this path.
GlobalReset ==
  /\ Window /\ VoiceWindow
  /\ epoch = "e1" /\ resetCount = 0 /\ grant = "granted" /\ ~paused
  /\ resetEpoch' = 1
  /\ epoch' = "e2"
  /\ UNCHANGED <<phase, Policy, mode, handover, resetCount, Read, Job, Books, Packet, Leases>>

RevokeSession ==
  /\ Window
  /\ grant \in {"withdrawn", "uncovered"}
  /\ epoch = "e1" /\ resetCount = 0
  /\ epoch' = "e2"
  /\ handover' = FALSE
  /\ bootstrapSent' = FALSE
  /\ UNCHANGED <<phase, Policy, mode, resetEpoch, resetCount, Read, manual, reason, sameDeadline,
                  Books, Packet, Leases>>

\* --- PolicyRead in inbound_credentials and acquire_wake_policy ---
BeginRead ==
  /\ phase \in {"inbound", "first", "queued", "reminder", "ready", "request"}
  /\ proof = "none"
  /\ proof' = "reading"
  /\ sample' = Stamp
  /\ UNCHANGED <<phase, Policy, Session, peerWon, Job, Books, Packet, Leases>>

PeerFinishes ==
  /\ proof = "reading"
  /\ ~peerWon /\ sample = Stamp
  /\ peerWon' = TRUE
  /\ UNCHANGED <<phase, Policy, Session, proof, sample, Job, Books, Packet, Leases>>

MarkerMatches ==
  /\ ~peerWon
  /\ sample = Stamp

VerifyRead ==
  /\ proof = "reading"
  /\ MarkerMatches
  /\ proof' = "verified"
  /\ UNCHANGED <<phase, Policy, Session, peerWon, sample, Job, Books, Packet, Leases>>

EndRead ==
  /\ proof' = "none"
  /\ peerWon' = FALSE
  /\ sample' = InitialStamp

RetryRead ==
  /\ proof = "reading" /\ ~MarkerMatches
  /\ phase' = IF phase = "reminder" THEN "dueHeld" ELSE "retry"
  /\ EndRead
  /\ UNCHANGED <<Policy, Session, Job, Books, Packet, Leases>>

\* --- Stamped, idle voice input. Admission and the submitted token are
\* fixed at Mimic, root 0, count 0 and e1. The tick may outlive its cfg.
RecordVoice ==
  /\ phase = "inbound" /\ proof = "verified"
  /\ phase' = "voice"
  /\ EndRead
  /\ UNCHANGED <<Policy, Session, Job, Books, Packet, Leases>>

RecheckVoice ==
  /\ phase = "voice"
  /\ phase' = IF grant \in {"withdrawn", "uncovered"} /\ epoch = "e1" THEN "retry"
              ELSE IF mode # "mimic" \/ resetEpoch # 0 \/ resetCount # 0 THEN "skipped"
              ELSE IF epoch # "e1" \/ grant # "granted" \/ paused THEN "skipped"
              ELSE "patch"
  /\ UNCHANGED <<Policy, Session, Read, Job, Books, Packet, Leases>>

PatchVoice ==
  /\ phase = "patch"
  /\ phase' = IF epoch = "e1" THEN "patched" ELSE "skipped"
  /\ UNCHANGED <<Policy, Session, Read, Job, Books, Packet, Leases>>

RecheckToken ==
  /\ phase = "patched"
  /\ phase' = IF epoch = "e1" THEN "first" ELSE "skipped"
  /\ UNCHANGED <<Policy, Session, Read, Job, Books, Packet, Leases>>

\* The tick's positive precheck cannot replace the final locked checks.
\* One possible switch means Mimic also matches both original mode stamps.
InboundCurrent ==
  /\ mode = "mimic" /\ grant = "granted"
  /\ epoch = "e1" /\ ~paused
  /\ resetEpoch = 0 /\ resetCount = 0

ClaimFirst ==
  /\ phase = "first" /\ proof = "verified"
  /\ phase' = IF InboundCurrent /\ ~bootstrapSent THEN "firstClaimed" ELSE "skipped"
  /\ bootstrapSent' = (bootstrapSent \/ InboundCurrent)
  /\ EndRead
  /\ UNCHANGED <<Policy, Session, manual, reason, sameDeadline, Books, Packet, Leases>>

\* --- Manual queue and the scheduler ---
\* Start at a successful, authorized queue_admin_wake write under the gate.
QueueManual ==
  /\ phase = "manual"
  /\ manual' = "queued_e1"
  /\ reason' = IF bootstrapSent THEN "admin" ELSE "bootstrap"
  /\ bootstrapSent' = TRUE
  /\ phase' = "queued"
  /\ UNCHANGED <<Policy, Session, Read, sameDeadline, Books, Packet, Leases>>

\* A changed mode leaves the head in place. Other refusals consume it.
TakeManual ==
  /\ phase = "queued" /\ proof = "verified"
  /\ manual' = IF mode # "mimic" THEN manual
               ELSE IF epoch # "e1" THEN "discarded"
               ELSE IF grant # "granted" \/ paused THEN "blocked" ELSE "settled"
  /\ phase' = IF manual' = "settled" THEN "taken" ELSE "skipped"
  /\ EndRead
  /\ UNCHANGED <<Policy, Session, bootstrapSent, reason, sameDeadline, Books, Packet, Leases>>

\* Idle driver, one due one-shot. The schedule write has no token check.
\* Even a consumed reminder must pass a separate dispatch claim.
SyncSchedule ==
  /\ phase = "reminder" /\ proof = "verified"
  /\ phase' = IF mode = "mimic" /\ grant = "granted" /\ ~paused THEN "scheduled" ELSE "dueHeld"
  /\ EndRead
  /\ UNCHANGED <<Policy, Session, Job, Books, Packet, Leases>>

\* Free driver, no throttling. The tick sampled admission before the race.
FireDue ==
  /\ phase \in {"timer", "taken", "scheduled"}
  /\ phase' = "ready"
  /\ UNCHANGED <<Policy, Session, Read, Job, Books, Packet, Leases>>

EditSleep ==
  /\ Window
  /\ phase = "ready"
  /\ reason = "timeout"
  /\ sameDeadline
  /\ sameDeadline' = FALSE
  /\ UNCHANGED <<phase, Policy, Session, Read, manual, bootstrapSent, reason,
                  Books, Packet, Leases>>

\* RuntimeWakeStore::update_for_claim uses acquire_wake_policy and the
\* same gate for update_wake_locked. Assume a nonempty expected token.
CanClaim ==
  /\ grant = "granted" /\ ~paused
  /\ mode = "mimic"
  /\ epoch = "e1"
  /\ reason # "timeout" \/ sameDeadline

ClaimWake ==
  /\ phase = "ready" /\ proof = "verified"
  /\ CanClaim
  /\ phase' = "preparing"
  /\ proof' = "claimed"
  /\ counted' = TRUE
  /\ reachOutPending' = (reason = "proactiveCheck")
  /\ UNCHANGED <<Policy, Session, peerWon, sample, Job, pendingWakeRollback, cached,
                  Packet, Leases>>

RefuseWake ==
  /\ phase = "ready" /\ proof = "verified"
  /\ ~CanClaim
  /\ phase' = IF grant \in {"withdrawn", "uncovered"} THEN "refused"
              ELSE IF mode # "mimic" \/ paused \/ grant = "disabled" THEN "suspended"
              ELSE IF epoch # "e1" THEN "invalidated"
              ELSE "rescheduled"
  /\ EndRead
  /\ UNCHANGED <<Policy, Session, Job, Books, Packet, Leases>>

Launch ==
  /\ phase = "preparing"
  /\ phase' = "launched"
  /\ UNCHANGED <<Policy, Session, Read, Job, Books, Packet, Leases>>

FailPreparation ==
  /\ phase = "preparing"
  /\ phase' = "failed"
  /\ UNCHANGED <<Policy, Session, Read, Job, Books, Packet, Leases>>

DeferRollback ==
  /\ phase = "failed"
  /\ phase' = "deferred"
  /\ cached' = TRUE
  /\ UNCHANGED <<Policy, Session, Read, Job, counted, reachOutPending,
                  pendingWakeRollback, Packet, Leases>>

\* Matching lastWakeAt, no newer claim. rollback_wake_inner restores
\* count/time/reason but does not restore bootstrapSent or reachOutPending.
Rollback ==
  /\ phase \in {"failed", "deferred", "repair"}
  /\ phase' = "rolledBack"
  /\ counted' = FALSE
  /\ pendingWakeRollback' = FALSE
  /\ cached' = FALSE
  /\ UNCHANGED <<Policy, Session, Read, Job, reachOutPending, Packet, Leases>>

\* --- Normal snapshot replacement with one physical grant for e1 ---
\* No front-end settings survive into this decision. Assume a matching
\* open turn, both messages fit, and the packet is non-null.
OfferAllowed ==
  /\ mode = "mimic" /\ ~paused
  /\ grant = "granted" /\ epoch = "e1"

GrantOffer ==
  /\ phase = "request" /\ proof = "verified"
  /\ OfferAllowed
  /\ phase' = "offered"
  /\ requestRevision' = sample.rev
  /\ receipts' = IF sample.rev = "p1" THEN {1, 2} ELSE {1}
  /\ EndRead
  /\ UNCHANGED <<Policy, Session, Job, Books, Leases>>

DenyOffer ==
  /\ phase = "request" /\ proof = "verified"
  /\ ~OfferAllowed
  /\ phase' = "denied"
  /\ receipts' = receipts
  /\ EndRead
  /\ UNCHANGED <<Policy, Session, Job, Books, requestRevision, Leases>>

\* console_agent.rs:53 clears before assembly and the expiry test at 59.
ExpireOffer ==
  /\ phase = "request" /\ proof = "verified"
  /\ OfferAllowed
  /\ phase' = "expired"
  /\ receipts' = {}
  /\ EndRead
  /\ UNCHANGED <<Policy, Session, Job, Books, requestRevision, Leases>>

\* --- WaitLease generations, distinct from token epochs ---
Agent == IF epoch = "e1" THEN "agent_e1" ELSE "agent_e2"
Holder == IF owners = {} THEN "none" ELSE waits[CHOOSE i \in owners : TRUE]
Authorized(i) ==
  \/ waits[i] = "console"
  \/ waits[i] = Agent /\ mode = "mimic" /\ grant = "granted" /\ ~paused

\* Bounded generations index the handler sequence. Map insertion replaces
\* the owner even if the previous handler has not returned.
Acquire(who) ==
  /\ phase = "waiting"
  /\ waitLen < 2
  /\ booked' = booked \ {who}
  /\ waitLen' = waitLen + 1
  /\ waits' = [waits EXCEPT ![waitLen + 1] = who]
  /\ running' = running \cup {waitLen + 1}
  /\ owners' = {waitLen + 1}
  /\ UNCHANGED <<phase, Policy, Session, Read, Job, Books, Packet,
                  witness, observed>>

\* Wait budget admission and map insertion use different locks. Keep the
\* original caller even if a new session reserves its own slot in between.
ReserveAgent ==
  /\ phase = "waiting"
  /\ waitLen + BookedCount < 2
  /\ Agent \notin booked
  /\ mode = "mimic"
  /\ grant = "granted"
  /\ ~paused
  /\ booked' = booked \cup {Agent}
  /\ UNCHANGED <<phase, Policy, Session, Read, Job, Books, Packet,
                  waitLen, waits, running, owners, witness, observed>>

AgentWait ==
  \E who \in booked : Acquire(who)

ConsoleWait ==
  /\ waitLen + BookedCount < 2
  /\ Holder \in {"none", "console"}
  /\ Acquire("console")

PublishWait ==
  /\ phase = "waiting"
  /\ \E i \in owners :
       /\ waits[i] # "console"
       /\ Authorized(i)
       /\ witness # i
       /\ witness' = i
  /\ UNCHANGED <<phase, Policy, Session, Read, Job, Books, Packet,
                  booked, waitLen, waits, running, owners, observed>>

\* probe_observation_wait filters the persisted messages witness by epoch.
\* A stale handler can still occupy the map until its next poll or drop.
Probe ==
  IF witness = 0 THEN 0
  ELSE IF waits[witness] = Agent THEN witness ELSE 0

\* Successful quiet messages wait at the gated result check. Stop before Drop.
Observe ==
  /\ phase = "waiting"
  /\ \E i \in running :
       /\ i \in owners
       /\ Authorized(i)
       /\ waits[i] = "console" \/ witness = i
       /\ observed' = i
  /\ phase' = "observed"
  /\ UNCHANGED <<Policy, Session, Read, Job, Books, Packet,
                  booked, waitLen, waits, running, owners, witness>>

Release(i) ==
  /\ running' = running \ {i}
  /\ owners' = owners \ {i}
  /\ witness' = IF witness = i THEN 0 ELSE witness
  /\ UNCHANGED <<phase, Policy, Session, Read, Job, Books, Packet, booked, waitLen, waits, observed>>

Superseded ==
  /\ phase = "waiting"
  /\ \E i \in running : i \notin owners /\ Release(i)

RefuseWait ==
  /\ phase = "waiting"
  /\ \E i \in owners : ~Authorized(i) /\ Release(i)

Terminal ==
  {"dueHeld", "retry", "skipped", "firstClaimed", "refused", "suspended", "invalidated",
   "rescheduled", "launched", "rolledBack", "offered", "denied", "expired", "observed"}

Done ==
  /\ \/ phase \in Terminal
     \/ phase = "waiting" /\ waitLen = 2 /\ running = {}
  /\ UNCHANGED vars

Next ==
  \/ EditPolicy
  \/ Pause
  \/ Rotate
  \/ ResetSession
  \/ GlobalReset
  \/ RevokeSession
  \/ BeginRead
  \/ PeerFinishes
  \/ VerifyRead
  \/ RetryRead
  \/ RecordVoice
  \/ RecheckVoice
  \/ PatchVoice
  \/ RecheckToken
  \/ ClaimFirst
  \/ QueueManual
  \/ TakeManual
  \/ FireDue
  \/ EditSleep
  \/ ClaimWake
  \/ RefuseWake
  \/ Launch
  \/ FailPreparation
  \/ DeferRollback
  \/ Rollback
  \/ SyncSchedule
  \/ GrantOffer
  \/ DenyOffer
  \/ ExpireOffer
  \/ ReserveAgent
  \/ AgentWait
  \/ ConsoleWait
  \/ PublishWait
  \/ Observe
  \/ Superseded
  \/ RefuseWait
  \/ Done

Spec == Init /\ [][Next]_vars

\* --- Safety invariants ---
TypeOK ==
  /\ phase \in (Terminal \cup {"inbound", "voice", "patch", "patched", "first",
       "manual", "queued", "taken", "timer", "scheduled", "ready", "preparing", "failed",
       "deferred", "repair", "request", "reminder", "waiting"})
  /\ revision \in {"p1", "p2"}
  /\ grant \in {"granted", "withdrawn", "uncovered", "disabled"}
  /\ paused \in BOOLEAN
  /\ resetEpoch \in 0..1
  /\ resetCount \in 0..1
  /\ epoch \in {"e1", "e2"}
  /\ mode \in {"mimic", "chatonly"}
  /\ handover \in BOOLEAN
  /\ proof \in {"none", "reading", "verified", "claimed"}
  /\ peerWon \in BOOLEAN
  /\ sample \in [rev : {"p1", "p2"}, token : {"e1", "e2"}, pause : BOOLEAN,
                 count : 0..1, deadline : BOOLEAN]
  /\ manual \in {"empty", "queued_e1", "settled", "discarded", "blocked"}
  /\ bootstrapSent \in BOOLEAN
  /\ reason \in {"none", "bootstrap", "admin", "timeout", "proactiveCheck", "reminder", "atMention"}
  /\ sameDeadline \in BOOLEAN
  /\ counted \in BOOLEAN
  /\ reachOutPending \in BOOLEAN
  /\ pendingWakeRollback \in BOOLEAN
  /\ cached \in BOOLEAN
  /\ requestRevision \in {"none", "p1", "p2"}
  /\ receipts \in {{}, {1}, {1, 2}}
  /\ booked \subseteq {"agent_e1", "agent_e2"}
  /\ waitLen \in 0..2
  /\ waitLen + BookedCount \in 0..2
  /\ \A i \in 1..2 : waits[i] \in (IF i <= waitLen THEN {"agent_e1", "agent_e2", "console"} ELSE {"none"})
  /\ running \subseteq (1..waitLen)
  /\ owners \subseteq running
  /\ Holder \in {"none", "agent_e1", "agent_e2", "console"}
  /\ witness \in (running \cup {0})
  /\ observed \in (running \cup {0})

PolicyProofCurrent ==
  proof = "verified" =>
    /\ ~peerWon
    /\ sample = Stamp
    /\ (phase = "inbound" => revision = "p1" /\ epoch = "e1")

WakeAuthorityCurrent ==
  /\ ((proof = "claimed" \/ phase = "offered") =>
       /\ grant = "granted"
       /\ mode = "mimic"
       /\ ~paused
       /\ epoch = "e1")
  /\ (phase = "scheduled" => mode = "mimic" /\ grant = "granted" /\ ~paused)
  /\ (phase = "offered" =>
       /\ requestRevision = revision
       /\ (revision = "p2" => receipts \subseteq {1}))
  /\ (proof = "claimed" /\ reason = "timeout" => sameDeadline)

DenialPreservesReceipts ==
  phase \in {"denied", "expired"} => receipts = {1}

VisibleHandover == handover /\ epoch = "e1"

SingleCurrentWait ==
  /\ \A a, b \in owners : a = b
  /\ owners = (IF waitLen \in running THEN {waitLen} ELSE {})
  /\ (Holder = "console" => \A i \in running : waits[i] = "console")
  \* Test immediate retirement as well as eligibility to authorize sleep.
  /\ (epoch = "e2" => Holder # "agent_e1")
  /\ (Probe # 0 => Probe \in owners /\ waits[Probe] = Agent)
  /\ (observed # 0 =>
       /\ observed \in owners
       /\ waits[observed] = "console" \/
            (waits[observed] = Agent /\ grant = "granted" /\ mode = "mimic" /\ ~paused))

FreshBootstrap ==
  /\ (epoch = "e2" => ~VisibleHandover)
  /\ (phase = "firstClaimed" =>
       /\ epoch = "e1"
       /\ mode = "mimic"
       /\ grant = "granted"
       /\ ~paused
       /\ resetEpoch = 0
       /\ resetCount = 0
       /\ bootstrapSent)
  /\ (phase = "taken" =>
       /\ epoch = "e1" /\ manual = "settled"
       /\ grant = "granted" /\ ~paused /\ mode = "mimic")
  /\ (manual = "discarded" => epoch = "e2")

LaunchSettlementClean ==
  /\ (phase \in {"rolledBack", "launched"} => ~pendingWakeRollback /\ ~cached)
  /\ (phase = "launched" => counted)
  /\ (phase = "rolledBack" =>
       /\ ~counted
       /\ ~reachOutPending
       /\ (reason = "bootstrap" => ~bootstrapSent))

=============================================================================
