---- MODULE DependencyUpgradeRecovery ----
(*
 * Sync commit: 6e2795e2
 * dependency_upgrade.rs 837-1062. phase is the next call, journal is durable.
 * An ordinary pass can read old config before a CLI transaction takes launch_gate.
 * scripts/voice/install-voice-helper.ps1 is an independent package publisher.
*)
EXTENDS Naturals

VARIABLES phase, source, approved, prechecked, copied, verified, entry, bundled, installed, binary, backup, journal, previous, program, script, cwd, started, healthy, success, crash, pass, ordinary, helperCopied, protectedTree, reason, layoutOK, priorMoved, stagePrivate, listenerReady, survivorOK
vars == <<phase, source, approved, prechecked, copied, verified, entry, bundled, installed, binary, backup, journal, previous, program, script, cwd, started, healthy, success, crash, pass, ordinary, helperCopied, protectedTree, reason, layoutOK, priorMoved, stagePrivate, listenerReady, survivorOK>>

Versions == {"old","new"}
Journals == {"none","staging","retiring","pinning","starting","judging","candidate","restoring","restarting"}
Phases == {"select","begin","archive","digest","inspect","publish","retire","stop","copy","restrict",
           "pinning","pin","pending","starting","start","judging","health","success","failure",
           "undo","kill","restoring","reverse","restarting","resume","recover","reconcile",
           "binary","manifest","move","place","end","why","validate","stageAcl","prepare","ready","selectPass","racing","liveCheck"}
Active == journal # "none"

TypeOK ==
    /\ phase \in Phases
    /\ source \in {"feed","cli","voice"}
    /\ approved \in BOOLEAN
    /\ prechecked \in BOOLEAN
    /\ copied \in BOOLEAN
    /\ verified \in BOOLEAN
    /\ entry \in BOOLEAN
    /\ bundled \in BOOLEAN
    /\ installed \in BOOLEAN
    /\ binary \in Versions
    /\ backup \in BOOLEAN
    /\ journal \in Journals
    /\ previous \in BOOLEAN
    /\ program \in Versions
    /\ script \in Versions
    /\ cwd \in Versions
    /\ started \in BOOLEAN
    /\ healthy \in BOOLEAN
    /\ success \in BOOLEAN
    /\ crash \in BOOLEAN
    /\ pass \in {"none","old","new"}
    /\ ordinary \in BOOLEAN
    /\ helperCopied \in BOOLEAN
    /\ protectedTree \in BOOLEAN
    /\ reason \in BOOLEAN
    /\ layoutOK \in BOOLEAN
    /\ priorMoved \in BOOLEAN
    /\ stagePrivate \in BOOLEAN
    /\ listenerReady \in BOOLEAN
    /\ survivorOK \in BOOLEAN

Init ==
    /\ phase = "select"
    /\ source \in {"feed","cli","voice"}
    /\ approved = FALSE
    /\ prechecked = FALSE
    /\ copied = FALSE
    /\ verified = FALSE
    /\ entry = FALSE
    /\ bundled = FALSE
    /\ installed = FALSE
    /\ binary = "new"
    /\ backup = FALSE
    /\ journal = "none"
    /\ previous = FALSE
    /\ program = "old"
    /\ script = "old"
    /\ cwd = "old"
    /\ started = FALSE
    /\ healthy = FALSE
    /\ success = FALSE
    /\ crash = FALSE
    /\ pass = "none"
    /\ ordinary = FALSE
    /\ helperCopied = FALSE
    /\ protectedTree = FALSE
    /\ reason = FALSE
    /\ layoutOK = FALSE
    /\ priorMoved = FALSE
    /\ stagePrivate = FALSE
    /\ listenerReady = FALSE
    /\ survivorOK = FALSE

Snapshot ==
    /\ source = "cli" /\ phase = "select" /\ pass = "none"
    /\ pass' = "old"
    /\ UNCHANGED <<phase, source, approved, prechecked, copied, verified, entry, bundled, installed, binary, backup, journal, previous, program, script, cwd, started, healthy, success, crash, ordinary, helperCopied, protectedTree, reason, layoutOK, priorMoved, stagePrivate, listenerReady, survivorOK>>

