---- MODULE SupervisorDesiredState ----
(*
 * Sync commit: 6e2795e2
 * supervisor.rs 625-733: only ordinary console start splits check and spawn.
 * Expected 0 encodes omission on an initially present record. A held live owner has matching marker groups. Bad samples stand for
 * stale heartbeats beyond stall grace. Health and manual restart are separate slices.
*)
EXTENDS Naturals

VARIABLES phase, mode, rev, until, admin, resident, tick, seen, bad, retired, claimed, age, proof, ready, effect
vars == <<phase, mode, rev, until, admin, resident, tick, seen, bad, retired, claimed, age, proof, ready, effect>>

Modes == {"run","stop","maint","unknown"}
Effective == IF mode = "maint" /\ ~until THEN "run" ELSE mode

TypeOK ==
    /\ phase \in {"tick","decide","live","kill","release","console","probe","spawn","next","health","queue","dispatch","execute","cleanup","end"}
    /\ mode \in Modes
    /\ rev \in 0..2
    /\ until \in BOOLEAN
    /\ admin \in {"idle","cas","blind","reject","aside"}
    /\ resident \in {"free","held","console"}
    /\ tick \in 1..2
    /\ seen \in Modes
    /\ bad \in BOOLEAN
    /\ retired \in 0..2
    /\ claimed \in BOOLEAN
    /\ age \in {"fresh","old","future"}
    /\ proof \in {"valid","pid","before","groups","waiting"}
    /\ ready \in BOOLEAN
    /\ effect \in {"none","start","stop","replace"}

Init ==
    /\ phase \in {"tick","health","queue"}
    /\ mode \in Modes
    /\ rev = IF mode = "unknown" THEN 0 ELSE 1
    /\ until = TRUE
    /\ admin = "idle"
    /\ resident \in {"free","held","console"}
    /\ tick = 1
    /\ seen = "run"
    /\ bad = FALSE
    /\ retired = 0
    /\ claimed = FALSE
    /\ age = "fresh"
    /\ proof = "valid"
    /\ ready = FALSE
    /\ effect = "none"

Write ==
    /\ effect = "none" /\ phase # "end" /\ admin = "idle"
    /\ mode # "unknown"
    /\ \E expected \in {0,1} :
        /\ (expected = 0 \/ expected = rev)
        /\ admin' = IF expected = 0 THEN "blind" ELSE "cas"
    /\ mode' \in {"run","stop","maint"}
    /\ rev' = rev + 1
    /\ until' = TRUE
    /\ UNCHANGED <<phase, resident, tick, seen, bad, retired, claimed, age, proof, ready, effect>>

