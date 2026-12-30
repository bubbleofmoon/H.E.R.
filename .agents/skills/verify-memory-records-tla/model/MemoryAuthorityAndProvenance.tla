---- MODULE MemoryAuthorityAndProvenance ----
(* Sync commit: 99c66fd0
 * Memory authority and message provenance.
 *)
EXTENDS Naturals

\* A owns row 1. B is a group. Tool retries match an agent note.
\* HTTP corrections instead start with a linked message in A.
Tools == {"journal", "noGrant", "current", "noToken"}
Corrections == {"newer", "older", "otherSpeaker", "foreign", "badText", "noMessage"}
Requests == Tools \cup Corrections \cup {"console", "marked"}
VARIABLES request, privateRow, grant, revision, row, archivedOnce,
          readerOp, probe, result, accessEpoch, phase, admitted, checked,
          used, stored, successor, allForgotten, noteId, matchedAtAdmission

vars == <<request, privateRow, grant, revision, row, archivedOnce,
          readerOp, probe, result, accessEpoch, phase, admitted, checked,
          used, stored, successor, allForgotten, noteId, matchedAtAdmission>>

Init ==
    /\ request \in Requests
    /\ privateRow \in BOOLEAN
    /\ (request \in {"otherSpeaker", "foreign", "badText", "noMessage", "older",
                    "noGrant", "noToken"} => ~privateRow)
    /\ grant = "absent"
    /\ revision = 1
    /\ row = "active"
    /\ archivedOnce = FALSE
    /\ readerOp \in (CASE request \in {"journal", "current", "newer"} ->
                              {"searchB", "forgetB", "forgetA"}
                         [] request \in {"console", "marked"} -> {"searchB"}
                         [] OTHER -> {"forgetA"})
    /\ probe = "idle"
    /\ result = "none"
    /\ accessEpoch = "none"
    /\ phase = "idle"
    /\ admitted = 0
    /\ checked = FALSE
    /\ used = 0
    /\ stored = "none"
    /\ successor = 0
    /\ allForgotten = FALSE
    /\ noteId = 0
    /\ matchedAtAdmission = FALSE

TypeOK ==
    /\ request \in Requests /\ privateRow \in BOOLEAN
    /\ grant \in {"absent", "live", "withdrawn"}
    /\ revision \in 0..2 /\ row \in {"active", "archived", "gone"}
    /\ archivedOnce \in BOOLEAN
    /\ readerOp \in {"searchB", "forgetB", "forgetA"}
    /\ probe \in {"idle", "prepared", "done"}
    /\ result \in {"none", "denied", "read", "deleted"}
    /\ accessEpoch \in {"none", "absent", "live", "withdrawn"}
    /\ phase \in {"idle", "prepared", "failed", "done"}
    /\ admitted \in 0..2 /\ checked \in BOOLEAN /\ used \in 0..2
    /\ stored \in {"none", "agent", "verified-message"}
    /\ noteId \in 0..2 /\ successor \in 0..2 /\ allForgotten \in BOOLEAN /\ matchedAtAdmission \in BOOLEAN

