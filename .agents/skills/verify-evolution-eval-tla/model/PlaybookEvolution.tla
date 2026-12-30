---- MODULE PlaybookEvolution ----
(*
 * Sync commit: 99c66fd0
 * Playbook approvals, activation and rollback
 *)
EXTENDS Naturals, FiniteSets

VARIABLES kind, legacy, boot, marked, allImports, row, phase, passed, checked, active, owner, previous,
      accepted, reverted, allWrites, aligned, exact
vars == <<kind, legacy, boot, marked, allImports, row, phase, passed, checked, active, owner, previous,
      accepted, reverted, allWrites, aligned, exact>>

P == 1..2
Data == 0..2
Digest == kind = "digest"
Allowed(i) == i = 2 \/ legacy # "locked"
Current == IF active = {} THEN 0 ELSE CHOOSE i \in active : TRUE
Ready == boot = "done"
\* 1 is imported, 2 is newly proposed. Identities include immutable text.
\* owner=3 is the synthetic rollback receipt, distinct from its text.
Terminal(i) == phase[i] \in {"stop","lost"} \/ (row[i] = "pending" /\ ~Allowed(i))

Init ==
    /\ kind \in {"digest","setting"}
    /\ legacy \in {"valid","failed","locked"}
    /\ boot = "read"
    /\ marked = FALSE
    /\ allImports = 0
    /\ row = [i \in P |-> "absent"]
    /\ phase = [i \in P |-> "idle"]
    /\ passed = {}
    /\ checked = {}
    /\ active = {}
    /\ owner = 0
    /\ previous = [i \in P |-> 0]
    /\ accepted = {}
    /\ reverted = {}
    /\ allWrites = {}
    /\ aligned = {}
    /\ exact = TRUE

Import ==
    /\ boot = "read" /\ ~marked
    /\ marked' = TRUE
    /\ allImports' = allImports + 1
    /\ row' = [row EXCEPT ![1] = "pending"]
    /\ passed' = IF legacy = "failed" THEN {} ELSE {1}
    /\ boot' = "rename"
    /\ UNCHANGED <<kind, legacy, phase, checked, active, owner, previous, accepted, reverted, allWrites,
          aligned, exact>>

Interrupt ==
    /\ boot = "rename"
    /\ boot' = "read"
    /\ UNCHANGED <<kind, legacy, marked, allImports, row, phase, passed, checked, active, owner, previous,
          accepted, reverted, allWrites, aligned, exact>>

SkipImport ==
    /\ boot = "read" /\ marked
    /\ boot' = "rename"
    /\ UNCHANGED <<kind, legacy, marked, allImports, row, phase, passed, checked, active, owner, previous,
          accepted, reverted, allWrites, aligned, exact>>

Rename ==
    /\ boot = "rename"
    /\ boot' = "done"
    /\ UNCHANGED <<kind, legacy, marked, allImports, row, phase, passed, checked, active, owner, previous,
          accepted, reverted, allWrites, aligned, exact>>

Evaluate ==
    \E g \in {"critic","local","veto"}:
        /\ Ready /\ phase[2] = "idle" /\ row[2] = "absent"
        /\ passed' = IF g = "veto" THEN passed ELSE passed \cup {2}
        /\ phase' = [phase EXCEPT ![2] = g]
        /\ UNCHANGED <<kind, legacy, boot, marked, allImports, row, checked, active, owner, previous,
              accepted, reverted, allWrites, aligned, exact>>

Propose ==
    /\ phase[2] \in {"critic","local","veto"}
    /\ row' = [row EXCEPT ![2] = IF 2 \in passed THEN "pending" ELSE "rejected"]
    /\ phase' = [phase EXCEPT ![2] = IF 2 \in passed THEN "idle" ELSE "stop"]
    /\ UNCHANGED <<kind, legacy, boot, marked, allImports, passed, checked, active, owner, previous,
          accepted, reverted, allWrites, aligned, exact>>

Refuse ==
    /\ Ready /\ row[2] = "absent" /\ phase[2] = "idle"
    /\ phase' = [phase EXCEPT ![2] = "stop"]
    /\ UNCHANGED <<kind, legacy, boot, marked, allImports, row, passed, checked, active, owner, previous,
          accepted, reverted, allWrites, aligned, exact>>

