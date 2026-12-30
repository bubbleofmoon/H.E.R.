-------------------------- MODULE MimicWakeWaitLease --------------------------
(* One conversation. Cut points are the inbound read, dispatch, snapshot
 * replacement, wait handler and saved rollback in her/src. See SKILL.md
 * for the Rust branches. Sync commit: 34a298c8.
 *)
EXTENDS Naturals

VARIABLES
  phase, revision, grant, epoch, mode, handover,
  proof, peerWon, manual, bootstrapSent, reason, sameDeadline,
  counted, reachOutPending, pendingWakeRollback, cached,
  requestRevision, receipts,
  booked, waitLen, waits, running, owners, witness, observed

Policy == <<revision, grant>>
Session == <<epoch, mode, handover>>
Read == <<proof, peerWon>>
Job == <<manual, bootstrapSent, reason, sameDeadline>>
Books == <<counted, reachOutPending, pendingWakeRollback, cached>>
Packet == <<requestRevision, receipts>>
Leases == <<booked, waitLen, waits, running, owners, witness, observed>>
vars == <<phase, Policy, Session, Read, Job, Books, Packet, Leases>>

BookedCount ==
  (IF "agent_e1" \in booked THEN 1 ELSE 0) +
  (IF "agent_e2" \in booked THEN 1 ELSE 0)

