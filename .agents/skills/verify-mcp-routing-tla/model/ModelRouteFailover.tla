---------------- MODULE ModelRouteFailover ----------------
(*
 * Sync commit: 6e2795e2
 * HER route submission, retries and late observations
 *)
EXTENDS Naturals

VARIABLES phase, job, route, spent, sticky, attempts, event, bound, submitted,
          miss, sealed, decision, pool, health, throttle, staleWrite
walk == <<job, route, spent, sticky, attempts>>
attempt == <<bound, submitted, miss, sealed, decision>>
facts == <<pool, health, throttle, staleWrite>>
vars == <<phase, walk, event, attempt, facts>>

\* Positions after preference ordering. Routes 1 and 2 share a pool.
PoolOf(r) == IF r = 3 THEN 2 ELSE 1
Jobs == {"turn","afterTool","sent","walk","decision"}
Events == {"none","rotate","edit","cancel","expire","newFailure","newQuota"}
Misses == {"none","answer","hint","bare","refusal","network","hostedDrop"}
Quota == miss \in {"hint","bare"}
Retryable == job # "decision" /\ ~sealed /\ event # "expire"
Phases == {"start","route","binding","cancel","clock","send","receive","seal","decide",
           "transition","quota","health","advance","clear","complete","end"}

Init ==
    /\ phase = "start" /\ job \in Jobs
    /\ route \in (IF job = "decision" THEN {1} ELSE {1,2,3})
    /\ spent = 0 /\ sticky = route /\ attempts = 0 /\ event = "none"
    /\ bound = FALSE /\ submitted = "none" /\ miss = "none"
    /\ sealed = FALSE /\ decision = "stop" /\ pool = 0
    /\ health = "ok" /\ throttle = FALSE /\ staleWrite = FALSE

TypeOK ==
    /\ phase \in Phases /\ job \in Jobs /\ route \in 1..3 /\ sticky \in 1..3
    /\ spent \in 0..2 /\ attempts \in 0..3 /\ event \in Events
    /\ bound \in BOOLEAN /\ submitted \in Events /\ miss \in Misses /\ sealed \in BOOLEAN
    /\ decision \in {"stop","retry","advance"} /\ pool \in 0..2
    /\ health \in {"ok","failed"} /\ throttle \in BOOLEAN /\ staleWrite \in BOOLEAN

NoUnsafeRetry ==
    /\ (sealed => decision = "stop")
    /\ (job \in {"afterTool","sent"} /\ miss = "network" => decision = "stop")
    /\ (job = "sent" => decision # "advance")
    /\ (miss = "hostedDrop" /\ phase \in {"decide","transition","health"} => sealed)
AuthorizedDestination == submitted \notin {"rotate","edit"} /\ (phase = "receive" => bound)
BoundedWalk == attempts <= 2 /\ submitted # "expire" /\ (job = "decision" => attempts <= 1)
CorrectPoolBackoff == ~staleWrite /\ (phase \in {"health","advance"} /\ Quota /\ (miss = "hint" \/ decision = "stop") => pool = PoolOf(route))
CurrentHealthOnly ==
    /\ (event = "newFailure" => health = "failed")
    /\ (event = "newQuota" => throttle)
CancellationStopsWalk == submitted # "cancel"

\* One external event per prefix. No locks span the last checks and handoff.
Intervene ==
    /\ phase \in {"start","route","binding","cancel","clock","send","receive","transition","quota"}
    /\ event = "none"
    /\ event' \in (IF phase \in {"receive","quota"} THEN {"rotate"}
                   ELSE IF job = "decision" THEN {"rotate","expire"}
                   ELSE {"rotate","edit","cancel","expire"})
    /\ UNCHANGED <<phase, walk, attempt, facts>>

Start ==
    /\ phase = "start"
    /\ phase' = IF event \in {"cancel","expire"} THEN "end" ELSE "route"
    /\ UNCHANGED <<walk, event, attempt, facts>>

CheckRoute ==
    /\ phase = "route"
    /\ phase' = IF event = "edit" THEN "end" ELSE "binding"
    /\ UNCHANGED <<walk, event, attempt, facts>>

CheckBinding ==
    /\ phase = "binding"
    /\ bound' = (event # "rotate")
    /\ phase' = IF bound' THEN "cancel" ELSE "end"
    /\ UNCHANGED <<walk, event, submitted, miss, sealed, decision, facts>>

CheckCancellation ==
    /\ phase = "cancel"
    /\ phase' = IF event = "cancel" THEN "end" ELSE "clock"
    /\ UNCHANGED <<walk, event, attempt, facts>>

CheckDeadline ==
    /\ phase = "clock"
    /\ phase' = IF event = "expire" THEN "end" ELSE "send"
    /\ UNCHANGED <<walk, event, attempt, facts>>