ReadApproval ==
    \E i \in P:
        /\ Ready /\ row[i] = "pending" /\ phase[i] = "idle"
        /\ (Allowed(i))
        /\ phase' = [phase EXCEPT ![i] = "read"]
        /\ UNCHANGED <<kind, legacy, boot, marked, allImports, row, passed, checked, active, owner, previous,
              accepted, reverted, allWrites, aligned, exact>>

Recheck ==
    \E i \in P:
        /\ phase[i] = "read"
        /\ checked' = checked \cup {i}
        /\ phase' = [phase EXCEPT ![i] = "checked"]
        /\ UNCHANGED <<kind, legacy, boot, marked, allImports, row, passed, active, owner, previous,
              accepted, reverted, allWrites, aligned, exact>>

Reject ==
    \E i \in P:
        /\ Ready /\ row[i] = "pending"
        /\ row' = [row EXCEPT ![i] = "rejected"]
        /\ phase' = [phase EXCEPT ![i] = IF @ = "idle" THEN "stop" ELSE @]
        /\ UNCHANGED <<kind, legacy, boot, marked, allImports, passed, checked, active, owner, previous,
              accepted, reverted, allWrites, aligned, exact>>

ApproveDigest ==
    \E i \in P:
        /\ Digest /\ phase[i] = "checked" /\ row[i] = "pending"
        /\ previous' = [previous EXCEPT ![i] = Current]
        /\ active' = ({i})
        /\ owner' = i
        /\ row' = [row EXCEPT ![i] = "approved"]
        /\ accepted' = accepted \cup {i}
        /\ allWrites' = allWrites \cup active'
        /\ phase' = [phase EXCEPT ![i] = "approved"]
        /\ aligned' = active'
        /\ UNCHANGED <<kind, legacy, boot, marked, allImports, passed, checked, reverted, exact>>

WriteSetting ==
    \E i \in P:
        /\ ~Digest /\ phase[i] = "checked"
        /\ previous' = [previous EXCEPT ![i] = Current]
        /\ active' = {i}
        /\ owner' = i
        /\ allWrites' = allWrites \cup active'
        /\ phase' = [phase EXCEPT ![i] = "written"]
        /\ UNCHANGED <<aligned, kind, legacy, boot, marked, allImports, row, passed, checked, accepted,
              reverted, exact>>

RecordSetting ==
    \E i \in P:
        /\ phase[i] = "written" /\ row[i] = "pending"
        /\ row' = [row EXCEPT ![i] = "approved"]
        /\ accepted' = accepted \cup {i}
        /\ phase' = [phase EXCEPT ![i] = "approved"]
        /\ aligned' = {i}
        /\ UNCHANGED <<kind, legacy, boot, marked, allImports, passed, checked, active, owner, previous,
              reverted, allWrites, exact>>

ReadRollback ==
    \E i \in P:
        /\ phase[i] = "approved" /\ row[i] = "approved"
        /\ phase' = [phase EXCEPT ![i] = "rolling"]
        /\ UNCHANGED <<kind, legacy, boot, marked, allImports, row, passed, checked, active, owner, previous,
              accepted, reverted, allWrites, aligned, exact>>

RollbackDigest ==
    \E i \in P:
        /\ Digest /\ phase[i] = "rolling" /\ row[i] = "approved"
        /\ active' = IF owner = i THEN {previous[i]} \ {0} ELSE active
        /\ owner' = IF owner # i THEN owner ELSE IF active' = {} THEN 0 ELSE 3
        /\ exact' = (exact /\ (owner = i \/ active' = active))
        /\ row' = [row EXCEPT ![i] = "reverted"]
        /\ reverted' = reverted \cup {i}
        /\ phase' = [phase EXCEPT ![i] = "stop"]
        /\ aligned' = active'
        /\ UNCHANGED <<kind, legacy, boot, marked, allImports, passed, checked, previous, accepted, allWrites>>

