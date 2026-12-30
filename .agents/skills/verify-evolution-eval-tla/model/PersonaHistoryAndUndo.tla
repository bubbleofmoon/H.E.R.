---- MODULE PersonaHistoryAndUndo ----
(*
 * Sync commit: 99c66fd0
 * Persona history, assignments and Undo
 *)
EXTENDS Naturals

VARIABLES active, kept, allVersions, proof, selected, undo, receipt, allUndos, precise, restart, second, def,
      over, switch, drop, log, sampled, mixed, rejected, damage, overwritten
vars == <<active, kept, allVersions, proof, selected, undo, receipt, allUndos, precise, restart, second, def,
      over, switch, drop, log, sampled, mixed, rejected, damage, overwritten>>

Versions == 1..3
Busy == undo \in {"reserved","visible","synced"}
Effective == IF over = "inherit" THEN def ELSE over
Valid(p) == p # "B" \/ second \in {"approved","fixed"}
\* Filler 0 represents the oldest expendable item in a full library.
\* 1 and 2 are approved. The third version is a core-changing draft.
Protected == {active} \cup (IF active = 2 THEN {1} ELSE {})
Victim ==
    LET pool == (kept \cup {3}) \ (Protected \cup {3})
        drafts == pool \cap {0,3}
        candidates == IF drafts # {} THEN drafts ELSE pool
    IN CHOOSE v \in candidates : \A u \in candidates : v <= u
Normal == damage = "none"
History == Normal /\ second = "fixed"
\* The Undo race starts with B already approved. The other branch
\* explores both assignment targets during creation and first approval.
Wake == Normal

Init ==
    /\ active = 2
    /\ kept = {0,1,2}
    /\ allVersions = {0,1,2}
    /\ proof = TRUE
    /\ selected = FALSE
    /\ undo = "accepted"
    /\ receipt = FALSE
    /\ allUndos = 0
    /\ precise = TRUE
    /\ restart = FALSE
    /\ second \in {"fixed","absent"}
    /\ def = "A"
    /\ damage \in {"none","library","prompt","invalidEntry"}
    /\ over \in (IF History THEN {"inherit"} ELSE {"inherit","A"})
    /\ switch = "ready"
    /\ drop = TRUE
    /\ log = "added"
    /\ sampled = "none"
    /\ mixed = FALSE
    /\ rejected = FALSE
    /\ overwritten = FALSE

EditDamaged ==
    /\ ~Normal
    /\ overwritten' = (damage = "invalidEntry")
    /\ UNCHANGED <<active, kept, allVersions, proof, selected, undo, receipt, allUndos, precise, restart,
          second, def, over, switch, drop, log, sampled, mixed, rejected, damage>>

Create ==
    /\ Normal /\ ~Busy /\ second = "absent"
    /\ second' = "draft"
    /\ UNCHANGED <<active, kept, allVersions, proof, selected, undo, receipt, allUndos, precise, restart,
          def, over, switch, drop, log, sampled, mixed, rejected, damage, overwritten>>

Approve ==
    /\ Normal /\ ~Busy /\ second = "draft"
    /\ second' = "approved"
    /\ UNCHANGED <<active, kept, allVersions, proof, selected, undo, receipt, allUndos, precise, restart,
          def, over, switch, drop, log, sampled, mixed, rejected, damage, overwritten>>

AppendDraft ==
    /\ History /\ ~Busy /\ 3 \notin allVersions
    /\ allVersions' = allVersions \cup {3}
    /\ kept' = (kept \cup {3}) \ {Victim}
    /\ UNCHANGED <<active, proof, selected, undo, receipt, allUndos, precise, restart, second, def, over,
          switch, drop, log, sampled, mixed, rejected, damage, overwritten>>

Select ==
    \E v \in kept:
        /\ Normal /\ ~Busy /\ ~selected /\ v \in Versions
        /\ selected' = TRUE
        /\ active' = v
        /\ proof' = FALSE
        /\ UNCHANGED <<kept, allVersions, undo, receipt, allUndos, precise, restart, second, def, over,
              switch, drop, log, sampled, mixed, rejected, damage, overwritten>>

