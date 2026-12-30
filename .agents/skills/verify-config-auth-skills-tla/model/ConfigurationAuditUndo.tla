---------------- MODULE ConfigurationAuditUndo ----------------
(*
 * Sync commit: 623923d6
 * config_tx.rs 286-345, 1322-1359, 1748-1941. console.rs 9336-9449.
 *)
EXTENDS Naturals

VARIABLES phase, operation, config, role, registry, fileMember, blob, receipt, snapshot, later, attempted, exact, saved, report, claim, member, resultFields, diff
vars == <<phase, operation, config, role, registry, fileMember, blob, receipt, snapshot, later, attempted, exact, saved, report, claim, member, resultFields, diff>>

\* 0 prior, 1 audited, 2 concurrent, 3 changed backup or new page value.
Fields == {"bootstrap","credential","ordinary"}
Hidden == {"credential","ordinary"}
Init ==
    /\ phase = "start" /\ operation \in {"undo","page"}
    /\ member \in {0,1}
    /\ config = 1 /\ role = 1 /\ registry = 1 /\ fileMember = member
    /\ blob \in (IF operation = "undo" THEN {"valid","invalid","otherJson"} ELSE {"valid"})
    /\ receipt \in (IF operation = "undo" THEN {"current","wrongRequest","wrongPrior"} ELSE {"current"})
    /\ snapshot = <<1,1>> /\ later = "none" /\ attempted = 0
    /\ diff = FALSE /\ saved = {} /\ resultFields = {}
    /\ exact = TRUE /\ report = FALSE /\ claim = FALSE

\* A cooperating second editor takes the same social gate.
Free == {"start","validated","failed","denied","success"}
OtherEditor ==
    /\ phase \in Free /\ operation = "undo" /\ later = "none"
    /\ later' \in {"config","role","policy"}
    /\ config' = IF later' = "config" THEN 2 ELSE config
    /\ role' = IF later' = "role" THEN 2 ELSE role
    /\ registry' = IF later' = "policy" THEN 2 ELSE registry
    /\ UNCHANGED <<phase, operation, fileMember, blob, receipt, snapshot, attempted, exact, saved, report, claim, member, resultFields, diff>>

Validate ==
    /\ phase = "start" /\ operation = "undo"
    /\ phase' = IF blob = "invalid" THEN "denied" ELSE "validated"
    /\ UNCHANGED <<operation, config, role, registry, fileMember, blob, receipt, snapshot, later, attempted, exact, saved, report, claim, member, resultFields, diff>>

PolicyMatches == receipt = "current" /\ registry = 1
Snapshot ==
    /\ phase = "validated"
    /\ snapshot' = <<config,role>>
    /\ phase' = IF config = 1 /\ role = 1 /\ PolicyMatches THEN "config" ELSE "denied"
    /\ UNCHANGED <<operation, config, role, registry, fileMember, blob, receipt, later, attempted, exact, saved, report, claim, member, resultFields, diff>>

\* Each write can fail before replacement or report a sync error after it.
WriteConfig ==
    /\ phase = "config"
    /\ attempted' = 1 /\ config' \in {config,0}
    /\ fileMember' = fileMember
    /\ exact' = (snapshot = <<1,1>> /\ PolicyMatches)
    /\ phase' \in (IF config' = 0 THEN {"role","rollbackConfig"} ELSE {"rollbackConfig"})
    /\ diff' = (phase' = "role")
    /\ UNCHANGED <<operation, role, registry, blob, receipt, snapshot, later, saved, report, claim, member, resultFields>>

WriteRole ==
    /\ phase = "role" /\ attempted' = 2
    /\ role' \in {role, IF blob = "otherJson" THEN 3 ELSE 0}
    /\ exact' = (exact /\ role' # 3)
    /\ phase' \in (IF role' = 1 THEN {"rollbackRole"} ELSE {"policy","rollbackRole"})
    /\ UNCHANGED <<operation, config, registry, fileMember, blob, receipt, snapshot, later, saved, report, claim, member, resultFields, diff>>

\* Revalidation and policy publication share the immediate transaction.
ApplyPolicy ==
    /\ phase = "policy" /\ PolicyMatches
    /\ registry' = 0 /\ phase' = "finish"
    /\ UNCHANGED <<operation, config, role, fileMember, blob, receipt, snapshot, later, attempted, exact, saved, report, claim, member, resultFields, diff>>

PolicyError ==
    /\ phase = "policy" /\ phase' = "uncertain"
    /\ UNCHANGED <<operation, config, role, registry, fileMember, blob, receipt, snapshot, later, attempted, exact, saved, report, claim, member, resultFields, diff>>

ProbeStore ==
    /\ phase = "uncertain"
    /\ phase' \in {"failed","rollbackRole"}
    /\ UNCHANGED <<operation, config, role, registry, fileMember, blob, receipt, snapshot, later, attempted, exact, saved, report, claim, member, resultFields, diff>>

