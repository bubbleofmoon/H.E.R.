-------------------- MODULE ProcessTreeContainment --------------------
(*
 * Sync commit: 623923d6
 * HER job and process group cleanup
 *)
EXTENDS Naturals

\* One synchronous parent drives phase. A terminating process may still
\* be live until its exit event. Unix group reuse requires a reaped leader.
VARIABLES os, phase, root, child, bound, ran, inherit, leaked, reaped,
          reused, collateral, pinned, timed, evidence, fallback
vars == <<os,phase,root,child,bound,ran,inherit,leaked,reaped,
          reused,collateral,pinned,timed,evidence,fallback>>
Win == os = "windows"
End == {"failed","complete","noSpawn"}
Running == phase \notin End
Alive == child \in {"member","separate","draining"}
Signaled == ~pinned \/ child = "gone"
Empty == ~root /\ child # "member" /\ ~reused
TypeOK ==
    /\ os \in {"windows","unix"}
    /\ phase \in End \cup {"stdio","spawn","attach","resume","work","clean",
           "unassigned","direct","handles","terminate","waitJob","waitRoot","unixKill","unixRoot",
           "group","close","force","killRoot","retryRoot","report"}
    /\ child \in {"none","member","separate","draining","gone"}
    /\ {root,bound,ran,inherit,leaked,reaped,reused,collateral,pinned,timed,
         evidence,fallback} \subseteq BOOLEAN
ContainedBeforeExecution == ran => bound
RootExitInsufficient == phase = "complete" => reaped /\ ~root /\ ~Alive
VerifiedReaping == ~collateral
TimeoutIsNotSuccess == phase = "complete" => evidence /\ (~timed \/ fallback)
NoInheritedControlHandles == ~leaked

Init ==
    /\ os \in {"windows","unix"} /\ phase = IF Win THEN "stdio" ELSE "spawn"
    /\ root = FALSE /\ child = "none" /\ bound = FALSE /\ ran = FALSE
    /\ inherit = FALSE /\ leaked = FALSE /\ reaped = FALSE
    /\ reused = FALSE /\ collateral = FALSE /\ pinned = FALSE
    /\ timed = FALSE /\ evidence = FALSE /\ fallback = FALSE

Advance(p) ==
    /\ phase' = p
    /\ UNCHANGED <<os,root,child,bound,ran,inherit,leaked,reaped,
                   reused,collateral,pinned,timed,evidence,fallback>>
\* One incoming inheritable pipe. Clearing its flag is best effort.
ClearStdio ==
    /\ phase = "stdio" /\ inherit' \in BOOLEAN /\ phase' = "spawn"
    /\ UNCHANGED <<os,root,child,bound,ran,leaked,reaped,reused,collateral,pinned,timed,evidence,fallback>>
SpawnFailure == phase = "spawn" /\ Advance("noSpawn")
Spawn ==
    /\ phase = "spawn" /\ root' = TRUE /\ leaked' = inherit
    /\ bound' = ~Win /\ ran' = ~Win
    /\ phase' = IF Win THEN "attach" ELSE "work"
    /\ UNCHANGED <<os,child,inherit,reaped,reused,collateral,pinned,timed,evidence,fallback>>
Attach ==
    /\ phase = "attach" /\ bound' = TRUE /\ phase' = "resume"
    /\ UNCHANGED <<os,root,child,ran,inherit,leaked,reaped,reused,collateral,pinned,timed,evidence,fallback>>
Resume ==
    /\ phase = "resume" /\ ran' = TRUE /\ phase' = "work"
    /\ UNCHANGED <<os,root,child,bound,inherit,leaked,reaped,reused,collateral,pinned,timed,evidence,fallback>>
SetupFailure == phase \in {"attach","resume"} /\ Advance("clean")
Fork ==
    /\ phase \in {"work","clean","handles","terminate","unixKill"}
    /\ ran /\ root /\ child = "none" /\ child' = "member"
    /\ UNCHANGED <<os,phase,root,bound,ran,inherit,leaked,reaped,reused,collateral,pinned,timed,evidence,fallback>>
LeaveGroup ==
    /\ ~Win /\ child = "member" /\ phase \in {"work","clean","unixKill"}
    /\ child' = "separate"
    /\ UNCHANGED <<os,phase,root,bound,ran,inherit,leaked,reaped,reused,collateral,pinned,timed,evidence,fallback>>
RootExit ==
    /\ Running /\ root /\ phase \notin {"attach","resume"}
    /\ root' = FALSE
    /\ UNCHANGED <<os,phase,child,bound,ran,inherit,leaked,reaped,reused,collateral,pinned,timed,evidence,fallback>>
ChildExit ==
    /\ Running /\ Alive /\ child' = "gone"
    /\ UNCHANGED <<os,phase,root,bound,ran,inherit,leaked,reaped,reused,collateral,pinned,timed,evidence,fallback>>
ObserveRoot ==
    /\ phase \in {"work","clean"} /\ ~root /\ ~reaped /\ reaped' = TRUE
    /\ UNCHANGED <<os,phase,root,child,bound,ran,inherit,leaked,reused,collateral,pinned,timed,evidence,fallback>>