Approve ==
    /\ phase = "select" /\ source = "feed"
    /\ approved' \in BOOLEAN
    /\ phase' = IF approved' THEN "begin" ELSE "end"
    /\ UNCHANGED <<source, prechecked, copied, verified, entry, bundled, installed, binary, backup, journal, previous, program, script, cwd, started, healthy, success, crash, pass, ordinary, helperCopied, protectedTree, reason, layoutOK, priorMoved, stagePrivate, listenerReady, survivorOK>>

Local ==
    /\ phase = "select" /\ source = "cli"
    /\ prechecked' \in BOOLEAN
    /\ phase' = IF prechecked' THEN "begin" ELSE "end"
    /\ UNCHANGED <<source, approved, copied, verified, entry, bundled, installed, binary, backup, journal, previous, program, script, cwd, started, healthy, success, crash, pass, ordinary, helperCopied, protectedTree, reason, layoutOK, priorMoved, stagePrivate, listenerReady, survivorOK>>

Begin ==
    /\ phase = "begin"
    /\ approved' = (approved \/ prechecked)
    /\ previous' = TRUE
    /\ journal' = "staging"
    /\ phase' = "validate"
    /\ UNCHANGED <<source, prechecked, copied, verified, entry, bundled, installed, binary, backup, program, script, cwd, started, healthy, success, crash, pass, ordinary, helperCopied, protectedTree, reason, layoutOK, priorMoved, stagePrivate, listenerReady, survivorOK>>

Voice ==
    /\ phase = "select" /\ source = "voice"
    /\ approved' = TRUE
    /\ binary' \in Versions
    /\ phase' = "binary"
    /\ UNCHANGED <<source, prechecked, copied, verified, entry, bundled, installed, backup, journal, previous, program, script, cwd, started, healthy, success, crash, pass, ordinary, helperCopied, protectedTree, reason, layoutOK, priorMoved, stagePrivate, listenerReady, survivorOK>>

CopyBinary ==
    /\ phase = "binary"
    /\ helperCopied' = TRUE
    /\ phase' = "archive"
    /\ UNCHANGED <<source, approved, prechecked, copied, verified, entry, bundled, installed, binary, backup, journal, previous, program, script, cwd, started, healthy, success, crash, pass, ordinary, protectedTree, reason, layoutOK, priorMoved, stagePrivate, listenerReady, survivorOK>>

Acquire ==
    /\ phase = "archive"
    /\ copied' = TRUE
    /\ phase' = "digest"
    /\ UNCHANGED <<source, approved, prechecked, verified, entry, bundled, installed, binary, backup, journal, previous, program, script, cwd, started, healthy, success, crash, pass, ordinary, helperCopied, protectedTree, reason, layoutOK, priorMoved, stagePrivate, listenerReady, survivorOK>>

Digest ==
    /\ phase = "digest" /\ copied
    /\ verified' \in BOOLEAN
    /\ phase' = IF verified' THEN "inspect" ELSE IF Active THEN "failure" ELSE "end"
    /\ UNCHANGED <<source, approved, prechecked, copied, entry, bundled, installed, binary, backup, journal, previous, program, script, cwd, started, healthy, success, crash, pass, ordinary, helperCopied, protectedTree, reason, layoutOK, priorMoved, stagePrivate, listenerReady, survivorOK>>

Inspect ==
    /\ phase = "inspect"
    /\ entry' \in BOOLEAN
    /\ bundled' \in IF source = "voice" THEN {FALSE} ELSE BOOLEAN
    /\ phase' = IF ~entry' THEN (IF Active THEN "failure" ELSE "end")
        ELSE IF Active THEN "stageAcl" ELSE "manifest"
    /\ UNCHANGED <<source, approved, prechecked, copied, verified, installed, binary, backup, journal, previous, program, script, cwd, started, healthy, success, crash, pass, ordinary, helperCopied, protectedTree, reason, layoutOK, priorMoved, stagePrivate, listenerReady, survivorOK>>

Manifest ==
    /\ phase = "manifest" /\ helperCopied
    /\ phase' = "move"
    /\ UNCHANGED <<source, approved, prechecked, copied, verified, entry, bundled, installed, binary, backup, journal, previous, program, script, cwd, started, healthy, success, crash, pass, ordinary, helperCopied, protectedTree, reason, layoutOK, priorMoved, stagePrivate, listenerReady, survivorOK>>

