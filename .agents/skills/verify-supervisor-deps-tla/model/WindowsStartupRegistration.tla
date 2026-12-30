---- MODULE WindowsStartupRegistration ----
(*
 * Sync commit: 6e2795e2
 * scheduled_task.rs 782-852: install, remove and comparison are distinct calls.
 * A and B are accounts. The selected layout and the other layout share task and Run names.
 * desktop.rs 447-546: real HKCU path, excluding the fixture store.
*)
EXTENDS Naturals

VARIABLES phase, user, layout, task, run, principal, target, published, verifiedGui, verifiedCli, only, failed, launched, accepted, displaced, readback
vars == <<phase, user, layout, task, run, principal, target, published, verifiedGui, verifiedCli, only, failed, launched, accepted, displaced, readback>>

Users == {"A","B"}
Tasks == {"empty","same","alias","wrongUser","wrongTrigger","otherRoot","extraAction","wrongDelay"}

TypeOK ==
    /\ phase \in {"install","register","inspect","compare","remove","desktop","gui","cli","write","open","end"}
    /\ user \in Users
    /\ layout \in {"both","guiOnly","missing"}
    /\ task \in Tasks
    /\ run \in {"empty","other","ours"}
    /\ principal \in Users
    /\ target \in Users
    /\ published \in BOOLEAN
    /\ verifiedGui \in BOOLEAN
    /\ verifiedCli \in BOOLEAN
    /\ only \in BOOLEAN
    /\ failed \in BOOLEAN
    /\ launched \in BOOLEAN
    /\ accepted \in BOOLEAN
    /\ displaced \in BOOLEAN
    /\ readback \in Tasks

Init ==
    /\ phase \in {"install","inspect","remove","desktop"}
    /\ user \in Users
    /\ layout \in {"both","guiOnly","missing"}
    /\ task \in Tasks
    /\ run \in {"empty","other","ours"}
    /\ principal = "A"
    /\ target = "A"
    /\ published = FALSE
    /\ verifiedGui = FALSE
    /\ verifiedCli = FALSE
    /\ only = FALSE
    /\ failed = FALSE
    /\ launched = FALSE
    /\ accepted = FALSE
    /\ displaced = FALSE
    /\ readback = "empty"

Define ==
    /\ phase = "install"
    /\ principal' = user
    /\ phase' = "register"
    /\ UNCHANGED <<user, layout, task, run, target, published, verifiedGui, verifiedCli, only, failed, launched, accepted, displaced, readback>>

Install ==
    /\ phase = "register"
    /\ task' = "same"
    /\ published' = TRUE
    /\ displaced' = (task \in {"wrongUser","otherRoot"})
    /\ phase' = "inspect"
    /\ UNCHANGED <<user, layout, run, principal, target, verifiedGui, verifiedCli, only, failed, launched, accepted, readback>>

Compare ==
    /\ phase = "compare"
    /\ accepted' = (readback \in {"same","alias"})
    /\ phase' = "end"
    /\ UNCHANGED <<user, layout, task, run, principal, target, published, verifiedGui, verifiedCli, only, failed, launched, displaced, readback>>

Interrupted ==
    /\ phase = "inspect"
    /\ phase' = "end"
    /\ UNCHANGED <<user, layout, task, run, principal, target, published, verifiedGui, verifiedCli, only, failed, launched, accepted, displaced, readback>>

Remove ==
    /\ phase = "remove"
    /\ displaced' = (task \in {"otherRoot","wrongUser"})
    /\ task' = "empty"
    /\ phase' = "end"
    /\ UNCHANGED <<user, layout, run, principal, target, published, verifiedGui, verifiedCli, only, failed, launched, accepted, readback>>

Prepare ==
    /\ phase = "desktop"
    /\ only' \in BOOLEAN
    /\ phase' = "gui"
    /\ UNCHANGED <<user, layout, task, run, principal, target, published, verifiedGui, verifiedCli, failed, launched, accepted, displaced, readback>>

Gui ==
    /\ phase = "gui"
    /\ verifiedGui' = (layout # "missing")
    /\ failed' = (layout = "missing")
    /\ phase' = IF failed' THEN "end" ELSE "cli"
    /\ UNCHANGED <<user, layout, task, run, principal, target, published, verifiedCli, only, launched, accepted, displaced, readback>>

Cli ==
    /\ phase = "cli"
    /\ verifiedCli' = (layout = "both")
    /\ failed' = (layout # "both")
    /\ phase' = IF failed' THEN "end" ELSE "write"
    /\ UNCHANGED <<user, layout, task, run, principal, target, published, verifiedGui, only, launched, accepted, displaced, readback>>

WriteRun ==
    /\ phase = "write"
    /\ target' = user
    /\ displaced' = (run = "other")
    /\ run' = "ours"
    /\ published' = TRUE
    /\ phase' = IF only THEN "end" ELSE "open"
    /\ UNCHANGED <<user, layout, task, principal, verifiedGui, verifiedCli, only, failed, launched, accepted, readback>>

FailRun ==
    /\ phase = "write"
    /\ failed' = TRUE
    /\ phase' = "end"
    /\ UNCHANGED <<user, layout, task, run, principal, target, published, verifiedGui, verifiedCli, only, launched, accepted, displaced, readback>>

Open ==
    /\ phase = "open"
    /\ launched' = TRUE
    /\ phase' = "end"
    /\ UNCHANGED <<user, layout, task, run, principal, target, published, verifiedGui, verifiedCli, only, failed, accepted, displaced, readback>>

Readback ==
    /\ phase = "inspect"
    /\ readback' = task
    /\ phase' = "compare"
    /\ UNCHANGED <<user, layout, task, run, principal, target, published, verifiedGui, verifiedCli, only, failed, launched, accepted, displaced>>

RejectTask ==
    /\ phase = "register"
    /\ failed' = TRUE
    /\ phase' = "end"
    /\ UNCHANGED <<user, layout, task, run, principal, target, published, verifiedGui, verifiedCli, only, launched, accepted, displaced, readback>>

Done ==
    /\ phase = "end"
    /\ UNCHANGED vars

Next ==
    \/ Define
    \/ Install
    \/ Compare
    \/ Interrupted
    \/ Remove
    \/ Prepare
    \/ Gui
    \/ Cli
    \/ WriteRun
    \/ FailRun
    \/ Open
    \/ Readback
    \/ RejectTask
    \/ Done

Spec == Init /\ [][Next]_vars

CorrectAccount ==
    published => (IF verifiedCli THEN target = user ELSE principal = user)

InstalledImageOnly ==
    published => (layout = "both" /\ verifiedGui /\ verifiedCli)

ExactRegistration ==
    accepted => readback \in {"alias","same"}

FailedRegistrationStopsLaunch ==
    failed => (~launched /\ ~published)

ScopedRemoval ==
    ~displaced
====
