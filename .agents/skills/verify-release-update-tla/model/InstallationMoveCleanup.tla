---- MODULE InstallationMoveCleanup ----
(*
 * Sync commit: 623923d6
 * HER installation move, rollback and cleanup
 *)
EXTENDS Naturals

VARIABLES pc, cmd, spent, fresh, replay, phase, oldLive, newLive, legacy,
          task, originals, copied, matched, external, archived, preserved,
          planned, moved, logged, certified, deleted, recorded
vars == <<pc, cmd, spent, fresh, replay, phase, oldLive, newLive, legacy,
          task, originals, copied, matched, external, archived, preserved,
          planned, moved, logged, certified, deleted, recorded>>

Items == {"memory","backup"}
Commands == {"move","rollback","quarantine","resume","delete"}
Saves == {"Preflight","Staged","OldTasksDisabled","Stopping","OldStopped",
          "Copied","Configured","Registering","Registered","Starting","Done","RolledBack"}
Steps == {"claim","consume","plan","confirm","stage","disable","idle","stopOld",
          "copy","compare","configure","register","running","start","health","live",
          "removeTask","stopNew","restoreTask","restart","aside","savePlan","preserve",
          "hash","saveMemory","saveBackup","relocate","saveMove","destinations","certify","cutover",
          "freshPlan","saveDelete","scan","remove","saveRemoval","taskCheck","unregister",
          "saveTask","completed","end"}
Moving == cmd \in {"move","rollback"}
Targets == IF external THEN {"memory"} ELSE Items
Token == IF cmd \in {"move","quarantine"} THEN 1 ELSE 2
First(pool) == IF "memory" \in pool THEN "memory" ELSE "backup"

Init ==
    /\ pc = "claim" /\ cmd \in {"move","quarantine"}
    /\ spent = {} /\ fresh = FALSE /\ replay = FALSE
    /\ phase = IF Moving THEN "none" ELSE "Done"
    /\ oldLive = Moving /\ newLive = ~Moving
    /\ legacy = IF Moving THEN "enabled" ELSE "disabled"
    /\ task = ~Moving /\ originals = Items
    /\ copied = IF Moving THEN {} ELSE Items
    /\ matched = copied
    /\ external \in (IF Moving THEN {FALSE} ELSE BOOLEAN)
    /\ archived \in (IF Moving THEN {{}} ELSE SUBSET Items) /\ preserved = {}
    /\ planned = FALSE /\ moved = {} /\ logged = {} /\ certified = FALSE
    /\ deleted = {} /\ recorded = {}

TypeOK ==
    /\ pc \in (Steps \cup Saves) /\ cmd \in Commands /\ spent \subseteq 1..2
    /\ fresh \in BOOLEAN /\ replay \in BOOLEAN /\ phase \in (Saves \cup {"none"})
    /\ oldLive \in BOOLEAN /\ newLive \in BOOLEAN /\ task \in BOOLEAN
    /\ legacy \in {"enabled","disabled","removed"}
    /\ originals \subseteq Items /\ copied \subseteq Items /\ matched \subseteq Items
    /\ external \in BOOLEAN /\ archived \subseteq Items /\ preserved \subseteq Items
    /\ planned \in BOOLEAN /\ moved \subseteq Items /\ logged \subseteq Items
    /\ certified \in BOOLEAN /\ deleted \subseteq Items /\ recorded \subseteq Items

OneUseAuthorization == ~replay
VerifiedCopyBeforeRetirement ==
    /\ (newLive => matched = Items)
    /\ (Items \ originals) \subseteq matched