BeginCleanup == phase = "work" /\ Advance("clean")
SelectCleanup ==
    /\ phase = "clean"
    /\ Advance(IF ~Win THEN "unixKill" ELSE IF bound THEN "handles" ELSE "unassigned")
Unassigned == phase = "unassigned" /\ Advance(IF root THEN "killRoot" ELSE "waitRoot")

\* Windows job termination and both witnesses at process_tree.rs:557-565.
PinMembers ==
    /\ phase = "handles" /\ pinned' = (child = "member") /\ phase' = "terminate"
    /\ UNCHANGED <<os,root,child,bound,ran,inherit,leaked,reaped,reused,collateral,timed,evidence,fallback>>
JobStop == phase = "terminate" /\ Advance("waitJob")
\* Accounting can reach zero before a pinned child signals.
DrainAccounting ==
    /\ Win /\ child = "member" /\ phase = "waitJob"
    /\ child' = "draining"
    /\ UNCHANGED <<os,phase,root,bound,ran,inherit,leaked,reaped,reused,collateral,pinned,timed,evidence,fallback>>
JobEmpty ==
    /\ phase = "waitJob" /\ Empty /\ Signaled
    /\ evidence' = TRUE /\ phase' = "waitRoot"
    /\ UNCHANGED <<os,root,child,bound,ran,inherit,leaked,reaped,reused,collateral,pinned,timed,fallback>>
KillRoot == phase = "killRoot" /\ Advance(IF fallback THEN "retryRoot" ELSE "waitRoot")
ReapWindows ==
    /\ phase \in {"waitRoot","force","retryRoot"} /\ ~root
    /\ reaped' = TRUE /\ evidence' = (evidence \/ ~bound)
    /\ phase' = "report"
    /\ UNCHANGED <<os,root,child,bound,ran,inherit,leaked,reused,collateral,pinned,timed,fallback>>
JobError == phase \in {"handles","terminate","waitJob","waitRoot"} /\ Advance("close")
CloseJob ==
    /\ phase = "close" /\ fallback' = TRUE /\ phase' = "force"
    /\ UNCHANGED <<os,root,child,bound,ran,inherit,leaked,reaped,reused,collateral,pinned,timed,evidence>>
ForceRoot == phase = "force" /\ root /\ Advance("killRoot")

\* Unix retains a numeric PGID across root reaping and the fallback.
ReuseGroup ==
    /\ ~Win /\ reaped /\ Empty /\ phase \in {"work","clean","unixKill","group"}
    /\ reused' = TRUE
    /\ UNCHANGED <<os,phase,root,child,bound,ran,inherit,leaked,reaped,collateral,pinned,timed,evidence,fallback>>
SignalGroup ==
    /\ phase = "unixKill" /\ collateral' = (collateral \/ reused)
    /\ phase' = IF reaped THEN "unixRoot" ELSE "direct"
    /\ UNCHANGED <<os,root,child,bound,ran,inherit,leaked,reaped,reused,pinned,timed,evidence,fallback>>
DirectKill == phase = "direct" /\ Advance("unixRoot")
ReapUnix ==
    /\ phase = "unixRoot" /\ ~root /\ reaped' = TRUE /\ phase' = "group"
    /\ UNCHANGED <<os,root,child,bound,ran,inherit,leaked,reused,collateral,pinned,timed,evidence,fallback>>
GroupEmpty ==
    /\ phase = "group" /\ Empty /\ evidence' = TRUE /\ phase' = "report"
    /\ UNCHANGED <<os,root,child,bound,ran,inherit,leaked,reaped,reused,collateral,pinned,timed,fallback>>
Expire ==
    /\ ((phase = "waitJob" /\ ~(Empty /\ Signaled)) \/ (phase = "waitRoot" /\ root)
        \/ (phase = "retryRoot" /\ root) \/ (phase = "unixRoot" /\ root)
        \/ (phase = "group" /\ ~Empty))
    /\ timed' = TRUE
    /\ phase' = IF fallback THEN "failed" ELSE IF Win THEN "close" ELSE "unixKill"
    /\ fallback' = (fallback \/ ~Win)
    /\ UNCHANGED <<os,root,child,bound,ran,inherit,leaked,reaped,reused,collateral,pinned,evidence>>
Report == phase = "report" /\ Advance("complete")
Done == phase \in End /\ UNCHANGED vars

Next == ClearStdio
     \/ SpawnFailure
     \/ Spawn
     \/ Attach
     \/ Resume
     \/ SetupFailure
     \/ Fork
     \/ LeaveGroup
     \/ RootExit
     \/ ChildExit
     \/ ObserveRoot
     \/ BeginCleanup
     \/ SelectCleanup
     \/ PinMembers
     \/ JobStop
     \/ JobEmpty
     \/ KillRoot
     \/ ReapWindows
     \/ JobError
     \/ CloseJob
     \/ ForceRoot
     \/ ReuseGroup
     \/ SignalGroup
     \/ ReapUnix
     \/ GroupEmpty
     \/ Expire
     \/ Report
     \/ Unassigned
     \/ DrainAccounting
     \/ DirectKill
     \/ Done

Spec == Init /\ [][Next]_vars
============================================================