Submit ==
    /\ phase = "send" /\ phase' = "receive"
    /\ attempts' = attempts + 1 /\ submitted' = event
    /\ UNCHANGED <<job, route, spent, sticky, event, bound, miss, sealed, decision, facts>>

Receive ==
    /\ phase = "receive"
    /\ miss' \in (IF job = "turn" THEN Misses \ {"none"} ELSE Misses \ {"none","hostedDrop"})
    /\ phase' = IF event \in {"cancel","expire"} THEN "end"
                ELSE IF miss' = "answer" THEN "health"
                ELSE IF miss' = "hostedDrop" THEN "seal"
                ELSE IF attempts = 2 THEN "end" ELSE "decide"
    /\ UNCHANGED <<walk, event, bound, submitted, sealed, decision, facts>>

PreventReplay ==
    /\ phase = "seal" /\ sealed' = TRUE
    /\ phase' = IF attempts = 2 THEN "end" ELSE "decide"
    /\ UNCHANGED <<walk, event, bound, submitted, miss, decision, facts>>

\* The first 429 fits, including the default delay when both headers are absent.
\* The second attempt is the observation cutoff, not a global Rust retry cap.
Decide ==
    /\ phase = "decide" /\ phase' = "transition"
    /\ decision' = IF ~Retryable THEN "stop"
                   ELSE IF Quota THEN "retry"
                   ELSE IF route = 3 \/ job = "sent" \/ (job = "afterTool" /\ miss = "network")
                        THEN "stop" ELSE "advance"
    /\ UNCHANGED <<walk, event, bound, submitted, miss, sealed, facts>>

Transition ==
    /\ phase = "transition"
    /\ phase' = IF event = "cancel" THEN "end"
                ELSE IF event = "expire" /\ decision # "stop" THEN "end"
                ELSE IF decision = "retry" /\ miss = "bare" THEN "advance"
                ELSE IF Quota THEN "quota" ELSE "health"
    /\ UNCHANGED <<walk, event, attempt, facts>>

\* quota_backoff::with_state_inner serializes by endpoint and pool, without account epoch.
RecordQuota ==
    /\ phase = "quota"
    /\ pool' = PoolOf(route) /\ throttle' = TRUE
    /\ staleWrite' = (event = "rotate")
    /\ phase' = IF decision = "retry" THEN "advance" ELSE "health"
    /\ UNCHANGED <<walk, event, attempt, health>>

\* Another request commits a failure or throttle after this answer and before its write.
NewFailure ==
    /\ phase = "health" /\ miss = "answer" /\ job # "decision" /\ event = "none"
    /\ health' = "failed" /\ event' = "newFailure"
    /\ UNCHANGED <<phase, walk, attempt, pool, throttle, staleWrite>>

NewQuota ==
    /\ phase = "clear" /\ event = "none"
    /\ throttle' = TRUE /\ pool' = PoolOf(route) /\ event' = "newQuota"
    /\ UNCHANGED <<phase, walk, attempt, health, staleWrite>>

ObserveHealth ==
    /\ phase = "health"
    /\ health' = CASE job = "decision" \/ miss = "refusal" -> health
                   [] job # "decision" /\ miss = "answer" -> "ok"
                   [] OTHER -> "failed"
    /\ phase' = IF miss = "answer" THEN "clear"
                ELSE IF decision = "advance" THEN "advance" ELSE "end"
    /\ UNCHANGED <<walk, event, attempt, pool, throttle, staleWrite>>

ClearPool ==
    /\ phase = "clear" /\ phase' = "complete"
    /\ throttle' = FALSE /\ pool' = 0
    /\ UNCHANGED <<walk, event, attempt, health, staleWrite>>

\* Sticky start changes only for failover. Project away completed attempt locals.
Advance ==
    /\ phase = "advance" /\ phase' = "start"
    /\ route' = IF decision = "advance" THEN route + 1 ELSE route
    /\ sticky' = route' /\ spent' = IF decision = "advance" THEN spent + 1 ELSE spent
    /\ miss' = "none" /\ decision' = "stop" /\ sealed' = FALSE
    /\ UNCHANGED <<job, attempts, event, bound, submitted, facts>>

Complete ==
    /\ phase = "complete" /\ phase' = "end" /\ spent' = 0
    /\ UNCHANGED <<job, route, sticky, attempts, event, attempt, facts>>

Done == phase = "end" /\ UNCHANGED vars

Next ==
    \/ Intervene
    \/ Start
    \/ CheckRoute
    \/ CheckBinding
    \/ CheckCancellation
    \/ CheckDeadline
    \/ Submit
    \/ Receive
    \/ PreventReplay
    \/ Decide
    \/ Transition
    \/ RecordQuota
    \/ NewFailure
    \/ NewQuota
    \/ ObserveHealth
    \/ ClearPool
    \/ Advance
    \/ Complete
    \/ Done

Spec == Init /\ [][Next]_vars
======================================================
