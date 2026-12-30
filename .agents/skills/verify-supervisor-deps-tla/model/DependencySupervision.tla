---- MODULE DependencySupervision ----
(*
 * Sync commit: 6e2795e2
 * supervisor_dependencies.rs 830-952, 1157-1229, 1335-1437.
 * One pass under launch_gate. A prior refusal interval is at the hang threshold.
 * Instance 2 may replace 1. A skipped candidate is a non-listening namesake.
 * owed records the delay even if a crash destroys its unpublished deadline.
*)
EXTENDS Naturals

VARIABLES phase, kind, acl, changed, owner, history, failures, listener, sample, check, killed, scan, launched, owed, saved, delay, reboot
vars == <<phase, kind, acl, changed, owner, history, failures, listener, sample, check, killed, scan, launched, owed, saved, delay, reboot>>

Listeners == {"empty","first","second","foreign"}
Samples == {"none","ready","noReadyField","timeout","refused","http","unknown"}
Checks == {"none","refused","listening","unknown","replaced","foreign"}

TypeOK ==
    /\ phase \in {"prepare","backoff","holder","probe","refusal","stop","ensure","scan","gate","spawn","failed","save","restore","gone","end"}
    /\ kind \in {"relay","voice"}
    /\ acl \in BOOLEAN
    /\ changed \in {"none","config","desired"}
    /\ owner \in 0..2
    /\ history \in 0..2
    /\ failures \in 0..3
    /\ listener \in Listeners
    /\ sample \in Samples
    /\ check \in Checks
    /\ killed \in BOOLEAN
    /\ scan \in {"none","clear","skipped","found","error"}
    /\ launched \in BOOLEAN
    /\ owed \in BOOLEAN
    /\ saved \in BOOLEAN
    /\ delay \in BOOLEAN
    /\ reboot \in BOOLEAN

Init ==
    /\ phase = "prepare"
    /\ kind \in {"relay","voice"}
    /\ acl = FALSE
    /\ changed = "none"
    /\ owner \in 0..1
    /\ history = owner
    /\ failures = IF owner = 1 THEN 2 ELSE 0
    /\ listener = "empty"
    /\ sample = "none"
    /\ check = "none"
    /\ killed = FALSE
    /\ scan = "none"
    /\ launched = FALSE
    /\ owed = FALSE
    /\ saved = FALSE
    /\ delay = FALSE
    /\ reboot = FALSE

Prepare ==
    /\ phase = "prepare"
    /\ acl' \in IF kind = "relay" THEN BOOLEAN ELSE {FALSE}
    /\ phase' = IF kind = "voice" \/ acl' THEN "backoff" ELSE "end"
    /\ UNCHANGED <<kind, changed, owner, history, failures, listener, sample, check, killed, scan, launched, owed, saved, delay, reboot>>

Backoff ==
    /\ phase = "backoff"
    /\ phase' = IF delay THEN "end" ELSE IF reboot /\ owner = 1 THEN "gone" ELSE "holder"
    /\ UNCHANGED <<kind, acl, changed, owner, history, failures, listener, sample, check, killed, scan, launched, owed, saved, delay, reboot>>

Change ==
    /\ phase \in {"holder","scan","probe","stop","gate"} /\ changed = "none" /\ ~reboot
    /\ changed' \in {"config","desired"}
    /\ UNCHANGED <<phase, kind, acl, owner, history, failures, listener, sample, check, killed, scan, launched, owed, saved, delay, reboot>>

Holder ==
    /\ phase = "holder"
    /\ listener' \in Listeners
    /\ owner' = CASE listener' = "second" -> 2 [] listener' = "first" -> 1 [] OTHER -> owner
    /\ failures' = IF owner' # owner THEN 0 ELSE failures
    /\ history' = IF owner' # owner THEN 0 ELSE history
    /\ phase' = IF changed = "desired" \/ listener' = "foreign" THEN "end" ELSE IF owner' = 0 THEN "ensure" ELSE "probe"
    /\ UNCHANGED <<kind, acl, changed, sample, check, killed, scan, launched, owed, saved, delay, reboot>>

Probe ==
    /\ phase = "probe"
    /\ sample' \in IF kind = "voice" THEN Samples \ {"none"} ELSE Samples \ {"none","noReadyField"}
    /\ failures' = IF sample' \in {"ready","noReadyField"} THEN 0 ELSE IF sample' = "http" THEN failures + 1 ELSE failures
    /\ phase' = IF sample' \in {"ready","noReadyField","unknown"} THEN "end"
        ELSE IF sample' = "http" /\ failures' = 3 /\ kind = "relay" THEN "refusal"
        ELSE IF history = 0 THEN "end" ELSE "stop"
    /\ UNCHANGED <<kind, acl, changed, owner, history, listener, check, killed, scan, launched, owed, saved, delay, reboot>>

