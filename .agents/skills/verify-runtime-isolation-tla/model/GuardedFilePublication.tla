-------------------- MODULE GuardedFilePublication --------------------
(*
 * Sync commit: 623923d6
 * HER staged writes and create-only races
 *)
EXTENDS Naturals

\* Writer 1 replaces. Writer 2 publishes new or moves an existing complete source.
VARIABLES api, pc, dst, seen, temp, private, overrun, moved, removed,
          links, acl, handle, applied
vars == <<api,pc,dst,seen,temp,private,overrun,moved,removed,links,acl,handle,applied>>
W == 1..2
End == {"ok","error","crash","uncertain"}
Phases == End \cup {"check","create","copy","sync","close","validate","before",
                     "target","move","flag","barrier","verify","inspect"}
Objects == {"none","old","one","two","empty"}
TypeOK ==
    /\ api \in {"linuxNew","winMove","unixMove","harden"}
    /\ pc \in [W -> Phases] /\ dst \in Objects /\ seen \in Objects \cup {"unread"}
    /\ temp \in {"original","substitute","public"}
    /\ private \in BOOLEAN /\ overrun \in BOOLEAN
    /\ moved \subseteq W /\ removed \subseteq W
    /\ links \in 0..2 /\ acl \in {"idle","stat","apply","ok","error"}
    /\ handle \in 0..1 /\ applied \in 0..1

WholePublication == {seen,dst} \subseteq {"unread","old","none","one","two"}
ExclusiveCreation == ~overrun
PrivateBeforeExposure ==
    /\ pc[1] \in {"check","create","error"} \/ private
    /\ 1 \in moved => temp # "public"