Move ==
    /\ phase = "move"
    /\ backup' = TRUE
    /\ priorMoved' = TRUE
    /\ phase' = "place"
    /\ UNCHANGED <<source, approved, prechecked, copied, verified, entry, bundled, installed, binary, journal, previous, program, script, cwd, started, healthy, success, crash, pass, ordinary, helperCopied, protectedTree, reason, layoutOK, stagePrivate, listenerReady, survivorOK>>

Place ==
    /\ phase = "place"
    /\ priorMoved' = FALSE
    /\ installed' = TRUE
    /\ phase' = "end"
    /\ UNCHANGED <<source, approved, prechecked, copied, verified, entry, bundled, binary, backup, journal, previous, program, script, cwd, started, healthy, success, crash, pass, ordinary, helperCopied, protectedTree, reason, layoutOK, stagePrivate, listenerReady, survivorOK>>

Publish ==
    /\ phase = "publish"
    /\ installed' = TRUE
    /\ phase' = "prepare"
    /\ UNCHANGED <<source, approved, prechecked, copied, verified, entry, bundled, binary, backup, journal, previous, program, script, cwd, started, healthy, success, crash, pass, ordinary, helperCopied, protectedTree, reason, layoutOK, priorMoved, stagePrivate, listenerReady, survivorOK>>

Retiring ==
    /\ phase = "retire"
    /\ journal' = "retiring"
    /\ phase' = "stop"
    /\ UNCHANGED <<source, approved, prechecked, copied, verified, entry, bundled, installed, binary, backup, previous, program, script, cwd, started, healthy, success, crash, pass, ordinary, helperCopied, protectedTree, reason, layoutOK, priorMoved, stagePrivate, listenerReady, survivorOK>>

Stop ==
    /\ phase = "stop"
    /\ phase' = "copy"
    /\ UNCHANGED <<source, approved, prechecked, copied, verified, entry, bundled, installed, binary, backup, journal, previous, program, script, cwd, started, healthy, success, crash, pass, ordinary, helperCopied, protectedTree, reason, layoutOK, priorMoved, stagePrivate, listenerReady, survivorOK>>

Copy ==
    /\ phase = "copy"
    /\ phase' = "restrict"
    /\ UNCHANGED <<source, approved, prechecked, copied, verified, entry, bundled, installed, binary, backup, journal, previous, program, script, cwd, started, healthy, success, crash, pass, ordinary, helperCopied, protectedTree, reason, layoutOK, priorMoved, stagePrivate, listenerReady, survivorOK>>

Restrict ==
    /\ phase = "restrict"
    /\ protectedTree' \in BOOLEAN
    /\ phase' = IF protectedTree' THEN "pinning" ELSE "why"
    /\ UNCHANGED <<source, approved, prechecked, copied, verified, entry, bundled, installed, binary, backup, journal, previous, program, script, cwd, started, healthy, success, crash, pass, ordinary, helperCopied, reason, layoutOK, priorMoved, stagePrivate, listenerReady, survivorOK>>

Pinning ==
    /\ phase = "pinning"
    /\ journal' = "pinning"
    /\ phase' = "pin"
    /\ UNCHANGED <<source, approved, prechecked, copied, verified, entry, bundled, installed, binary, backup, previous, program, script, cwd, started, healthy, success, crash, pass, ordinary, helperCopied, protectedTree, reason, layoutOK, priorMoved, stagePrivate, listenerReady, survivorOK>>

Pin ==
    /\ phase = "pin"
    /\ program' = IF bundled THEN "new" ELSE program
    /\ script' = "new"
    /\ cwd' = "new"
    /\ phase' = "pending"
    /\ UNCHANGED <<source, approved, prechecked, copied, verified, entry, bundled, installed, binary, backup, journal, previous, started, healthy, success, crash, pass, ordinary, helperCopied, protectedTree, reason, layoutOK, priorMoved, stagePrivate, listenerReady, survivorOK>>

Pending ==
    /\ phase = "pending"
    /\ phase' = "starting"
    /\ UNCHANGED <<source, approved, prechecked, copied, verified, entry, bundled, installed, binary, backup, journal, previous, program, script, cwd, started, healthy, success, crash, pass, ordinary, helperCopied, protectedTree, reason, layoutOK, priorMoved, stagePrivate, listenerReady, survivorOK>>