ScopeIsolation == (readerOp = "searchB" /\ result = "read") => ~privateRow
ACLCurrentAtOperation ==
    (readerOp # "forgetA" /\ result \in {"read", "deleted"}) =>
        (accessEpoch = "live" /\ ~privateRow)
AuthenticProvenance ==
    stored = "verified-message" =>
        (checked /\ request \in {"newer", "older", "otherSpeaker", "foreign"})
SupersessionRestricted ==
    successor # 0 =>
        (successor = 2 /\ request = "newer" /\ checked /\ stored = "verified-message"
         /\ row = "archived" /\ ~allForgotten)
NoLearningRevisionUpgrade ==
    /\ (phase \in {"prepared", "done"} /\ request # "console" =>
           (admitted # 0 /\ request # "noGrant" /\ (request = "journal" => admitted = 1)))
    /\ (phase = "done" => used = admitted)
ForgottenStaysForgotten == ~(allForgotten /\ matchedAtAdmission /\ noteId = 2)

\* HTTP retains the social gate. A prepared turn tool only retains restore.
GateFree == phase # "prepared" \/ request \in Tools
WriteVars == <<phase, admitted, checked, used, stored, successor, noteId, matchedAtAdmission>>
ReadVars == <<probe, result, accessEpoch, allForgotten>>
Inputs == <<request, privateRow, readerOp>>

GrantAccess ==
    /\ GateFree /\ grant = "absent"
    /\ grant' = "live"
    /\ UNCHANGED <<Inputs, revision, row, archivedOnce, ReadVars, WriteVars>>

Withdraw ==
    /\ GateFree /\ grant = "live"
    /\ grant' = "withdrawn"
    /\ UNCHANGED <<Inputs, revision, row, archivedOnce, ReadVars, WriteVars>>

ChangeLearning ==
    /\ GateFree /\ revision # 2
    /\ revision' = IF revision = 1 THEN 0 ELSE 2
    /\ UNCHANGED <<Inputs, grant, row, archivedOnce, ReadVars, WriteVars>>

Archive ==
    /\ GateFree /\ ~archivedOnce /\ row = "active"
    /\ row' = "archived" /\ archivedOnce' = TRUE
    /\ UNCHANGED <<Inputs, grant, revision, ReadVars, WriteVars>>

PrepareReader ==
    /\ GateFree /\ probe = "idle"
    /\ probe' = "prepared"
    /\ UNCHANGED <<Inputs, grant, revision, row, archivedOnce, result,
                   accessEpoch, allForgotten, WriteVars>>

\* Checked lookup or Reader::forget transaction. Snapshot the actual ACL.
ReaderTransaction ==
    /\ probe = "prepared"
    /\ probe' = "done"
    /\ accessEpoch' = grant
    /\ LET allowed == readerOp = "forgetA" \/ (grant = "live" /\ ~privateRow)
       IN result' = IF row # "active" \/ ~allowed THEN "denied"
                    ELSE IF readerOp = "searchB" THEN "read" ELSE "deleted"
    /\ row' = IF result' = "deleted" THEN "gone" ELSE row
    /\ allForgotten' = (allForgotten \/ result' = "deleted")
    /\ UNCHANGED <<Inputs, grant, revision, archivedOnce, WriteVars>>

Allowed == request = "console" \/
           (revision # 0 /\ request # "noGrant" /\ (request # "journal" \/ revision = 1))

AuthorizeWrite ==
    /\ phase = "idle"
    /\ checked' = (Allowed /\ request \in (Corrections \ {"badText", "noMessage"}))
    /\ phase' = IF Allowed /\ request # "noToken" /\ (request \notin Corrections \/ checked')
                THEN "prepared" ELSE "failed"
    /\ admitted' = IF phase' = "prepared" /\ request # "console" THEN revision ELSE 0
    /\ matchedAtAdmission' = (phase' = "prepared" /\ ~checked' /\ row # "gone")
    /\ UNCHANGED <<Inputs, grant, revision, row, archivedOnce, ReadVars,
                   used, stored, successor, noteId>>

\* The reserved source string is stripped. A dedup hit does not unarchive.
WriteNote ==
    /\ phase = "prepared" /\ ~checked
    /\ stored' = "agent"
    /\ phase' = "done" /\ used' = admitted
    /\ noteId' = IF row = "gone" THEN 2 ELSE 1
    /\ UNCHANGED <<Inputs, grant, revision, row, archivedOnce, ReadVars,
                   admitted, checked, successor, matchedAtAdmission>>

SameSession == request # "foreign"
SpeakerMatches == request # "otherSpeaker"
LaterPosition == request # "older"

Correct ==
    /\ phase = "prepared" /\ checked
    /\ successor' = IF row = "active" /\ SameSession /\ SpeakerMatches /\ LaterPosition
                    THEN 2 ELSE 0
    /\ row' = IF successor' = 2 THEN "archived" ELSE row
    /\ stored' = IF successor' = 2 THEN "verified-message" ELSE "none"
    /\ phase' = IF successor' = 2 THEN "done" ELSE "failed"
    /\ used' = admitted
    /\ UNCHANGED <<Inputs, grant, revision, archivedOnce, ReadVars,
                   admitted, checked, noteId, matchedAtAdmission>>

Done == phase \in {"failed", "done"} /\ probe = "done"
        /\ grant = "withdrawn" /\ revision = 2 /\ row # "active" /\ UNCHANGED vars

Next == GrantAccess
     \/ Withdraw
     \/ ChangeLearning
     \/ Archive
     \/ PrepareReader
     \/ ReaderTransaction
     \/ AuthorizeWrite
     \/ WriteNote
     \/ Correct
     \/ Done

Spec == Init /\ [][Next]_vars
====
