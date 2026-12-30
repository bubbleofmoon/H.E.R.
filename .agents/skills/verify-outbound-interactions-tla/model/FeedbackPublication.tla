---------------- MODULE FeedbackPublication ----------------
(*
 * Sync commit: 6e2795e2
 * HER feedback publication and storage retries
 * Source mapping, bounds and expected counterexamples are in SKILL.md.
 *)
EXTENDS Naturals, Sequences

Posts == {1, 2}
ClearId == 3
Ops == Posts \cup {ClearId}
VARIABLES agents, damaged, backup, gate, stage, revoked, guard, retried,
          checks, charges, snapshot, disk, serial, published, verified,
          finished, notices, unauthorized, reused
vars == <<agents, damaged, backup, gate, stage, revoked, guard, retried,
          checks, charges, snapshot, disk, serial, published, verified,
          finished, notices, unauthorized, reused>>

TypeOK ==
    /\ agents \subseteq Posts
    /\ gate \in 0..3 /\ retried \in 0..3
    /\ stage \in {"free", "auth", "charge", "read", "write", "verify"}
    /\ {damaged, backup, revoked, guard, unauthorized, reused} \subseteq BOOLEAN
    /\ checks \in [Posts -> 0..2] /\ charges \in [Posts -> 0..2]
    /\ snapshot \in Seq(Posts) /\ disk \in Seq(Posts) /\ serial \in Seq(Posts)
    /\ Len(snapshot) <= 2 /\ Len(disk) <= 2 /\ Len(serial) <= 2
    /\ published \subseteq Ops /\ verified \subseteq Ops
    /\ finished \subseteq Ops /\ notices \subseteq Posts

AuthorityAtAppend == ~unauthorized
RetryReauthorizes == ~reused
SingleChargePerRequest == \A p \in Posts : charges[p] <= 1
ClearAndAppendSerialize == disk = serial
QuarantinePreservesEvidence == damaged => (backup \/ published = {})
NoPrematureNotice == notices \subseteq (published \cap verified)

Init ==
    /\ agents \in {Posts, {1}}
    /\ damaged \in BOOLEAN /\ backup = FALSE
    /\ gate = 0 /\ stage = "free" /\ revoked = FALSE /\ guard = FALSE
    /\ retried = 0 /\ checks = [p \in Posts |-> 0] /\ charges = checks
    /\ snapshot = <<>> /\ disk = <<>> /\ serial = <<>>
    /\ published = {} /\ verified = {} /\ finished = {} /\ notices = {}
    /\ unauthorized = FALSE /\ reused = FALSE

Acquire ==
    /\ gate = 0
    /\ \E p \in Ops \ finished :
        /\ gate' = p
        /\ stage' = IF p = ClearId THEN "write" ELSE "auth"
    /\ UNCHANGED <<agents, damaged, backup, revoked, guard, retried, checks, charges,
                   snapshot, disk, serial, published, verified, finished, notices, unauthorized, reused>>

Revoke ==
    /\ finished # Ops /\ ~revoked /\ ~guard /\ revoked' = TRUE
    /\ UNCHANGED <<agents, damaged, backup, gate, stage, guard, retried, checks, charges,
                   snapshot, disk, serial, published, verified, finished, notices, unauthorized, reused>>

Unlock ==
    /\ gate' = 0 /\ stage' = "free" /\ guard' = FALSE /\ snapshot' = <<>>

Authorize ==
    /\ stage = "auth"
    /\ IF gate \in agents /\ revoked
       THEN /\ Unlock /\ finished' = finished \cup {gate} /\ UNCHANGED checks
       ELSE /\ stage' = "charge" /\ guard' = (gate \in agents)
            /\ checks' = IF gate \in agents THEN [checks EXCEPT ![gate] = @ + 1] ELSE checks
            /\ UNCHANGED <<gate, snapshot, finished>>
    /\ UNCHANGED <<agents, damaged, backup, revoked, retried, charges, disk, serial,
                   published, verified, notices, unauthorized, reused>>

RateCheck ==
    /\ stage = "charge" /\ stage' = "read"
    /\ charges' = IF charges[gate] = 0 THEN [charges EXCEPT ![gate] = @ + 1] ELSE charges
    /\ reused' = (reused \/ (retried = gate /\ gate \in agents /\ (checks[gate] # 2 \/ revoked)))
    /\ UNCHANGED <<agents, damaged, backup, gate, revoked, guard, retried, checks, snapshot,
                   disk, serial, published, verified, finished, notices, unauthorized>>

\* A damaged read returns an empty list only after the rename succeeds.
ReadLocked ==
    /\ stage = "read" /\ stage' = "write"
    /\ snapshot' = disk
    /\ backup' = (backup \/ (damaged /\ published = {}))
    /\ UNCHANGED <<agents, damaged, gate, revoked, guard, retried, checks, charges,
                   disk, serial, published, verified, finished, notices, unauthorized, reused>>

StorageFailure ==
    /\ stage \in {"read", "write"} /\ retried = 0
    /\ Unlock /\ retried' = gate
    /\ UNCHANGED <<agents, damaged, backup, revoked, checks, charges, disk, serial,
                   published, verified, finished, notices, unauthorized, reused>>

Publish ==
    /\ stage = "write" /\ stage' = "verify"
    /\ disk' = IF gate = ClearId THEN <<>> ELSE Append(snapshot, gate)
    /\ serial' = IF gate = ClearId THEN <<>> ELSE Append(serial, gate)
    /\ published' = published \cup {gate}
    /\ unauthorized' = (unauthorized \/ (gate \in Posts /\ (~guard \/ revoked)))
    /\ UNCHANGED <<agents, damaged, backup, gate, revoked, guard, retried, checks, charges,
                   snapshot, verified, finished, notices, reused>>

CheckTarget ==
    /\ stage = "verify" /\ Unlock
    /\ verified' \in (IF gate = 1 THEN {verified, verified \cup {gate}} ELSE {verified \cup {gate}})
    /\ finished' = finished \cup {gate}
    /\ UNCHANGED <<agents, damaged, backup, revoked, retried, checks, charges, disk, serial,
                   published, notices, unauthorized, reused>>

Notify ==
    /\ \E p \in (verified \cap Posts) \ notices : notices' = notices \cup {p}
    /\ UNCHANGED <<agents, damaged, backup, gate, stage, revoked, guard, retried, checks,
                   charges, snapshot, disk, serial, published, verified, finished, unauthorized, reused>>

Done == finished = Ops /\ notices = (verified \cap Posts) /\ UNCHANGED vars

Next ==
    \/ Acquire
    \/ Revoke
    \/ Authorize
    \/ RateCheck
    \/ ReadLocked
    \/ StorageFailure
    \/ Publish
    \/ CheckTarget
    \/ Notify
    \/ Done

Spec == Init /\ [][Next]_vars
=============================================================================