Reject ==
    /\ History /\ ~Busy /\ ~rejected
    /\ rejected' = TRUE
    /\ UNCHANGED <<active, kept, allVersions, proof, selected, undo, receipt, allUndos, precise, restart,
          second, def, over, switch, drop, log, sampled, mixed, damage, overwritten>>

ReserveUndo ==
    \E expected \in {"same","stale"}:
        /\ History /\ undo = "accepted" /\ active = 2
        /\ expected = "same" /\ proof
        /\ {1,2} \subseteq kept
        /\ undo' = "reserved"
        /\ precise' = (precise /\ expected = "same" /\ ~selected)
        /\ UNCHANGED <<active, kept, allVersions, proof, selected, receipt, allUndos, restart, second, def,
              over, switch, drop, log, sampled, mixed, rejected, damage, overwritten>>

Replace ==
    /\ undo = "reserved"
    /\ active' = 1
    /\ proof' = FALSE
    /\ receipt' = TRUE
    /\ allUndos' = allUndos + 1
    /\ undo' = "visible"
    /\ UNCHANGED <<kept, allVersions, selected, precise, restart, second, def, over, switch, drop, log,
          sampled, mixed, rejected, damage, overwritten>>

Commit ==
    /\ undo = "visible"
    /\ undo' = "reverted"
    /\ UNCHANGED <<active, kept, allVersions, proof, selected, receipt, allUndos, precise, restart, second,
          def, over, switch, drop, log, sampled, mixed, rejected, damage, overwritten>>

Restart ==
    /\ Busy /\ ~restart
    /\ restart' = TRUE
    /\ undo' = "interrupted"
    /\ UNCHANGED <<active, kept, allVersions, proof, selected, receipt, allUndos, precise, second, def, over,
          switch, drop, log, sampled, mixed, rejected, damage, overwritten>>

SyncUndo ==
    /\ undo = "interrupted"
    /\ undo' = "synced"
    /\ UNCHANGED <<active, kept, allVersions, proof, selected, receipt, allUndos, precise, restart, second,
          def, over, switch, drop, log, sampled, mixed, rejected, damage, overwritten>>

Reconcile ==
    /\ undo = "synced"
    /\ undo' = IF receipt THEN "reverted" ELSE "accepted"
    /\ UNCHANGED <<active, kept, allVersions, proof, selected, receipt, allUndos, precise, restart, second,
          def, over, switch, drop, log, sampled, mixed, rejected, damage, overwritten>>

Retry ==
    /\ undo = "reverted"
    /\ allUndos' = (allUndos)
    /\ undo' = "returned"
    /\ UNCHANGED <<active, kept, allVersions, proof, selected, receipt, precise, restart, second, def, over,
          switch, drop, log, sampled, mixed, rejected, damage, overwritten>>

Assign ==
    \E target \in {"default","conversation"}, p \in {"B","none"}:
        /\ Wake /\ ~Busy /\ switch = "ready"
        /\ (~History \/ (target = "conversation" /\ p = "B"))
        /\ (Valid(p))
        /\ def' = IF target = "default" THEN p ELSE def
        /\ over' = IF target = "default" THEN over ELSE IF p = "none" THEN "inherit" ELSE p
        /\ switch' = IF Effective' # Effective THEN "published" ELSE "done"
        /\ UNCHANGED <<active, kept, allVersions, proof, selected, undo, receipt, allUndos, precise, restart,
              second, drop, log, sampled, mixed, rejected, damage, overwritten>>

StopAfterSwitch ==
    /\ switch = "published" /\ ~restart /\ ~Busy
    /\ restart' = TRUE
    /\ switch' = "done"
    /\ UNCHANGED <<active, kept, allVersions, proof, selected, undo, receipt, allUndos, precise, second, def,
          over, drop, log, sampled, mixed, rejected, damage, overwritten>>

ClearDrops ==
    /\ switch = "published" /\ ~Busy
    /\ drop' = FALSE
    /\ switch' = "done"
    /\ UNCHANGED <<active, kept, allVersions, proof, selected, undo, receipt, allUndos, precise, restart,
          second, def, over, log, sampled, mixed, rejected, damage, overwritten>>

