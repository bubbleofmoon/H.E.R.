-------------------- MODULE ParticipationModePublication --------------------
(*
 * Sync commit: 6e2795e2
 * The SQLite UPDATE is provisional. Neither filesystem replacement rolls
 * back with it. A process crash forgets parked stamps, not journal columns.
 * The two live rows were eligible under revision zero before publication.
 *)
EXTENDS Naturals

Modes == {"Mimic", "ChatOnly", "ClosedAgent"}
Files == [mode : Modes, preset : 0..1, rev : 0..2, marker : 0..2]
Rows == {"bound", "legacy"}
Results == {"pending", "notReplaced", "confirmed", "afterError", "unverified"}
Confirmed == {"confirmed", "afterError"}
Checks == {"none", "pass", "fail"}
Stages == {"request", "prepare", "rotate", "stage", "revoke", "reserve", "social",
           "temp", "replace", "sync", "read", "retry", "reread", "commit",
           "rollback", "affinity", "settle", "complete", "repair", "adopt",
           "reconnect", "validate", "dispatch", "end"}

VARIABLES phase, base, plan, disk, token, active, tx, rows, tempOK,
          barrier, firstRead, lastRead, result, decision, settled,
          crashed, adopted, queued, eligible, executed
files == <<base, plan, disk, token>>
stores == <<active, tx, rows>>
proof == <<tempOK, barrier, firstRead, lastRead, result>>
local == <<decision, settled, crashed>>
replay == <<adopted, queued, eligible, executed>>
vars == <<phase, files, stores, proof, local, replay>>