Starting ==
    /\ phase = "starting"
    /\ journal' = "starting"
    /\ phase' = "start"
    /\ UNCHANGED <<source, approved, prechecked, copied, verified, entry, bundled, installed, binary, backup, previous, program, script, cwd, started, healthy, success, crash, pass, ordinary, helperCopied, protectedTree, reason, layoutOK, priorMoved, stagePrivate, listenerReady, survivorOK>>

Start ==
    /\ phase = "start"
    /\ started' \in BOOLEAN
    /\ phase' = IF started' THEN "judging" ELSE "why"
    /\ UNCHANGED <<source, approved, prechecked, copied, verified, entry, bundled, installed, binary, backup, journal, previous, program, script, cwd, healthy, success, crash, pass, ordinary, helperCopied, protectedTree, reason, layoutOK, priorMoved, stagePrivate, listenerReady, survivorOK>>

Judging ==
    /\ phase = "judging"
    /\ journal' = "judging"
    /\ phase' = "ready"
    /\ UNCHANGED <<source, approved, prechecked, copied, verified, entry, bundled, installed, binary, backup, previous, program, script, cwd, started, healthy, success, crash, pass, ordinary, helperCopied, protectedTree, reason, layoutOK, priorMoved, stagePrivate, listenerReady, survivorOK>>

Health ==
    /\ phase = "health"
    /\ healthy' \in BOOLEAN
    /\ phase' = IF healthy' THEN "success" ELSE "why"
    /\ UNCHANGED <<source, approved, prechecked, copied, verified, entry, bundled, installed, binary, backup, journal, previous, program, script, cwd, started, success, crash, pass, ordinary, helperCopied, protectedTree, reason, layoutOK, priorMoved, stagePrivate, listenerReady, survivorOK>>

Undo ==
    /\ phase = "undo"
    /\ journal' = "candidate"
    /\ phase' = IF cwd = "new" THEN "kill" ELSE "restoring"
    /\ UNCHANGED <<source, approved, prechecked, copied, verified, entry, bundled, installed, binary, backup, previous, program, script, cwd, started, healthy, success, crash, pass, ordinary, helperCopied, protectedTree, reason, layoutOK, priorMoved, stagePrivate, listenerReady, survivorOK>>

Kill ==
    /\ phase = "kill"
    /\ started' = FALSE
    /\ phase' = "restoring"
    /\ UNCHANGED <<source, approved, prechecked, copied, verified, entry, bundled, installed, binary, backup, journal, previous, program, script, cwd, healthy, success, crash, pass, ordinary, helperCopied, protectedTree, reason, layoutOK, priorMoved, stagePrivate, listenerReady, survivorOK>>

Restoring ==
    /\ phase = "restoring"
    /\ journal' = "restoring"
    /\ phase' = "reverse"
    /\ UNCHANGED <<source, approved, prechecked, copied, verified, entry, bundled, installed, binary, backup, previous, program, script, cwd, started, healthy, success, crash, pass, ordinary, helperCopied, protectedTree, reason, layoutOK, priorMoved, stagePrivate, listenerReady, survivorOK>>

Reverse ==
    /\ phase = "reverse"
    /\ program' = "old"
    /\ script' = "old"
    /\ cwd' = "old"
    /\ phase' = "restarting"
    /\ UNCHANGED <<source, approved, prechecked, copied, verified, entry, bundled, installed, binary, backup, journal, previous, started, healthy, success, crash, pass, ordinary, helperCopied, protectedTree, reason, layoutOK, priorMoved, stagePrivate, listenerReady, survivorOK>>

Restarting ==
    /\ phase = "restarting"
    /\ journal' = "restarting"
    /\ phase' = "resume"
    /\ UNCHANGED <<source, approved, prechecked, copied, verified, entry, bundled, installed, binary, backup, previous, program, script, cwd, started, healthy, success, crash, pass, ordinary, helperCopied, protectedTree, reason, layoutOK, priorMoved, stagePrivate, listenerReady, survivorOK>>

