---- MODULE UpdateHandoverRollback ----
(*
 * Sync commit: 623923d6
 * HER handover, health and recovery
 *)
EXTENDS Naturals

VARIABLES pc, auto, fence, owners, idle, retired, links, op, prev, pending,
          verified, health, starts, recovery, alert, removed
vars == <<pc, auto, fence, owners, idle, retired, links, op, prev, pending,
          verified, health, starts, recovery, alert, removed>>

Images == {"old","previous","candidate"}
Values == Images \cup {"none"}
Phases == {"owner","helper","drop","spawn","gate","verify","trial","fallback",
           "turn","collect","ledger","retire","exit","create","park","publish",
           "clean","sync","crash","repair","discard","restart","start","record",
           "threshold","judge","mark","recover","wait","rollback","save","stop",
           "boot","finish","prune","end"}
Init ==
    /\ pc = "owner" /\ auto \in BOOLEAN
    /\ fence = FALSE /\ owners = FALSE /\ idle = FALSE /\ retired = FALSE
    /\ \E g \in {"old","previous","none"} : links = [cur |-> "old", good |-> g]
    /\ op = "activate" /\ prev = "none" /\ pending = "none"
    /\ verified = {"old","previous"}
    /\ health = "unknown" /\ starts = 0 /\ recovery = FALSE
    /\ alert = "none" /\ removed = "none"

TypeOK ==
    /\ pc \in Phases /\ auto \in BOOLEAN /\ fence \in BOOLEAN
    /\ owners \in BOOLEAN /\ idle \in BOOLEAN /\ retired \in BOOLEAN
    /\ links \in [{"cur","good"} -> Values]
    /\ op \in {"seed","activate","promote","restore","detached"}
    /\ prev \in Values /\ pending \in Values /\ verified \subseteq Images
    /\ health \in {"unknown","healthy","unhealthy"}
    /\ starts \in 0..3 /\ recovery \in BOOLEAN
    /\ alert \in {"none","pending","failed","restored"} /\ removed \in Values

Key == IF op \in {"seed","promote"} THEN "good" ELSE "cur"
Goal == CASE op = "seed" -> "old"
          [] op = "restore" -> links.good
          [] OTHER -> "candidate"
\* If unseeded, the verified current is the proposed first fallback.
Fallback == CASE links.good # "none" -> links.good
              [] op = "promote" -> prev
              [] OTHER -> links.cur
SafeRetirement ==
    retired => (owners /\ fence /\ (~auto \/ idle) /\ "candidate" \in verified)
ReachableLastGood == Fallback \in verified /\ Fallback # removed
CandidateBeforePromotion == links.good = "candidate" => health = "healthy"
CrashLoopContainment ==
    starts = 3 =>
        /\ recovery
        /\ pc \in {"threshold","rollback","recover","wait","save","stop","create",
                  "park","publish","clean","sync","boot","finish","prune",
                  "crash","repair","discard","restart","end"}
        /\ op # "promote"
        /\ (pc = "prune" => links.cur = links.good)
SafePruning ==
    removed # "none" => removed \notin {links.cur, links.good, prev, pending, Fallback}

barriers == <<auto, fence, owners, idle, retired>>
layout == <<links, op, prev, pending>>
status == <<verified, health, starts, recovery, alert, removed>>
data == <<barriers, layout, status>>
Go(src, dst) == pc = src /\ pc' = dst /\ UNCHANGED data
Probe(src, dst) == \E outcome \in {dst, "end"} : Go(src, outcome)

\* release.rs 1379, update.rs 565-606, handover.rs 31-65.
CheckOwner == Probe("owner", "helper")
PublishHelper == Go("helper", "drop")
ReleaseGate == Go("drop", "spawn")
SpawnHelper == Go("spawn", "gate")
AcquireGate == Probe("gate", "verify")
VerifyHandover ==
    /\ pc = "verify" /\ pc' \in {"trial","end"}
    /\ verified' = IF pc' = "trial" THEN verified \cup {"candidate"} ELSE verified
    /\ UNCHANGED <<barriers, layout, health, starts, recovery, alert, removed>>