RollbackRole ==
    /\ phase = "rollbackRole"
    /\ role' \in {role,snapshot[2]}
    /\ phase' = "rollbackConfig"
    /\ UNCHANGED <<operation, config, registry, fileMember, blob, receipt, snapshot, later, attempted, exact, saved, report, claim, member, resultFields, diff>>

RollbackConfig ==
    /\ phase = "rollbackConfig"
    /\ config' \in {config,snapshot[1]}
    /\ diff' = (diff /\ config' # snapshot[1])
    /\ phase' = "failed"
    /\ UNCHANGED <<operation, role, registry, fileMember, blob, receipt, snapshot, later, attempted, exact, saved, report, claim, member, resultFields>>

PageStore ==
    /\ phase = "start" /\ operation = "page"
    /\ registry' = 3 /\ phase' = "pageFile"
    /\ UNCHANGED <<operation, config, role, fileMember, blob, receipt, snapshot, later, attempted, exact, saved, report, claim, member, resultFields, diff>>

PageFile ==
    /\ phase = "pageFile"
    /\ config' \in {config,3}
    /\ fileMember' = member
    /\ phase' \in (IF config' = 3 THEN {"finish","failed"} ELSE {"failed"})
    /\ diff' = (phase' = "finish")
    /\ UNCHANGED <<operation, role, registry, blob, receipt, snapshot, later, attempted, exact, saved, report, claim, member, resultFields>>

Interrupt ==
    /\ phase \in {"config","role","policy","uncertain","rollbackRole","rollbackConfig","pageFile","finish"}
    /\ phase' = "crashed"
    /\ UNCHANGED <<operation, config, role, registry, fileMember, blob, receipt, snapshot, later, attempted, exact, saved, report, claim, member, resultFields, diff>>

\* Capture completeness at the reply, before a later edit can change it.
Complete == IF operation = "page" THEN config = 3 /\ registry = 3
            ELSE config = 0 /\ role = (IF blob = "otherJson" THEN 3 ELSE 0) /\ registry = 0
Reply ==
    /\ phase = "finish"
    /\ phase' \in {"success","failed"}
    /\ claim' = (phase' = "success")
    /\ report' = Complete
    /\ resultFields' = IF operation = "undo" /\ claim' THEN {"id","restored","settingsKept"} ELSE {}
    /\ UNCHANGED <<operation, config, role, registry, fileMember, blob, receipt, snapshot, later, attempted, exact, saved, member, diff>>

\* Project the config backup and response onto presence of a protected field.
Audit ==
    /\ phase \in {"success","failed","denied"}
    /\ saved' = IF ~diff THEN {} ELSE Fields \ Hidden
    /\ phase' = "done"
    /\ UNCHANGED <<operation, config, role, registry, fileMember, blob, receipt, snapshot, later, attempted, exact, report, claim, member, resultFields, diff>>

Done == phase \in {"done","crashed"} /\ UNCHANGED vars

TypeOK ==
    /\ operation \in {"undo","page"}
    /\ phase \in Free \cup {"crashed","config","role","policy","uncertain","rollbackRole","rollbackConfig","pageFile","finish","done"}
    /\ config \in 0..3 /\ role \in 0..3 /\ registry \in 0..3 /\ fileMember \in 0..3
    /\ blob \in {"valid","invalid","otherJson"} /\ snapshot \in [1..2 -> 1..2]
    /\ receipt \in {"current","wrongRequest","wrongPrior"} /\ attempted \in 0..2
    /\ later \in {"none","config","role","policy"}
    /\ diff \in BOOLEAN /\ saved \subseteq Fields /\ member \in 0..1
    /\ resultFields \subseteq {"id","restored","settingsKept","credential"}
    /\ exact \in BOOLEAN /\ report \in BOOLEAN /\ claim \in BOOLEAN

RegistryOwnershipPreserved == fileMember = member /\ (phase = "role" => registry = 1)
ExactUndoTarget == exact
NoPartialSuccessClaim == claim => report
CompensationPreservesConcurrentWork ==
    /\ (later = "config" => config = 2)
    /\ (later = "role" => role = 2)
    /\ (later = "policy" => registry = 2)
SensitiveHistoryExcluded == (saved \cup resultFields) \cap Hidden = {}

Next ==
    \/ OtherEditor
    \/ Validate
    \/ Snapshot
    \/ WriteConfig
    \/ WriteRole
    \/ ApplyPolicy
    \/ PolicyError
    \/ ProbeStore
    \/ RollbackRole
    \/ RollbackConfig
    \/ PageStore
    \/ PageFile
    \/ Interrupt
    \/ Reply
    \/ Audit
    \/ Done

Spec == Init /\ [][Next]_vars
====