Different(a, b) == a.mode # b.mode \/ (b.mode = "ClosedAgent" /\ a.preset # b.preset)
Changed == Different(base, plan)
\* One ordinary affinity scope is covered in both companion modes.
Permitted(f) == f.mode # "ClosedAgent"
Propose(f, m, p) ==
    LET change == f.mode # m \/ (m = "ClosedAgent" /\ p # f.preset)
        revision == IF change THEN f.rev + 1 ELSE f.rev
    IN [mode |-> m, preset |-> p, rev |-> revision,
        marker |-> IF change /\ m # "Mimic" THEN revision ELSE f.marker]

Init ==
    /\ phase = "request"
    /\ \E m \in {"Mimic", "ClosedAgent"} :
         base = [mode |-> m, preset |-> 0, rev |-> 0, marker |-> 0]
    /\ plan = base /\ disk = base /\ token = "old"
    /\ active = Permitted(base) /\ tx = "none" /\ rows = Rows
    /\ tempOK = FALSE /\ barrier = "none" /\ firstRead = "none" /\ lastRead = "none"
    /\ result = "pending" /\ decision = "none" /\ settled = 0
    /\ crashed = FALSE /\ adopted = 0 /\ queued = 0 /\ eligible = {} /\ executed = {}

\* Interaction lock: omitted expected is unconditional. A supplied pair
\* compares both fields even when the stored preset is inactive.
Select ==
    /\ phase = "request"
    /\ \E m \in Modes, p \in {"keep", "zero", "one"}, expected \in {"omit", "match", "stale"} :
        /\ LET value == CASE p = "keep" -> base.preset [] p = "zero" -> 0 [] OTHER -> 1
               prior == IF expected = "stale" THEN 1 - base.preset ELSE base.preset
               accept == expected = "omit" \/ prior = base.preset
           IN /\ phase' = IF accept THEN "prepare" ELSE "end"
              /\ plan' = IF accept THEN Propose(base, m, value) ELSE base
    /\ UNCHANGED <<base, disk, token, stores, proof, local, replay>>

Move(p, q) ==
    /\ phase = p /\ phase' = q
    /\ UNCHANGED <<files, stores, proof, local, replay>>

\* Rotation in the proposed bytes is not yet a change of credentials.
Prepare == Move("prepare", IF Changed THEN "rotate" ELSE "stage")
Rotate == Move("rotate", "stage")
Stage == Move("stage", IF Changed THEN "revoke" ELSE "temp")

Revoke ==
    /\ phase = "revoke"
    /\ active' = (active /\ Permitted(plan))
    /\ phase' = "reserve"
    /\ UNCHANGED <<files, tx, rows, proof, local, replay>>

Reserve ==
    /\ phase = "reserve"
    /\ tx' = "open" /\ phase' = "social"
    /\ UNCHANGED <<files, active, rows, proof, local, replay>>

WriteSocial ==
    /\ phase = "social"
    /\ token' = "fresh" /\ phase' = "temp"
    /\ UNCHANGED <<base, plan, disk, stores, proof, local, replay>>

\* A busy inbox leaves both files alone. A failed precheck or rename
\* after WriteSocial leaves the rotated tokens in place.
NotReplaced ==
    /\ phase \in {"reserve", "social", "temp", "replace"}
    /\ result' = "notReplaced"
    /\ phase' = IF tx = "open" THEN "rollback" ELSE "affinity"
    /\ UNCHANGED <<files, stores, tempOK, barrier, firstRead, lastRead, local, replay>>

CheckTemp ==
    /\ phase = "temp"
    /\ tempOK' = TRUE /\ phase' = "replace"
    /\ UNCHANGED <<files, stores, barrier, firstRead, lastRead, result, local, replay>>

Rename ==
    /\ phase = "replace" /\ tempOK
    /\ disk' = plan /\ phase' = "sync"
    /\ UNCHANGED <<base, plan, token, stores, proof, local, replay>>

SyncParent ==
    /\ phase = "sync"
    /\ barrier' \in {"pass", "fail"} /\ phase' = "read"
    /\ UNCHANGED <<files, stores, tempOK, firstRead, lastRead, result, local, replay>>

AfterCheck(r) ==
    IF ~Changed THEN "affinity" ELSE IF r \in Confirmed THEN "commit" ELSE "rollback"

ReadInstalled ==
    /\ phase = "read"
    /\ firstRead' \in {"pass", "fail"}
    /\ result' = IF firstRead' = "fail" THEN "unverified"
                 ELSE IF barrier = "pass" THEN "confirmed" ELSE "pending"
    /\ phase' = IF result' = "pending" THEN "retry" ELSE AfterCheck(result')
    /\ UNCHANGED <<files, stores, tempOK, barrier, lastRead, local, replay>>

RetrySync ==
    /\ phase = "retry"
    /\ barrier' \in {"retried", "failedAgain"}
    /\ result' = IF barrier' = "retried" THEN "pending" ELSE "unverified"
    /\ phase' = IF result' = "pending" THEN "reread" ELSE AfterCheck(result')
    /\ UNCHANGED <<files, stores, tempOK, firstRead, lastRead, local, replay>>

ReadAgain ==
    /\ phase = "reread"
    /\ lastRead' \in {"pass", "fail"}
    /\ result' = IF lastRead' = "pass" THEN "afterError" ELSE "unverified"
    /\ phase' = AfterCheck(result')
    /\ UNCHANGED <<files, stores, tempOK, barrier, firstRead, local, replay>>

CommitInbox ==
    /\ phase = "commit" /\ tx = "open"
    /\ tx' \in {"committed", "lateError"}
    /\ rows' = IF tx' = "committed" THEN {} ELSE rows
    /\ phase' = "affinity"
    /\ UNCHANGED <<files, active, proof, local, replay>>

RollbackInbox ==
    /\ phase = "rollback" /\ tx = "open"
    /\ tx' = "aborted" /\ phase' = "affinity"
    /\ UNCHANGED <<files, active, rows, proof, local, replay>>

\* Transport authority has been released. The config gate still protects
\* affinity. Choose from file evidence even on a late inbox error.
Affinity ==
    /\ phase = "affinity"
    /\ decision' = IF ~Changed THEN "skip" ELSE IF result \in Confirmed THEN "publish"
                   ELSE IF result = "notReplaced" THEN "restore" ELSE "hold"
    /\ active' = CASE decision' = "restore" -> Permitted(base)
                   [] decision' = "publish" -> Permitted(plan)
                   [] OTHER -> active
    /\ phase' = IF decision' = "publish" THEN "settle" ELSE "complete"
    /\ UNCHANGED <<files, tx, rows, proof, settled, crashed, replay>>

\* The outer interaction lock remains held. A busy schedule can lag.
Settle ==
    /\ phase = "settle"
    /\ settled' \in {settled, disk.marker} /\ phase' = "complete"
    /\ UNCHANGED <<files, stores, proof, decision, crashed, replay>>

\* One further selection after a confirmed Mimic exit. Rename the current
\* social generation to old for the second call. No token is reused.
ReturnToMimic ==
    /\ phase = "complete" /\ base.mode = "Mimic" /\ disk.mode = "ChatOnly"
    /\ result \in Confirmed
    /\ base' = disk /\ token' = "old"
    /\ phase' = "prepare"
    /\ plan' = Propose(disk, "Mimic", disk.preset)
    /\ tx' = "none" /\ decision' = "none"
    /\ tempOK' = FALSE /\ barrier' = "none" /\ firstRead' = "none" /\ lastRead' = "none"
    /\ result' = "pending"
    /\ UNCHANGED <<disk, active, rows, settled, crashed, replay>>

Crash ==
    /\ phase \notin {"request", "end", "repair", "adopt", "reconnect", "validate", "dispatch"}
    /\ ~crashed
    /\ crashed' = TRUE /\ phase' = "repair"
    /\ tx' = IF tx = "open" THEN "aborted" ELSE tx
    /\ UNCHANGED <<files, active, rows, proof, decision, settled, replay>>

Finish == Move("complete", "repair")

Repair ==
    /\ phase = "repair"
    /\ settled' = disk.marker /\ phase' = "adopt"
    /\ UNCHANGED <<files, stores, proof, decision, crashed, replay>>

Adopt ==
    /\ phase = "adopt"
    /\ adopted' = disk.rev /\ phase' = "reconnect"
    /\ UNCHANGED <<files, stores, proof, local, queued, eligible, executed>>

\* The owner conversation is permitted under each selected policy. A reset
\* would also reject a legacy row. There is no reset in this fixture.
Valid == {r \in rows : r = "legacy" \/ disk.rev = 0}
Reconnect ==
    /\ phase = "reconnect"
    /\ eligible' = Valid
    /\ queued' = IF crashed THEN disk.rev ELSE 0
    /\ phase' = "validate"
    /\ UNCHANGED <<files, stores, proof, local, adopted, executed>>

Validate ==
    /\ phase = "validate"
    /\ eligible' = IF queued = disk.rev THEN eligible \cap Valid ELSE {}
    /\ phase' = IF eligible' = {} THEN "end" ELSE "dispatch"
    /\ UNCHANGED <<files, stores, proof, local, adopted, queued, executed>>

Dispatch ==
    /\ phase = "dispatch" /\ adopted = disk.rev
    /\ \E r \in eligible : executed' = {r}
    /\ phase' = "end"
    /\ UNCHANGED <<files, stores, proof, local, adopted, queued, eligible>>

Done == phase = "end" /\ UNCHANGED vars

Next ==
    \/ Select \/ Prepare \/ Rotate \/ Stage \/ Revoke \/ Reserve \/ WriteSocial \/ NotReplaced
    \/ CheckTemp \/ Rename \/ SyncParent \/ ReadInstalled \/ RetrySync \/ ReadAgain
    \/ CommitInbox \/ RollbackInbox \/ Affinity \/ Settle \/ ReturnToMimic
    \/ Crash \/ Finish \/ Repair \/ Adopt \/ Reconnect \/ Validate \/ Dispatch \/ Done

Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ phase \in Stages /\ base \in Files /\ plan \in Files /\ disk \in Files
    /\ token \in {"old", "fresh"} /\ active \in BOOLEAN
    /\ tx \in {"none", "open", "committed", "lateError", "aborted"} /\ rows \subseteq Rows
    /\ tempOK \in BOOLEAN /\ barrier \in Checks \cup {"retried", "failedAgain"}
    /\ firstRead \in Checks /\ lastRead \in Checks /\ result \in Results
    /\ decision \in {"none", "skip", "hold", "restore", "publish"}
    /\ settled \in 0..2 /\ crashed \in BOOLEAN /\ adopted \in 0..2 /\ queued \in 0..2
    /\ eligible \subseteq Rows /\ executed \subseteq Rows

EffectiveChangeCreatesRevision == Different(base, disk) => disk.rev = base.rev + 1
OldAuthorityRetiredFirst == Different(base, disk) => token = "fresh"
UnverifiedDoesNotReadmit ==
    result = "unverified" =>
        (decision \in {"none", "hold", "skip"} /\ active = (Permitted(base) /\ Permitted(plan)))
OldInboxCannotCrossMode == executed # {} => disk.rev = 0
RetirementMarkerPersists ==
    disk.marker = (IF Different(base, disk) /\ disk.mode # "Mimic" THEN disk.rev ELSE base.marker)
ConfirmedFileOutranksLateFailure ==
    /\ (result \in Confirmed =>
           (tempOK /\ firstRead = "pass" /\
              ((result = "confirmed" /\ barrier = "pass") \/
               (result = "afterError" /\ barrier = "retried" /\ lastRead = "pass"))))
    /\ (tx = "lateError" =>
           (result \in Confirmed /\ disk = plan /\ decision \in {"none", "publish"}
            /\ (phase = "complete" => decision = "publish")))
=============================================================================