Trial == Probe("trial", "fallback")
VerifyFallback ==
    /\ pc = "fallback"
    /\ op' = IF links.good = "none" THEN "seed" ELSE "activate"
    /\ pc' = IF Fallback \notin verified THEN "end"
             ELSE IF links.good = "none" THEN "create" ELSE "turn"
    /\ UNCHANGED <<barriers, links, prev, pending, status>>

\* The helper holds turn-update through retirement and judgment. These flags
\* remember the evidence at retirement, even after helper exit.
DrainTurns ==
    /\ pc = "turn" /\ fence' \in BOOLEAN
    /\ pc' = IF fence' THEN "collect" ELSE "end"
    /\ UNCHANGED <<auto, owners, idle, retired, layout, status>>
CollectOwners ==
    /\ pc = "collect" /\ owners' \in BOOLEAN
    /\ pc' = IF ~owners' THEN "end" ELSE IF auto THEN "ledger" ELSE "retire"
    /\ UNCHANGED <<auto, fence, idle, retired, layout, status>>
RecheckIdle ==
    /\ pc = "ledger" /\ idle' \in BOOLEAN
    /\ pc' = IF idle' THEN "retire" ELSE "end"
    /\ UNCHANGED <<auto, fence, owners, retired, layout, status>>
Retire ==
    /\ pc = "retire" /\ retired' = TRUE
    /\ pc' \in {"exit","rollback","end"}
    /\ UNCHANGED <<auto, fence, owners, idle, layout, status>>
WaitOld ==
    /\ pc = "exit" /\ pc' \in {"create","rollback","end"} /\ op' = "activate"
    /\ UNCHANGED <<barriers, links, prev, pending, status>>

\* Only one link can be mid-switch under the restore gate. Expose each rename.
CreateNext ==
    /\ pc = "create" /\ pending' = Goal
    /\ pc' = IF links[Key] = "none" THEN "publish" ELSE "park"
    /\ UNCHANGED <<barriers, links, op, prev, status>>
ParkLink ==
    /\ pc = "park" /\ pc' = "publish"
    /\ prev' = links[Key] /\ links' = [links EXCEPT ![Key] = "none"]
    /\ UNCHANGED <<barriers, op, pending, status>>
PublishLink ==
    /\ pc = "publish" /\ pc' = IF prev = "none" THEN "sync" ELSE "clean"
    /\ links' = [links EXCEPT ![Key] = pending] /\ pending' = "none"
    /\ UNCHANGED <<barriers, op, prev, status>>
RemovePrevious ==
    /\ pc = "clean" /\ pc' = "sync" /\ prev' = "none"
    /\ UNCHANGED <<barriers, links, op, pending, status>>
SyncLink ==
    Go("sync", CASE op = "seed" -> "turn"
                 [] op = "activate" -> "start"
                 [] op = "promote" -> "mark"
                 [] OTHER -> "boot")
Crash ==
    /\ pc \in {"park","publish","clean","sync"} /\ pc' = "crash"
    /\ UNCHANGED data
Reopen == Go("crash", "repair")
RecoverPrevious ==
    /\ pc = "repair" /\ pc' = "discard"
    /\ links' = IF links[Key] = "none" /\ prev # "none"
                THEN [links EXCEPT ![Key] = prev] ELSE links
    /\ prev' = "none"
    /\ UNCHANGED <<barriers, op, pending, status>>
DiscardNext ==
    /\ pc = "discard" /\ pc' = "restart" /\ pending' = "none"
    /\ UNCHANGED <<barriers, links, op, prev, status>>
StartupSelection ==
    /\ pc = "restart"
    /\ pc' = IF links.cur = "candidate" /\ links.good # links.cur
                 /\ starts < 3 THEN "record" ELSE "end"
    /\ op' = "detached"
    /\ UNCHANGED <<barriers, links, prev, pending, status>>