Resume ==
    /\ phase = "resume"
    /\ phase' \in {"failure","reconcile"}
    /\ UNCHANGED <<source, approved, prechecked, copied, verified, entry, bundled, installed, binary, backup, journal, previous, program, script, cwd, started, healthy, success, crash, pass, ordinary, helperCopied, protectedTree, reason, layoutOK, priorMoved, stagePrivate, listenerReady, survivorOK>>

Finish ==
    /\ phase \in {"success","failure"}
    /\ success' = (phase = "success")
    /\ journal' = "none"
    /\ previous' = FALSE
    /\ phase' = "reconcile"
    /\ UNCHANGED <<source, approved, prechecked, copied, verified, entry, bundled, installed, binary, backup, program, script, cwd, started, healthy, crash, pass, ordinary, helperCopied, protectedTree, reason, layoutOK, priorMoved, stagePrivate, listenerReady, survivorOK>>

Crash ==
    /\ ~crash /\ phase # "end" /\ phase # "reconcile" /\ (Active \/ (source = "voice" /\ approved))
    /\ crash' = TRUE
    /\ healthy' = FALSE
    /\ listenerReady' = FALSE
    /\ phase' = IF Active THEN "recover" ELSE "end"
    /\ UNCHANGED <<source, approved, prechecked, copied, verified, entry, bundled, installed, binary, backup, journal, previous, program, script, cwd, started, success, pass, ordinary, helperCopied, protectedTree, reason, layoutOK, priorMoved, stagePrivate, survivorOK>>

Recover ==
    /\ phase = "recover"
    /\ phase' = CASE journal = "staging" -> "failure"
                  [] journal = "restoring" -> "reverse"
                  [] journal = "restarting" -> "resume"
                  [] reason /\ journal \notin {"staging","restoring","restarting"} -> "undo"
                  [] ~reason /\ journal \in {"starting","judging"} -> "liveCheck"
                  [] OTHER -> "why"
    /\ UNCHANGED <<source, approved, prechecked, copied, verified, entry, bundled, installed, binary, backup, journal, previous, program, script, cwd, started, healthy, success, crash, pass, ordinary, helperCopied, protectedTree, reason, layoutOK, priorMoved, stagePrivate, listenerReady, survivorOK>>

Race ==
    /\ phase = "recover" /\ pass = "old" /\ cwd = "new" /\ ~started
    /\ phase' = "racing"
    /\ UNCHANGED <<source, approved, prechecked, copied, verified, entry, bundled, installed, binary, backup, journal, previous, program, script, cwd, started, healthy, success, crash, pass, ordinary, helperCopied, protectedTree, reason, layoutOK, priorMoved, stagePrivate, listenerReady, survivorOK>>

Reconcile ==
    /\ phase = "reconcile"
    /\ pass' = IF pass = "none" THEN cwd ELSE pass
    /\ phase' = "selectPass"
    /\ UNCHANGED <<source, approved, prechecked, copied, verified, entry, bundled, installed, binary, backup, journal, previous, program, script, cwd, started, healthy, success, crash, ordinary, helperCopied, protectedTree, reason, layoutOK, priorMoved, stagePrivate, listenerReady, survivorOK>>

Validate ==
    /\ phase = "validate"
    /\ phase' \in {"archive","failure"}
    /\ UNCHANGED <<source, approved, prechecked, copied, verified, entry, bundled, installed, binary, backup, journal, previous, program, script, cwd, started, healthy, success, crash, pass, ordinary, helperCopied, protectedTree, reason, layoutOK, priorMoved, stagePrivate, listenerReady, survivorOK>>

StageAcl ==
    /\ phase = "stageAcl"
    /\ stagePrivate' \in BOOLEAN
    /\ phase' = IF stagePrivate' THEN "publish" ELSE "failure"
    /\ UNCHANGED <<source, approved, prechecked, copied, verified, entry, bundled, installed, binary, backup, journal, previous, program, script, cwd, started, healthy, success, crash, pass, ordinary, helperCopied, protectedTree, reason, layoutOK, priorMoved, listenerReady, survivorOK>>

Prepare ==
    /\ phase = "prepare"
    /\ layoutOK' \in BOOLEAN
    /\ phase' = IF layoutOK' THEN "retire" ELSE "failure"
    /\ UNCHANGED <<source, approved, prechecked, copied, verified, entry, bundled, installed, binary, backup, journal, previous, program, script, cwd, started, healthy, success, crash, pass, ordinary, helperCopied, protectedTree, reason, priorMoved, stagePrivate, listenerReady, survivorOK>>