RollbackSetting ==
    \E i \in P:
        /\ ~Digest /\ phase[i] = "rolling"
        /\ active' = {previous[i]} \ {0}
        /\ owner' = previous[i]
        /\ exact' = (exact /\ (owner = i \/ active' = active))
        /\ phase' = [phase EXCEPT ![i] = "restored"]
        /\ UNCHANGED <<aligned, kind, legacy, boot, marked, allImports, row, passed, checked, previous,
              accepted, reverted, allWrites>>

RecordRollback ==
    \E i \in P:
        /\ phase[i] = "restored" /\ row[i] = "approved"
        /\ row' = [row EXCEPT ![i] = "reverted"]
        /\ reverted' = reverted \cup {i}
        /\ phase' = [phase EXCEPT ![i] = "stop"]
        /\ aligned' = {previous[i]} \ {0}
        /\ UNCHANGED <<kind, legacy, boot, marked, allImports, passed, checked, active, owner, previous,
              accepted, allWrites, exact>>

Lost ==
    \E i \in P:
        /\ (phase[i] \in {"written","restored"} \/ (Digest /\ phase[i] = "checked" /\ row[i] = "rejected"))
        /\ phase' = [phase EXCEPT ![i] = "lost"]
        /\ UNCHANGED <<kind, legacy, boot, marked, allImports, row, passed, checked, active, owner, previous,
              accepted, reverted, allWrites, aligned, exact>>

FailStore ==
    \E i \in P:
        /\ phase[i] \in {"written","restored"}
        /\ phase' = [phase EXCEPT ![i] = "repair"]
        /\ UNCHANGED <<kind, legacy, boot, marked, allImports, row, passed, checked, active, owner, previous,
              accepted, reverted, allWrites, aligned, exact>>

Compensate ==
    \E i \in P:
        /\ phase[i] = "repair"
        /\ owner' = IF row[i] = "approved" THEN i ELSE previous[i]
        /\ active' = {owner'} \ {0}
        /\ exact' = (exact /\ (owner = (IF row[i] = "approved" THEN previous[i] ELSE i) \/ active' = active))
        /\ phase' = [phase EXCEPT ![i] = "stop"]
        /\ UNCHANGED <<aligned, kind, legacy, boot, marked, allImports, row, passed, checked, previous,
              accepted, reverted, allWrites>>

Done == (Ready /\ (\A i \in P : Terminal(i))) /\ UNCHANGED vars

Next ==
    \/ Import
    \/ Interrupt
    \/ SkipImport
    \/ Rename
    \/ Evaluate
    \/ Propose
    \/ Refuse
    \/ ReadApproval
    \/ Recheck
    \/ Reject
    \/ ApproveDigest
    \/ WriteSetting
    \/ RecordSetting
    \/ ReadRollback
    \/ RollbackDigest
    \/ RollbackSetting
    \/ RecordRollback
    \/ Lost
    \/ FailStore
    \/ Compensate
    \/ Done

Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ kind \in {"digest","setting"} /\ legacy \in {"valid","failed","locked"}
    /\ boot \in {"read","rename","done"} /\ marked \in BOOLEAN /\ allImports \in 0..2
    /\ row \in [P -> {"absent","pending","rejected","approved","reverted"}]
    /\ phase \in [P -> {"idle","critic","local","veto","read","checked","approved","written","rolling","restored","repair","lost","stop"}]
    /\ passed \subseteq P /\ checked \subseteq P /\ active \subseteq P /\ owner \in 0..3
    /\ previous \in [P -> Data] /\ accepted \subseteq P /\ reverted \subseteq P
    /\ aligned \subseteq P /\ allWrites \subseteq P /\ exact \in BOOLEAN

EditableTierOnly ==
    /\ \A i \in allWrites : Allowed(i)

EvaluatedProposalOnly ==
    /\ allWrites \subseteq (passed \cap checked)

SingleActiveOverride ==
    /\ Digest => Cardinality(active) <= 1

OutcomeAndActivationAgree ==
    /\ active \subseteq (accepted \ reverted)
    /\ \A i \in active : row[i] = "approved"
    /\ \A i \in P : (row[i] = "reverted") = (i \in reverted)
    /\ \A i \in P : (row[i] \in {"approved","reverted"}) = (i \in accepted)
    /\ active = aligned

RollbackExactVersion ==
    /\ exact

LegacyImportOnce ==
    /\ allImports <= 1
    /\ marked = (allImports = 1)

====