Stop ==
    /\ phase = "stop"
    /\ check' \in Checks \ {"none"}
    /\ killed' = (changed # "desired" /\ check' = "refused")
    /\ phase' = IF killed' THEN "failed" ELSE "end"
    /\ UNCHANGED <<kind, acl, changed, owner, history, failures, listener, sample, scan, launched, owed, saved, delay, reboot>>

Scan ==
    /\ phase = "scan"
    /\ scan' \in {"clear","skipped","found","error"}
    /\ phase' = IF scan' \in {"clear","skipped"} THEN "gate" ELSE "end"
    /\ UNCHANGED <<kind, acl, changed, owner, history, failures, listener, sample, check, killed, launched, owed, saved, delay, reboot>>

Gate ==
    /\ phase = "gate"
    /\ listener' \in Listeners
    /\ phase' = IF changed # "desired" /\ listener' = "empty" THEN "spawn" ELSE "end"
    /\ UNCHANGED <<kind, acl, changed, owner, history, failures, sample, check, killed, scan, launched, owed, saved, delay, reboot>>

Spawn ==
    /\ phase = "spawn"
    /\ launched' \in BOOLEAN
    /\ phase' = IF launched' THEN "end" ELSE "failed"
    /\ UNCHANGED <<kind, acl, changed, owner, history, failures, listener, sample, check, killed, scan, owed, saved, delay, reboot>>

Fail ==
    /\ phase = "failed"
    /\ owed' = TRUE
    /\ delay' = TRUE
    /\ phase' = "save"
    /\ UNCHANGED <<kind, acl, changed, owner, history, failures, listener, sample, check, killed, scan, launched, saved, reboot>>

Checkpoint ==
    /\ phase = "save"
    /\ saved' = delay
    /\ phase' = "end"
    /\ UNCHANGED <<kind, acl, changed, owner, history, failures, listener, sample, check, killed, scan, launched, owed, delay, reboot>>

Crash ==
    /\ phase \in {"save","end"} /\ owed /\ ~reboot
    /\ reboot' = TRUE
    /\ delay' = FALSE
    /\ phase' = "restore"
    /\ owner' = IF killed THEN 1 ELSE 0
    /\ killed' = FALSE
    /\ history' = IF killed THEN 1 ELSE 0
    /\ UNCHANGED <<kind, acl, changed, failures, listener, sample, check, scan, launched, owed, saved>>

Restore ==
    /\ phase = "restore"
    /\ delay' = saved
    /\ failures' = 0
    /\ acl' = FALSE
    /\ phase' = "prepare"
    /\ UNCHANGED <<kind, changed, owner, history, listener, sample, check, killed, scan, launched, owed, saved, reboot>>

Gone ==
    /\ phase = "gone"
    /\ phase' = "failed"
    /\ UNCHANGED <<kind, acl, changed, owner, history, failures, listener, sample, check, killed, scan, launched, owed, saved, delay, reboot>>

Ensure ==
    /\ phase = "ensure"
    /\ listener' \in Listeners
    /\ phase' = IF listener' = "empty" THEN "scan" ELSE "end"
    /\ UNCHANGED <<kind, acl, changed, owner, history, failures, sample, check, killed, scan, launched, owed, saved, delay, reboot>>

Refusal ==
    /\ phase = "refusal"
    /\ phase' = IF history # 0 /\ changed # "desired" THEN "stop" ELSE "end"
    /\ UNCHANGED <<kind, acl, changed, owner, history, failures, listener, sample, check, killed, scan, launched, owed, saved, delay, reboot>>

Done ==
    /\ phase = "end" /\ (~owed \/ reboot)
    /\ UNCHANGED vars

Next ==
    \/ Prepare
    \/ Backoff
    \/ Change
    \/ Holder
    \/ Probe
    \/ Stop
    \/ Scan
    \/ Gate
    \/ Spawn
    \/ Fail
    \/ Checkpoint
    \/ Crash
    \/ Restore
    \/ Gone
    \/ Ensure
    \/ Refusal
    \/ Done

Spec == Init /\ [][Next]_vars

ForeignListenerPreserved ==
    killed => (owner # 0 /\ listener # "foreign" /\ check = "refused")

AbsenceRequiresEvidence ==
    launched => (listener = "empty" /\ scan = "clear" /\ owner = 0)

HangBoundToInstance ==
    killed => (history = owner /\ history # 0)

DurableBackoff ==
    reboot /\ owed /\ phase # "restore" => delay

ProtectionBeforeLaunch ==
    launched /\ kind = "relay" => acl
====