UndoWords ==
    /\ Wake /\ ~Busy /\ log = "added" /\ drop
    /\ drop' = FALSE
    /\ log' = "removed"
    /\ UNCHANGED <<active, kept, allVersions, proof, selected, undo, receipt, allUndos, precise, restart,
          second, def, over, switch, sampled, mixed, rejected, damage, overwritten>>

RestoreWords ==
    /\ Wake /\ ~History /\ ~Busy /\ log = "removed" /\ ~drop
    /\ drop' = TRUE
    /\ log' = "restored"
    /\ UNCHANGED <<active, kept, allVersions, proof, selected, undo, receipt, allUndos, precise, restart,
          second, def, over, switch, sampled, mixed, rejected, damage, overwritten>>

ReadWords ==
    /\ Wake /\ sampled = "none"
    /\ sampled' = IF drop THEN "old" ELSE "empty"
    /\ UNCHANGED <<active, kept, allVersions, proof, selected, undo, receipt, allUndos, precise, restart,
          second, def, over, switch, drop, log, mixed, rejected, damage, overwritten>>

ReadNames ==
    /\ sampled \in {"old","empty"}
    /\ mixed' = (mixed \/ (sampled = "old" /\ Effective = "B"))
    /\ sampled' = "shown"
    /\ UNCHANGED <<active, kept, allVersions, proof, selected, undo, receipt, allUndos, precise, restart,
          second, def, over, switch, drop, log, rejected, damage, overwritten>>

Complete == switch = "done" /\ sampled = "shown"
HistoryComplete == ~Busy /\ undo # "interrupted" /\ selected /\ rejected /\ 3 \in allVersions
Stopped == IF Normal THEN Complete /\ (~History \/ HistoryComplete)
           ELSE damage # "invalidEntry" \/ overwritten

Done == Stopped /\ UNCHANGED vars

Next ==
    \/ EditDamaged
    \/ Create
    \/ Approve
    \/ AppendDraft
    \/ Select
    \/ Reject
    \/ ReserveUndo
    \/ Replace
    \/ Commit
    \/ Restart
    \/ SyncUndo
    \/ Reconcile
    \/ Retry
    \/ Assign
    \/ StopAfterSwitch
    \/ ClearDrops
    \/ UndoWords
    \/ RestoreWords
    \/ ReadWords
    \/ ReadNames
    \/ Done

Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ active \in Versions /\ kept \subseteq 0..3 /\ allVersions \subseteq 0..3
    /\ proof \in BOOLEAN /\ selected \in BOOLEAN /\ receipt \in BOOLEAN /\ restart \in BOOLEAN
    /\ undo \in {"accepted","reserved","visible","interrupted","synced","reverted","returned"}
    /\ allUndos \in 0..2 /\ precise \in BOOLEAN
    /\ second \in {"fixed","absent","draft","approved"} /\ def \in {"A","B","none"} /\ over \in {"inherit","A","B"}
    /\ switch \in {"ready","published","done"} /\ drop \in BOOLEAN
    /\ log \in {"added","removed","restored"} /\ sampled \in {"none","old","empty","shown"}
    /\ mixed \in BOOLEAN /\ rejected \in BOOLEAN /\ overwritten \in BOOLEAN
    /\ damage \in {"none","library","prompt","invalidEntry"}

UndoExactActivation ==
    /\ precise
    /\ undo = "visible" => active = 1 /\ receipt

UndoOnce ==
    /\ allUndos <= 1
    /\ undo \in {"reverted","returned"} => allUndos = 1

AssignmentIntegrity ==
    /\ Valid(def) /\ Valid(over) /\ Valid(Effective)

ProtectedVersionRetention ==
    /\ Protected \subseteq kept
    /\ kept \subseteq allVersions
    /\ 3 \in allVersions => 3 \in kept

WakeIdentityConsistency ==
    /\ ~mixed

DamagedLibraryPreserved ==
    /\ ~overwritten

====