SingleActiveLayout == ~(oldLive /\ newLive)
RollbackPreservesOriginals ==
    /\ (Moving => originals = Items)
    /\ Items \ deleted = originals \cup (moved \ deleted)
    /\ originals \cap moved = {}
    /\ (moved # {} => planned)
DeletionRequiresDisposition ==
    /\ deleted \subseteq (logged \cap moved \cap archived)
    /\ (deleted # {} => certified /\ cmd = "delete")
    /\ (legacy = "removed" => certified /\ deleted = Items)

auth == <<cmd, spent, fresh, replay>>
layout == <<phase, oldLive, newLive, legacy, task>>
inventory == <<originals, copied, matched, external>>
cleanup == <<archived, preserved, planned, moved, logged, certified, deleted, recorded>>
data == <<auth, layout, inventory, cleanup>>
Go(src, dst) == pc = src /\ pc' = dst /\ UNCHANGED data

\* Each command uses its own go file. Flush the identity before handle deletion.
Claim ==
    /\ pc = "claim" /\ pc' = "consume"
    /\ fresh' = (Token \notin spent) /\ spent' = spent \cup {Token}
    /\ UNCHANGED <<cmd, replay, layout, inventory, cleanup>>
ClaimCrash == Go("consume", "claim")
Consume ==
    /\ pc = "consume" /\ pc' = IF fresh THEN "plan" ELSE "end"
    /\ UNCHANGED data
ReadPlan ==
    /\ pc = "plan"
    /\ pc' \in (IF cmd = "delete" /\ ~certified THEN {"end"} ELSE {"confirm","end"})
    /\ UNCHANGED data
Confirm ==
    /\ pc = "confirm"
    /\ pc' = CASE cmd = "move" -> "Preflight"
               [] cmd = "rollback" -> "removeTask"
               [] cmd = "delete" -> "freshPlan"
               [] OTHER -> "savePlan"
    /\ replay' = (replay \/ ~fresh)
    /\ UNCHANGED <<cmd, spent, fresh, layout, inventory, cleanup>>

\* Phase name in pc means the corresponding Save-State has yet to commit.
After(p) ==
    CASE p = "Preflight" -> "stage"
      [] p = "Staged" -> "OldTasksDisabled"
      [] p = "OldTasksDisabled" -> "disable"
      [] p = "Stopping" -> "stopOld"
      [] p = "OldStopped" -> "copy"
      [] p = "Copied" -> "configure"
      [] p = "Configured" -> "Registering"
      [] p = "Registering" -> "register"
      [] p = "Registered" -> "running"
      [] p = "Starting" -> "start"
      [] p = "Done" -> "completed"
      [] OTHER -> "end"
SavePhase ==
    /\ pc \in Saves /\ phase' = pc /\ pc' = After(pc)
    /\ UNCHANGED <<auth, oldLive, newLive, legacy, task, inventory, cleanup>>
Stage == Go("stage","Staged")
DisableTask ==
    /\ pc = "disable" /\ pc' = "idle" /\ legacy' = "disabled"
    /\ UNCHANGED <<auth, phase, oldLive, newLive, task, inventory, cleanup>>
CheckIdle == Go("idle","Stopping")
StopOld ==
    /\ pc = "stopOld" /\ pc' = "OldStopped" /\ oldLive' = FALSE
    /\ UNCHANGED <<auth, phase, newLive, legacy, task, inventory, cleanup>>
CopyTree ==
    /\ pc = "copy" /\ pc' = "compare"
    /\ copied' = copied \cup {First(Items \ copied)}
    /\ UNCHANGED <<auth, layout, originals, matched, external, cleanup>>
CompareManifest ==
    /\ pc = "compare" /\ matched' = copied
    /\ pc' = IF copied = Items THEN "Copied" ELSE "copy"
    /\ UNCHANGED <<auth, layout, originals, copied, external, cleanup>>
Configure == Go("configure","Configured")
Register ==
    /\ pc = "register" /\ task' = TRUE /\ pc' = "Registered"
    /\ UNCHANGED <<auth, phase, oldLive, newLive, legacy, inventory, cleanup>>
SetRunning == Go("running","Starting")
StartNew ==
    /\ pc = "start" /\ newLive' = TRUE /\ pc' = "health"
    /\ UNCHANGED <<auth, phase, oldLive, legacy, task, inventory, cleanup>>
Health == Go("health","live")
Heartbeat == Go("live","Done")

\* A caught fault runs in-process rollback. A new invocation needs a new claim.
MoveFault ==
    /\ cmd = "move" /\ phase # "none" /\ pc \notin {"completed","end"}
    /\ cmd' = "rollback" /\ pc' = "removeTask"
    /\ UNCHANGED <<spent, fresh, replay, layout, inventory, cleanup>>
AfterDone ==
    /\ pc = "completed" /\ pc' \in {"claim","end"}
    /\ cmd' = IF pc' = "claim" THEN "rollback" ELSE cmd
    /\ UNCHANGED <<spent, fresh, replay, layout, inventory, cleanup>>
Crash ==
    /\ pc \notin {"claim","consume","plan","confirm","completed","end","Preflight"}
    /\ cmd' = CASE cmd = "move" -> "rollback"
                [] cmd = "quarantine" -> "resume"
                [] OTHER -> cmd
    /\ pc' = IF cmd \in {"move","quarantine"} THEN "claim" ELSE "end"
    /\ UNCHANGED <<spent, fresh, replay, layout, inventory, cleanup>>
RemoveTask ==
    /\ pc = "removeTask" /\ task' = FALSE
    /\ pc' = IF phase \in {"Registering","Registered","Starting","Done"}
             THEN "stopNew" ELSE IF phase \in {"Preflight","Staged"} THEN "aside" ELSE "restoreTask"
    /\ UNCHANGED <<auth, phase, oldLive, newLive, legacy, inventory, cleanup>>
StopNew ==
    /\ pc = "stopNew" /\ pc' = "restoreTask" /\ newLive' \in {FALSE, newLive}
    /\ UNCHANGED <<auth, phase, oldLive, legacy, task, inventory, cleanup>>
RestoreTask ==
    /\ pc = "restoreTask" /\ legacy' = "enabled"
    /\ pc' = IF newLive THEN "end" ELSE IF oldLive THEN "aside" ELSE "restart"
    /\ UNCHANGED <<auth, phase, oldLive, newLive, task, inventory, cleanup>>
RestartOld ==
    /\ pc = "restart" /\ oldLive' = TRUE /\ pc' = "aside"
    /\ UNCHANGED <<auth, phase, newLive, legacy, task, inventory, cleanup>>
MoveAside == Go("aside","RolledBack")

\* Save planned mappings before moving either tree. Resume reconciles the
\* source-absent/destination-present case before saving the next plan.
SavePlan ==
    /\ pc = "savePlan" /\ planned' = TRUE /\ logged' = moved
    /\ pc' = IF archived # Items THEN "preserve"
             ELSE IF moved # Targets THEN "relocate" ELSE "destinations"
    /\ UNCHANGED <<auth, layout, inventory, archived, preserved, moved, certified, deleted, recorded>>
ArchiveCopy == Go("preserve","hash")
CheckHash ==
    /\ pc = "hash" /\ pc' = IF "memory" \in archived THEN "saveBackup" ELSE "saveMemory"
    /\ archived' = archived \cup {First(Items \ archived)}
    /\ UNCHANGED <<auth, layout, inventory, preserved, planned, moved, logged, certified, deleted, recorded>>
SaveHash ==
    /\ pc \in {"saveMemory","saveBackup"}
    /\ preserved' = preserved \cup {IF pc = "saveMemory" THEN "memory" ELSE "backup"}
    /\ pc' = IF archived = Items THEN "relocate" ELSE "preserve"
    /\ UNCHANGED <<auth, layout, inventory, archived, planned, moved, logged, certified, deleted, recorded>>
Relocate ==
    /\ pc = "relocate" /\ pc' = "saveMove"
    /\ LET item == First(Targets \ moved) IN
         /\ moved' = moved \cup {item}
         /\ originals' = originals \ {item}
    /\ UNCHANGED <<auth, layout, copied, matched, external, archived, preserved,
                   planned, logged, certified, deleted, recorded>>
SaveMove ==
    /\ pc = "saveMove" /\ logged' = moved
    /\ pc' = IF moved = Targets THEN "destinations" ELSE "relocate"
    /\ UNCHANGED <<auth, layout, inventory, archived, preserved, planned, moved, certified, deleted, recorded>>
CheckDestinations == Go("destinations","certify")
Certify ==
    /\ pc = "certify" /\ certified' = TRUE
    /\ pc' = IF cmd = "resume" THEN "end" ELSE "cutover"
    /\ UNCHANGED <<auth, layout, inventory, archived, preserved, planned, moved, logged, deleted, recorded>>
BeginDelete ==
    /\ pc = "cutover" /\ cmd' = "delete" /\ pc' = "claim"
    /\ UNCHANGED <<spent, fresh, replay, layout, inventory, cleanup>>

\* Delete checks the plan again after confirmation, then checks hashes for
\* each target. Recorded external folders are added directly (1588-1591).
RefreshPlan ==
    /\ pc = "freshPlan" /\ pc' \in {"end","saveDelete"}
    /\ UNCHANGED data
SaveDelete == Go("saveDelete","scan")
Victim == First(Items \ deleted)
ScanTarget ==
    Go("scan", IF Victim \in archived /\ (Victim \in logged \/ external)
               THEN "remove" ELSE "end")
RemoveTree ==
    /\ pc = "remove" /\ pc' = "saveRemoval"
    /\ deleted' = deleted \cup {Victim} /\ originals' = originals \ {Victim}
    /\ UNCHANGED <<auth, layout, copied, matched, external, archived, preserved,
                   planned, moved, logged, certified, recorded>>
SaveRemoval ==
    /\ pc = "saveRemoval" /\ recorded' = deleted
    /\ pc' = IF deleted = Items THEN "taskCheck" ELSE "scan"
    /\ UNCHANGED <<auth, layout, inventory, archived, preserved, planned, moved, logged, certified, deleted>>
CheckTask ==
    /\ pc = "taskCheck" /\ pc' \in {"end","unregister"}
    /\ UNCHANGED data
Unregister ==
    /\ pc = "unregister" /\ pc' = "saveTask" /\ legacy' = "removed"
    /\ UNCHANGED <<auth, phase, oldLive, newLive, task, inventory, cleanup>>
SaveTask == Go("saveTask","end")
Done == pc = "end" /\ UNCHANGED vars

Next ==
    \/ Claim
    \/ ClaimCrash
    \/ Consume
    \/ ReadPlan
    \/ Confirm
    \/ SavePhase
    \/ Stage
    \/ DisableTask
    \/ CheckIdle
    \/ StopOld
    \/ CopyTree
    \/ CompareManifest
    \/ Configure
    \/ Register
    \/ SetRunning
    \/ StartNew
    \/ Health
    \/ Heartbeat
    \/ MoveFault
    \/ AfterDone
    \/ Crash
    \/ RemoveTask
    \/ StopNew
    \/ RestoreTask
    \/ RestartOld
    \/ MoveAside
    \/ SavePlan
    \/ ArchiveCopy
    \/ CheckHash
    \/ SaveHash
    \/ Relocate
    \/ SaveMove
    \/ CheckDestinations
    \/ Certify
    \/ BeginDelete
    \/ RefreshPlan
    \/ SaveDelete
    \/ ScanTarget
    \/ RemoveTree
    \/ SaveRemoval
    \/ CheckTask
    \/ Unregister
    \/ SaveTask
    \/ Done

Spec == Init /\ [][Next]_vars
====