SameObject == (1 \in moved => temp = "original") /\ (applied # 0 => applied = handle)
UncertainCommitPreserved ==
    /\ moved \cap removed = {}
    /\ \A i \in moved : pc[i] \in {"flag","barrier","verify","uncertain","ok","crash"}

Init ==
    /\ api \in {"linuxNew","winMove","unixMove","harden"}
    /\ pc = IF api = "harden" THEN <<"error","error">>
            ELSE <<"check", IF api = "linuxNew" THEN "check" ELSE "inspect">>
    /\ dst \in {"none","old"} /\ seen = "unread"
    /\ temp = "original" /\ private = FALSE /\ overrun = FALSE
    /\ moved = {} /\ removed = {}
    /\ links = 1 /\ acl = IF api = "harden" THEN "stat" ELSE "idle"
    /\ handle = IF api = "harden" THEN 1 ELSE 0
    /\ applied = 0

Advance(i,p) ==
    /\ pc' = [pc EXCEPT ![i] = p]
    /\ UNCHANGED <<api,dst,seen,temp,private,overrun,moved,removed,links,acl,handle,applied>>
At(p,q) == \E i \in W : pc[i] = p /\ Advance(i,q)

\* guarded_file.rs:324-350 and guarded_fs.rs:112. Failure creates no file.
InspectLeaf == At("check","create")
CreateTemp ==
    \E i \in W :
        /\ pc[i] = "create"
        /\ pc' = [pc EXCEPT ![i] = "copy"]
        /\ private' = IF i = 1 THEN TRUE ELSE private
        /\ UNCHANGED <<api,dst,seen,temp,overrun,moved,removed,links,acl,handle,applied>>
RefuseCreate == At("create","error")
CopyBytes == At("copy","sync")
SyncTemp == At("sync","close")
CloseTemp == \E i \in W : pc[i] = "close" /\ Advance(i,IF i = 1 THEN "validate" ELSE "before")
Crash ==
    \E i \in W :
        /\ pc[i] \in {"copy","sync","close","move","flag","barrier","verify"}
        /\ Advance(i,"crash")

\* Another regular file can pass the type check at runtime.rs:1205.
Substitute ==
    /\ pc[1] \in {"validate","before","target","move"} /\ temp = "original"
    /\ temp' \in {"substitute","public"}
    /\ UNCHANGED <<api,pc,dst,seen,private,overrun,moved,removed,links,acl,handle,applied>>
ValidateTemp == At("validate","before")
Recheck == \E i \in W : pc[i] = "before" /\ Advance(i,IF i = 1 THEN "target" ELSE "move")
CheckTarget == At("target","move")
InspectDestination ==
    /\ pc[2] = "inspect"
    /\ Advance(2,IF dst = "none" THEN "move" ELSE "error")

\* runtime.rs:2272 allows replacement after a separate absence check.
MoveFile ==
    \E i \in W :
        /\ pc[i] = "move"
        /\ LET ok == i = 1 \/ api = "unixMove" \/ dst = "none"
               bytes == IF i = 2 THEN "two" ELSE IF temp = "original" THEN "one" ELSE "empty"
           IN /\ dst' = IF ok THEN bytes ELSE dst
              /\ overrun' = (ok /\ i = 2 /\ dst # "none") \/ overrun
              /\ moved' = IF ok THEN moved \cup {i} ELSE moved
              /\ pc' = [pc EXCEPT ![i] = IF ~ok THEN "error"
                           ELSE IF i = 2 /\ api # "linuxNew" THEN "ok" ELSE "flag"]
        /\ UNCHANGED <<api,seen,temp,private,removed,links,acl,handle,applied>>
MarkPublished == At("flag","barrier")
SyncParent ==
    \E i \in W :
        /\ pc[i] = "barrier"
        /\ Advance(i,IF i = 1 THEN "verify" ELSE "ok")
VerifyPath == At("verify","ok")
Uncertain ==
    \E i \in W :
        /\ pc[i] \in {"barrier","verify"}
        /\ pc' = [pc EXCEPT ![i] = "uncertain"]
        /\ UNCHANGED removed
        /\ UNCHANGED <<api,dst,seen,temp,private,overrun,moved,links,acl,handle,applied>>
DropUnpublished ==
    \E i \in W :
        /\ pc[i] \in {"sync","before","move"} /\ (i = 1 \/ api = "linuxNew")
        /\ pc' = [pc EXCEPT ![i] = "error"]
        /\ removed' = removed \cup {i}
        /\ UNCHANGED <<api,dst,seen,temp,private,overrun,moved,links,acl,handle,applied>>
ReadDestination ==
    /\ api # "harden" /\ seen = "unread" /\ seen' = dst
    /\ UNCHANGED <<api,pc,dst,temp,private,overrun,moved,removed,links,acl,handle,applied>>

\* Unix ensure_entry_private starting at the successful no-follow open.
LinkChange ==
    /\ acl \in {"stat","apply"} /\ links = 1 /\ links' \in {0,2}
    /\ UNCHANGED <<api,pc,dst,seen,temp,private,overrun,moved,removed,acl,handle,applied>>
StatHandle ==
    /\ acl = "stat" /\ acl' = IF links = 1 THEN "apply" ELSE "error"
    /\ UNCHANGED <<api,pc,dst,seen,temp,private,overrun,moved,removed,links,handle,applied>>
ApplyMode ==
    /\ acl = "apply" /\ acl' \in {"ok","error"}
    /\ applied' = IF acl' = "ok" THEN handle ELSE 0
    /\ UNCHANGED <<api,pc,dst,seen,temp,private,overrun,moved,removed,links,handle>>
Done ==
    /\ (\A i \in W : pc[i] \in End)
    /\ (IF api = "harden" THEN acl \in {"ok","error"} ELSE seen # "unread")
    /\ UNCHANGED vars

Next == InspectLeaf
     \/ CreateTemp
     \/ RefuseCreate
     \/ CopyBytes
     \/ SyncTemp
     \/ CloseTemp
     \/ Crash
     \/ Substitute
     \/ ValidateTemp
     \/ Recheck
     \/ CheckTarget
     \/ InspectDestination
     \/ MoveFile
     \/ MarkPublished
     \/ SyncParent
     \/ VerifyPath
     \/ Uncertain
     \/ DropUnpublished
     \/ ReadDestination
     \/ LinkChange
     \/ StatHandle
     \/ ApplyMode
     \/ Done

Spec == Init /\ [][Next]_vars
============================================================