RecordReason ==
    /\ phase = "why"
    /\ reason' = TRUE
    /\ phase' = "undo"
    /\ UNCHANGED <<source, approved, prechecked, copied, verified, entry, bundled, installed, binary, backup, journal, previous, program, script, cwd, started, healthy, success, crash, pass, ordinary, helperCopied, protectedTree, layoutOK, priorMoved, stagePrivate, listenerReady, survivorOK>>

Survivor ==
    /\ phase = "liveCheck"
    /\ survivorOK' \in IF started THEN BOOLEAN ELSE {FALSE}
    /\ phase' = IF survivorOK' THEN "ready" ELSE "why"
    /\ UNCHANGED <<source, approved, prechecked, copied, verified, entry, bundled, installed, binary, backup, journal, previous, program, script, cwd, started, healthy, success, crash, pass, ordinary, helperCopied, protectedTree, reason, layoutOK, priorMoved, stagePrivate, listenerReady>>

Ready ==
    /\ phase = "ready"
    /\ listenerReady' \in BOOLEAN
    /\ phase' = IF listenerReady' THEN "health" ELSE "why"
    /\ UNCHANGED <<source, approved, prechecked, copied, verified, entry, bundled, installed, binary, backup, journal, previous, program, script, cwd, started, healthy, success, crash, pass, ordinary, helperCopied, protectedTree, reason, layoutOK, priorMoved, stagePrivate, survivorOK>>

SelectPass ==
    /\ phase = "selectPass"
    /\ phase' = IF Active \/ started THEN "end" ELSE "racing"
    /\ UNCHANGED <<source, approved, prechecked, copied, verified, entry, bundled, installed, binary, backup, journal, previous, program, script, cwd, started, healthy, success, crash, pass, ordinary, helperCopied, protectedTree, reason, layoutOK, priorMoved, stagePrivate, listenerReady, survivorOK>>

Ordinary ==
    /\ phase = "racing"
    /\ ordinary' = TRUE
    /\ phase' = "end"
    /\ UNCHANGED <<source, approved, prechecked, copied, verified, entry, bundled, installed, binary, backup, journal, previous, program, script, cwd, started, healthy, success, crash, pass, helperCopied, protectedTree, reason, layoutOK, priorMoved, stagePrivate, listenerReady, survivorOK>>

Done ==
    /\ phase = "end"
    /\ UNCHANGED vars

Next ==
    \/ Snapshot
    \/ Approve
    \/ Local
    \/ Begin
    \/ Voice
    \/ CopyBinary
    \/ Acquire
    \/ Digest
    \/ Inspect
    \/ Manifest
    \/ Move
    \/ Place
    \/ Publish
    \/ Retiring
    \/ Stop
    \/ Copy
    \/ Restrict
    \/ Pinning
    \/ Pin
    \/ Pending
    \/ Starting
    \/ Start
    \/ Judging
    \/ Health
    \/ Undo
    \/ Kill
    \/ Restoring
    \/ Reverse
    \/ Restarting
    \/ Resume
    \/ Finish
    \/ Crash
    \/ Recover
    \/ Race
    \/ Reconcile
    \/ Validate
    \/ StageAcl
    \/ Prepare
    \/ RecordReason
    \/ Survivor
    \/ Ready
    \/ SelectPass
    \/ Ordinary
    \/ Done

Spec == Init /\ [][Next]_vars

ApprovedCandidateOnly ==
    installed => (approved /\ verified /\ entry /\ binary = "new"
                  /\ (IF source = "voice" THEN helperCopied ELSE stagePrivate))

OldPinRecoverable ==
    (Active => previous) /\ (source = "voice" /\ priorMoved => backup)

NoMixedPaths ==
    program = script /\ script = cwd

HealthBeforeCompletion ==
    success => (started /\ listenerReady /\ healthy /\ cwd = "new"
                /\ layoutOK /\ protectedTree /\ (crash => survivorOK))

RecoveryBeforeReconciliation ==
    ordinary => (~Active /\ pass = cwd)
====