\* Independent entry points avoid crossing two concurrent Hub::tick calls.
\* The saved rollback is an existing record, never fabricated by a failed write.
Init ==
  /\ phase \in {"inbound", "manual", "timer", "request", "waiting", "repair"}
  /\ revision = "p1"
  /\ grant = "granted"
  /\ epoch = "e1"
  /\ mode = "mimic"
  /\ handover = (phase = "waiting")
  /\ proof = "none"
  /\ peerWon = FALSE
  /\ manual = "empty"
  /\ bootstrapSent \in (IF phase = "manual" THEN BOOLEAN ELSE {phase # "inbound"})
  /\ reason \in (CASE phase = "timer" -> {"timeout", "proactiveCheck"}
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

\* --- Writers between the sampled reads and their use ---
\* Both policy writes take the social gate. Access publication precedes
\* revoke_key_with. The other edit reduces the inline limit from two to one.
Window ==
  \/ phase = "inbound" /\ proof = "reading_p1"
  \/ phase \in {"voice", "patch", "patched", "first", "ready", "request", "offer"}
  \/ phase = "queued" /\ mode = "mimic"
  \/ phase = "waiting" /\ (waitLen < 2 \/ running # {})

EditPolicy ==
  /\ Window
  /\ revision = "p1"
  /\ revision' = "p2"
  /\ grant' \in {"granted", "withdrawn"}
  /\ UNCHANGED <<phase, Session, Read, Job, Books, Packet, Leases>>

\* rotate_if_epoch replaces only the token. A successful mode switch
\* also rotates it. Neither operation deletes the process wait map.
Rotate ==
  /\ Window
  /\ epoch = "e1"
  /\ grant = "granted"
  /\ epoch' = "e2"
  /\ mode' \in {"mimic", "chatonly"}
  /\ UNCHANGED <<phase, Policy, handover, Read, Job, Books, Packet, Leases>>

\* A fresh projection replaces the old one on reset. Revocation clears
\* bootstrap and handover but leaves the queue and any wait marker on disk.
ResetSession ==
  /\ Window
  /\ epoch = "e1"
  /\ phase \in {"inbound", "voice", "patch", "patched", "first", "waiting"}
  /\ epoch' = "e2"
  /\ handover' = FALSE
  /\ bootstrapSent' = FALSE
  /\ witness' = 0
  /\ UNCHANGED <<phase, Policy, mode, Read, manual, reason, sameDeadline,
                  Books, Packet, booked, waitLen, waits, running, owners, observed>>

RevokeSession ==
  /\ Window
  /\ grant = "withdrawn"
  /\ epoch = "e1"
  /\ epoch' = "e2"
  /\ handover' = FALSE
  /\ bootstrapSent' = FALSE
  /\ UNCHANGED <<phase, Policy, mode, Read, manual, reason, sameDeadline,
                  Books, Packet, Leases>>

\* --- PolicyRead protects inbound_credentials, not the snapshot route ---
BeginRead ==
  /\ phase = "inbound"
  /\ proof = "none"
  /\ proof' = "reading_p1"
  /\ UNCHANGED <<phase, Policy, Session, peerWon, Job, Books, Packet, Leases>>

\* A second PolicyRead::begin shares the bytes. Its try_finish truncates
\* them. Every modeled writer also truncates them via acquire_after.
PeerFinishes ==
  /\ phase = "inbound"
  /\ proof = "reading_p1"
  /\ ~peerWon
  /\ revision = "p1" /\ epoch = "e1"
  /\ peerWon' = TRUE
  /\ UNCHANGED <<phase, Policy, Session, proof, Job, Books, Packet, Leases>>

MarkerMatches ==
  /\ ~peerWon
  /\ revision = "p1"
  /\ epoch = "e1"

VerifyRead ==
  /\ phase = "inbound"
  /\ proof = "reading_p1"
  /\ MarkerMatches
  /\ proof' = "verified_p1"
  /\ UNCHANGED <<phase, Policy, Session, peerWon, Job, Books, Packet, Leases>>

RetryRead ==
  /\ phase = "inbound"
  /\ proof = "reading_p1"
  /\ ~MarkerMatches
  /\ phase' = "retry"
  /\ proof' = "none"
  /\ UNCHANGED <<Policy, Session, peerWon, Job, Books, Packet, Leases>>

\* Successful record_mimic_incoming_admitted retains the gate through
\* publication. Follow one uncached voice item bound to the original token.
RecordVoice ==
  /\ phase = "inbound"
  /\ proof = "verified_p1"
  /\ phase' = "voice"
  /\ proof' = "none"
  /\ UNCHANGED <<Policy, Session, peerWon, Job, Books, Packet, Leases>>

RecheckVoice ==
  /\ phase = "voice"
  /\ phase' = IF epoch = "e1" /\ mode = "mimic" /\ grant = "granted"
              THEN "patch" ELSE "skipped"
  /\ UNCHANGED <<Policy, Session, Read, Job, Books, Packet, Leases>>

PatchVoice ==
  /\ phase = "patch"
  /\ phase' = IF epoch = "e1" THEN "patched" ELSE "skipped"
  /\ UNCHANGED <<Policy, Session, Read, Job, Books, Packet, Leases>>

CheckFirst ==
  /\ phase = "patched"
  /\ phase' = IF mode = "mimic" /\ ~bootstrapSent THEN "first" ELSE "skipped"
  /\ UNCHANGED <<Policy, Session, Read, Job, Books, Packet, Leases>>

\* claim_first_wake checks pending(doc) again, without an expected token.
ClaimFirst ==
  /\ phase = "first"
  /\ ~bootstrapSent
  /\ bootstrapSent' = TRUE
  /\ phase' = "firstClaimed"
  /\ UNCHANGED <<Policy, Session, Read, manual, reason, sameDeadline,
                  Books, Packet, Leases>>

\* --- Manual queue and the scheduler ---
QueueManual ==
  /\ phase = "manual"
  /\ manual' = "queued_e1"
  /\ reason' = IF bootstrapSent THEN "admin" ELSE "bootstrap"
  /\ bootstrapSent' = TRUE
  /\ phase' = "queued"
  /\ UNCHANGED <<Policy, Session, Read, sameDeadline, Books, Packet, Leases>>

\* A stale tick leaves the head in place. A stale token discards it.
TakeManual ==
  /\ phase = "queued"
  /\ mode = "mimic"
  /\ manual' = IF epoch = "e1" THEN "settled" ELSE "discarded"
  /\ phase' = IF epoch = "e1" THEN "taken" ELSE "skipped"
  /\ UNCHANGED <<Policy, Session, Read, bootstrapSent, reason, sameDeadline,
                  Books, Packet, Leases>>

\* Free driver, no throttling. The tick sampled admission before the race.
FireDue ==
  /\ phase \in {"timer", "taken"}
  /\ phase' = "ready"
  /\ UNCHANGED <<Policy, Session, Read, Job, Books, Packet, Leases>>

EditSleep ==
  /\ phase = "ready"
  /\ reason = "timeout"
  /\ sameDeadline
  /\ sameDeadline' = FALSE
  /\ UNCHANGED <<phase, Policy, Session, Read, manual, bootstrapSent, reason,
                  Books, Packet, Leases>>

\* RuntimeWakeStore::update_for_claim reloads policy inside update_document.
\* No comparison with the inbound marker is made here.
CanClaim ==
  /\ grant = "granted"
  /\ mode = "mimic"
  /\ epoch = "e1"
  /\ reason # "timeout" \/ sameDeadline

ClaimWake ==
  /\ phase = "ready"
  /\ CanClaim
  /\ phase' = "preparing"
  /\ proof' = "claimed"
  /\ counted' = TRUE
  /\ reachOutPending' = (reason = "proactiveCheck")
  /\ UNCHANGED <<Policy, Session, peerWon, Job, pendingWakeRollback, cached,
                  Packet, Leases>>

RefuseWake ==
  /\ phase = "ready"
  /\ ~CanClaim
  /\ phase' = IF grant = "withdrawn" THEN "refused"
              ELSE IF mode # "mimic" THEN "suspended"
              ELSE IF epoch # "e1" THEN "invalidated"
              ELSE "rescheduled"
  /\ UNCHANGED <<Policy, Session, Read, Job, Books, Packet, Leases>>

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

\* --- Live snapshot retry, with one previous receipt ---
ReadOffer ==
  /\ phase = "request"
  /\ requestRevision' = revision
  /\ phase' = "offer"
  /\ UNCHANGED <<Policy, Session, Read, Job, Books, receipts, Leases>>

\* p1 always admitted this key. With only one edit, a p2 request sees
\* exactly the p2 grant. The handler checks the caller's copy of config.
OfferAllowed ==
  /\ mode = "mimic"
  /\ epoch = "e1"
  /\ requestRevision = "p1" \/ grant = "granted"

GrantOffer ==
  /\ phase = "offer"
  /\ OfferAllowed
  /\ phase' = "offered"
  /\ receipts' = IF requestRevision = "p1" THEN {1, 2} ELSE {1}
  /\ UNCHANGED <<Policy, Session, Read, Job, Books, requestRevision, Leases>>

DenyOffer ==
  /\ phase = "offer"
  /\ ~OfferAllowed
  /\ phase' = "denied"
  /\ receipts' = receipts
  /\ UNCHANGED <<Policy, Session, Read, Job, Books, requestRevision, Leases>>

\* Expiry is checked after clear_snapshot_grant and packet assembly.
ExpireOffer ==
  /\ phase = "offer"
  /\ OfferAllowed
  /\ phase' = "expired"
  /\ receipts' = {}
  /\ UNCHANGED <<Policy, Session, Read, Job, Books, requestRevision, Leases>>

\* --- WaitLease generations, distinct from token epochs ---
Agent == IF epoch = "e1" THEN "agent_e1" ELSE "agent_e2"
Holder == IF owners = {} THEN "none" ELSE waits[CHOOSE i \in owners : TRUE]
Authorized(i) ==
  \/ waits[i] = "console"
  \/ waits[i] = Agent /\ mode = "mimic" /\ grant = "granted"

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
  {"retry", "skipped", "firstClaimed", "refused", "suspended", "invalidated",
   "rescheduled", "launched", "rolledBack", "offered", "denied", "expired", "observed"}

Done ==
  /\ \/ phase \in Terminal
     \/ phase = "queued" /\ mode # "mimic"
     \/ phase = "waiting" /\ waitLen = 2 /\ running = {}
  /\ UNCHANGED vars

Next ==
  \/ EditPolicy
  \/ Rotate
  \/ ResetSession
  \/ RevokeSession
  \/ BeginRead
  \/ PeerFinishes
  \/ VerifyRead
  \/ RetryRead
  \/ RecordVoice
  \/ RecheckVoice
  \/ PatchVoice
  \/ CheckFirst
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
  \/ ReadOffer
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
       "manual", "queued", "taken", "timer", "ready", "preparing", "failed",
       "deferred", "repair", "request", "offer", "waiting"})
  /\ revision \in {"p1", "p2"}
  /\ grant \in {"granted", "withdrawn"}
  /\ epoch \in {"e1", "e2"}
  /\ mode \in {"mimic", "chatonly"}
  /\ handover \in BOOLEAN
  /\ proof \in {"none", "reading_p1", "verified_p1", "claimed"}
  /\ peerWon \in BOOLEAN
  /\ manual \in {"empty", "queued_e1", "settled", "discarded"}
  /\ bootstrapSent \in BOOLEAN
  /\ reason \in {"none", "bootstrap", "admin", "timeout", "proactiveCheck", "atMention"}
  /\ sameDeadline \in BOOLEAN
  /\ counted \in BOOLEAN
  /\ reachOutPending \in BOOLEAN
  /\ pendingWakeRollback \in BOOLEAN
  /\ cached \in BOOLEAN
  /\ requestRevision \in {"none", "p1", "p2"}
  /\ receipts \subseteq {1, 2}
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
  proof = "verified_p1" =>
    /\ ~peerWon
    /\ revision = "p1"
    /\ epoch = "e1"

WakeAuthorityCurrent ==
  /\ ((proof = "claimed" \/ phase = "offered") =>
       /\ grant = "granted"
       /\ mode = "mimic"
       /\ epoch = "e1")
  /\ (phase = "offered" => requestRevision = revision)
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
            (waits[observed] = Agent /\ grant = "granted" /\ mode = "mimic"))

FreshBootstrap ==
  /\ (epoch = "e2" => ~VisibleHandover)
  /\ (phase = "firstClaimed" =>
       /\ epoch = "e1"
       /\ mode = "mimic"
       /\ grant = "granted"
       /\ bootstrapSent)
  /\ (phase = "taken" => epoch = "e1" /\ manual = "settled")
  /\ (manual = "discarded" => epoch = "e2")

LaunchSettlementClean ==
  /\ (phase \in {"rolledBack", "launched"} => ~pendingWakeRollback /\ ~cached)
  /\ (phase = "launched" => counted)
  /\ (phase = "rolledBack" =>
       /\ ~counted
       /\ ~reachOutPending
       /\ (reason = "bootstrap" => ~bootstrapSent))

=============================================================================