Reject ==
    /\ effect = "none" /\ phase # "end" /\ admin = "idle"
    /\ (mode = "unknown" \/ rev # 2)
    /\ admin' = "reject"
    /\ UNCHANGED <<phase, mode, rev, until, resident, tick, seen, bad, retired, claimed, age, proof, ready, effect>>

Expire ==
    /\ effect = "none" /\ phase # "end" /\ mode = "maint" /\ until
    /\ until' = FALSE
    /\ UNCHANGED <<phase, mode, rev, admin, resident, tick, seen, bad, retired, claimed, age, proof, ready, effect>>

Observe ==
    /\ phase = "tick"
    /\ seen' = Effective
    /\ phase' = "decide"
    /\ UNCHANGED <<mode, rev, until, admin, resident, tick, bad, retired, claimed, age, proof, ready, effect>>

Decide ==
    /\ phase = "decide"
    /\ phase' = IF seen = "unknown" THEN "next"
        ELSE IF resident = "console" THEN (IF seen = "stop" THEN "next" ELSE "console")
        ELSE IF resident = "free" THEN (IF seen = "run" THEN "live" ELSE "next")
        ELSE IF seen # "run" \/ bad THEN "kill" ELSE "next"
    /\ bad' = IF seen = "unknown" THEN bad ELSE (resident = "held" /\ seen = "run" /\ ~bad)
    /\ UNCHANGED <<mode, rev, until, admin, resident, tick, seen, retired, claimed, age, proof, ready, effect>>

Kill ==
    /\ phase = "kill" /\ admin # "aside"
    /\ LET ok == IF seen = "run" THEN Effective = "run" ELSE Effective \in {"maint","stop"}
       IN /\ resident' = IF ok THEN "free" ELSE resident
          /\ effect' = IF ok THEN "stop" ELSE "none"
          /\ phase' = IF ok /\ seen = "run" THEN "release" ELSE "next"
    /\ UNCHANGED <<mode, rev, until, admin, tick, seen, bad, retired, claimed, age, proof, ready>>

Release ==
    /\ phase = "release"
    /\ phase' = "live"
    /\ effect' = "none"
    /\ UNCHANGED <<mode, rev, until, admin, resident, tick, seen, bad, retired, claimed, age, proof, ready>>

StartLive ==
    /\ phase = "live" /\ admin # "aside"
    /\ effect' = IF Effective = "run" THEN "start" ELSE "none"
    /\ resident' = IF Effective = "run" THEN "held" ELSE resident
    /\ phase' = "next"
    /\ UNCHANGED <<mode, rev, until, admin, tick, seen, bad, retired, claimed, age, proof, ready>>

CheckConsole ==
    /\ phase = "console"
    /\ phase' = IF Effective \in {"run","maint"} THEN "probe" ELSE "next"
    /\ UNCHANGED <<mode, rev, until, admin, resident, tick, seen, bad, retired, claimed, age, proof, ready, effect>>

Probe ==
    /\ phase = "probe"
    /\ phase' = "spawn"
    /\ UNCHANGED <<mode, rev, until, admin, resident, tick, seen, bad, retired, claimed, age, proof, ready, effect>>

Spawn ==
    /\ phase = "spawn"
    /\ effect' = "start"
    /\ phase' = "end"
    /\ UNCHANGED <<mode, rev, until, admin, resident, tick, seen, bad, retired, claimed, age, proof, ready>>

Advance ==
    /\ phase = "next"
    /\ phase' = IF tick = 1 THEN "tick" ELSE "end"
    /\ tick' = 2
    /\ effect' = "none"
    /\ UNCHANGED <<mode, rev, until, admin, resident, seen, bad, retired, claimed, age, proof, ready>>

Health ==
    /\ phase = "health"
    /\ age' \in {"fresh","old","future"}
    /\ proof' \in {"valid","pid","before","groups","waiting"}
    /\ ready' = (proof' = "valid" /\ age' # "old")
    /\ phase' = "end"
    /\ UNCHANGED <<mode, rev, until, admin, resident, tick, seen, bad, retired, claimed, effect>>

Queue ==
    /\ phase = "queue"
    /\ phase' = IF Effective = "run" THEN "dispatch" ELSE "end"
    /\ UNCHANGED <<mode, rev, until, admin, resident, tick, seen, bad, retired, claimed, age, proof, ready, effect>>

Claim ==
    /\ phase = "dispatch"
    /\ phase' = IF claimed \/ retired = 2 THEN "end" ELSE "execute"
    /\ claimed' = TRUE
    /\ UNCHANGED <<mode, rev, until, admin, resident, tick, seen, bad, retired, age, proof, ready, effect>>

Restart ==
    /\ phase = "execute" /\ admin # "aside"
    /\ retired' = IF Effective = "run" THEN retired + 1 ELSE retired
    /\ effect' = IF Effective = "run" THEN "replace" ELSE "none"
    /\ phase' = "cleanup"
    /\ UNCHANGED <<mode, rev, until, admin, resident, tick, seen, bad, claimed, age, proof, ready>>

Clear ==
    /\ phase = "cleanup"
    /\ phase' \in {"dispatch","end"}
    /\ effect' = "none"
    /\ UNCHANGED <<mode, rev, until, admin, resident, tick, seen, bad, retired, claimed, age, proof, ready>>

SetAside ==
    /\ phase # "end" /\ admin = "idle" /\ mode = "unknown"
    /\ admin' = "aside"
    /\ mode' = "run"
    /\ UNCHANGED <<phase, rev, until, resident, tick, seen, bad, retired, claimed, age, proof, ready, effect>>

PublishDesired ==
    /\ admin = "aside" /\ effect = "none"
    /\ admin' = "blind"
    /\ rev' \in 0..1
    /\ mode' \in IF rev' = 0 THEN {"run"} ELSE {"run","stop","maint"}
    /\ UNCHANGED <<phase, until, resident, tick, seen, bad, retired, claimed, age, proof, ready, effect>>

Done ==
    /\ phase = "end" /\ (admin # "aside" \/ effect # "none")
    /\ UNCHANGED vars

Next ==
    \/ Write
    \/ Reject
    \/ Expire
    \/ Observe
    \/ Decide
    \/ Kill
    \/ Release
    \/ StartLive
    \/ CheckConsole
    \/ Probe
    \/ Spawn
    \/ Advance
    \/ Health
    \/ Queue
    \/ Claim
    \/ Restart
    \/ Clear
    \/ SetAside
    \/ PublishDesired
    \/ Done

Spec == Init /\ [][Next]_vars

StoppedMeansStopped ==
    effect \in {"start","replace"} => mode # "stop"

UnknownFreezesMutation ==
    mode = "unknown" => effect = "none"

MaintenanceRespected ==
    Effective = "maint" => ~(effect = "replace" \/ (effect = "start" /\ resident # "console"))

FreshHeartbeatRequired ==
    ready => (proof = "valid" /\ age = "fresh")

RestartConsumedOnce ==
    retired <= 1
====