\* Within one ten-minute window. An independent restart follows a dead
\* helper. Normal supervisor admission stops on the third recorded start.
StartCandidate == \E dst \in {"record","rollback"} : Go("start", dst)
RecordStart ==
    /\ pc = "record" /\ starts' = starts + 1
    /\ recovery' = (starts' >= 3)
    /\ pc' = IF recovery' THEN "threshold"
             ELSE IF op = "activate" /\ alert = "none" THEN "judge" ELSE "restart"
    /\ UNCHANGED <<barriers, layout, verified, health, alert, removed>>
Threshold ==
    Go("threshold", IF op = "activate" /\ alert = "none" THEN "rollback" ELSE "recover")
Judge ==
    /\ pc = "judge" /\ health' \in {"healthy","unknown","unhealthy"}
    /\ pc' = CASE health' = "healthy" -> "create"
               [] health' = "unhealthy" -> "start"
               [] OTHER -> "rollback"
    /\ op' = IF pc' = "create" THEN "promote" ELSE op
    /\ UNCHANGED <<barriers, links, prev, pending, verified, starts, recovery, alert, removed>>
ClearStarts ==
    /\ pc = "mark" /\ starts' = 0 /\ pc' = "prune"
    /\ UNCHANGED <<barriers, layout, verified, health, recovery, alert, removed>>

\* Recovery has its own restore gate and waits for requester exit (748-771).
RecoveryHelper == Probe("recover", "wait")
WaitRequester == Probe("wait", "rollback")
Reverify == Go("rollback", IF links.good \in verified THEN "save" ELSE "end")
SaveAlert ==
    /\ pc = "save" /\ alert' \in {"pending","none"} /\ op' = "restore"
    /\ pc' = IF links.cur = "candidate" THEN "stop" ELSE "create"
    /\ UNCHANGED <<barriers, links, prev, pending, verified, health, starts, recovery, removed>>
StopFailed == \E dst \in {"create","finish"} : Go("stop", dst)
StartFallback == Go("boot", "finish")
FinishRollback ==
    /\ pc = "finish"
    /\ alert' \in (IF alert = "none" THEN {"none"}
                   ELSE IF links.cur = links.good THEN {"failed","restored"} ELSE {"failed"})
    /\ pc' = IF alert' = "restored" THEN "prune" ELSE "end"
    /\ UNCHANGED <<barriers, layout, verified, health, starts, recovery, removed>>

\* Sample one ordinary directory below the newest three, or an empty tail.
Prune ==
    /\ pc = "prune" /\ pc' = "end"
    /\ removed' \in ({"none","previous","old"} \ {links.cur, links.good})
    /\ UNCHANGED <<barriers, layout, verified, health, starts, recovery, alert>>
Done == pc = "end" /\ UNCHANGED vars

Next ==
    \/ CheckOwner
    \/ PublishHelper
    \/ ReleaseGate
    \/ SpawnHelper
    \/ AcquireGate
    \/ VerifyHandover
    \/ Trial
    \/ VerifyFallback
    \/ DrainTurns
    \/ CollectOwners
    \/ RecheckIdle
    \/ Retire
    \/ WaitOld
    \/ CreateNext
    \/ ParkLink
    \/ PublishLink
    \/ RemovePrevious
    \/ SyncLink
    \/ Crash
    \/ Reopen
    \/ RecoverPrevious
    \/ DiscardNext
    \/ StartupSelection
    \/ StartCandidate
    \/ RecordStart
    \/ Threshold
    \/ Judge
    \/ ClearStarts
    \/ RecoveryHelper
    \/ WaitRequester
    \/ Reverify
    \/ SaveAlert
    \/ StopFailed
    \/ StartFallback
    \/ FinishRollback
    \/ Prune
    \/ Done

Spec == Init /\ [][Next]_vars
====
