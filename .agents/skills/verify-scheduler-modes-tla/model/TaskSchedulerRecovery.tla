-------------------------- MODULE TaskSchedulerRecovery --------------------------
(*
 * Sync commit: 6e2795e2
 * history is the ordered projection of fold onto retained keys. Each position
 * is a distinct run, even when its key is empty (watchdog login).
 * Only the tail can be unfinished in this slice. "old" is a PID-bearing
 * ordinary run supplied to the store, never a PID invented for an internal job.
 *)
EXTENDS Naturals, Sequences, FiniteSets

VARIABLES phase, slots, history, allRuns, issued, holders, survivor, restarted,
          cancelled, late, wrongReply
vars == <<phase, slots, history, allRuns, issued, holders, survivor, restarted,
          cancelled, late, wrongReply>>

Civil == {"fold", "next"}
Ids == {"requestA", "requestB"}
Keys == Civil \cup Ids \cup {"login", "old"}
RunningPhases == {"queued", "registered", "admitted", "running", "refused"}
Phases == RunningPhases \cup {"clock", "idle", "orphan", "unknown", "terminal", "observed"}
Positions(k) == {i \in DOMAIN history : history[i] = k}
AllPositions(k) == {i \in DOMAIN allRuns : allRuns[i] = k}
Retained(k) == Positions(k) # {}
TailKey == IF history = <<>> THEN "none" ELSE history[Len(history)]
\* Separate login and ordinary-store fixtures from the daily internal job.
Inputs == IF TailKey = "login" THEN {"login"}
          ELSE IF TailKey = "old" THEN Ids ELSE slots \cup Ids

Init ==
    /\ phase \in {"clock", "idle", "orphan"}
    /\ survivor \in (IF phase = "orphan" THEN {TRUE} ELSE IF phase = "idle" THEN BOOLEAN ELSE {FALSE})
    /\ history = IF survivor THEN <<"old">> ELSE <<>>
    /\ allRuns = history
    /\ issued = Len(history)
    /\ slots = {}
    /\ holders = {}
    /\ restarted = survivor
    /\ cancelled = FALSE
    /\ late = FALSE
    /\ wrongReply = FALSE

\* Daily compatible() projects both dispatcher observations onto the first
\* fold instant. A changed schedule drops that instant on refresh instead.
TickFold ==
    /\ phase = "clock"
    /\ slots' = {"fold"}
    /\ phase' = "idle"
    /\ UNCHANGED <<history, allRuns, issued, holders, survivor, restarted, cancelled, late, wrongReply>>

Refresh ==
    /\ phase = "clock"
    /\ slots' = {}
    /\ phase' = "idle"
    /\ UNCHANGED <<history, allRuns, issued, holders, survivor, restarted, cancelled, late, wrongReply>>

TickNext ==
    /\ phase \in {"idle", "unknown"} /\ "next" \notin slots
    /\ issued < 3 /\ TailKey \notin {"login", "old"}
    /\ slots' = slots \cup {"next"}
    /\ UNCHANGED <<phase, history, allRuns, issued, holders, survivor, restarted, cancelled, late, wrongReply>>

\* Store gate: request and slot lookups precede try_lock. An existing
\* request from another task conflicts even while this task is running.
Lookup ==
    /\ phase \notin {"clock", "terminal", "observed"}
    /\ phase' = "observed"
    /\ \E k \in (Ids \cup Civil), same \in BOOLEAN :
        /\ Retained(k) /\ (k \in Civil => same)
        /\ LET original == CHOOSE i \in Positions(k) : \A j \in Positions(k) : i <= j
               reply == IF same THEN original ELSE 0
           IN wrongReply' = (wrongReply \/ (IF same THEN reply # original ELSE reply # 0))
    /\ UNCHANGED <<slots, history, allRuns, issued, holders, survivor, restarted, cancelled, late>>

CanAttempt == phase \in (RunningPhases \cup {"idle", "unknown"}) /\ issued < 3

Busy ==
    /\ CanAttempt /\ (holders # {} \/ survivor)
    /\ \E k \in Inputs : k = "login" \/ ~Retained(k)
    /\ phase' = "observed"
    /\ UNCHANGED <<slots, history, allRuns, issued, holders, survivor, restarted, cancelled, late, wrongReply>>

Claim ==
    /\ CanAttempt /\ holders = {}
    /\ ~survivor
    /\ \E dispatcher \in 1..2, k \in (Inputs \cup (IF issued = 0 /\ slots = {} THEN {"login"} ELSE {})) :
        /\ (k \in Civil => ~Retained(k))
        /\ (k \in Ids => ~Retained(k))
        /\ history' = Append(history, k)
        /\ allRuns' = Append(allRuns, k)
        /\ holders' = holders \cup {dispatcher}
    /\ issued' = issued + 1
    /\ phase' = "queued"
    /\ UNCHANGED <<slots, survivor, restarted, cancelled, late, wrongReply>>

\* A quiet monitor observation. A queued match is revisited, never appended.
RecordMissed ==
    /\ phase = "idle" /\ issued < 3
    /\ \E k \in slots :
        /\ ~Retained(k)
        /\ history' = Append(history, k)
        /\ allRuns' = Append(allRuns, k)
    /\ issued' = issued + 1
    /\ phase' = "terminal"
    /\ UNCHANGED <<slots, holders, survivor, restarted, cancelled, late, wrongReply>>

Advance(p, q) ==
    /\ phase = p /\ phase' = q
    /\ UNCHANGED <<slots, history, allRuns, issued, holders, survivor, restarted, cancelled, late, wrongReply>>

Register == Advance("queued", "registered")
\* The successful admission guard spans the running append. A pausable
\* scheduled job may instead observe a pause or an unreadable schedule.
Admit == Advance("registered", "admitted")
Refuse == TailKey \in Civil /\ Advance("registered", "refused")
MarkRunning == Advance("admitted", "running")

Cancel ==
    /\ ~cancelled
    /\ phase \in {"registered", "admitted", "running", "refused"}
    /\ cancelled' = TRUE
    /\ late' = (phase = "terminal")
    /\ UNCHANGED <<phase, slots, history, allRuns, issued, holders, survivor, restarted, wrongReply>>

\* Append precedes compaction inside the history gate. The cancellation
\* mutex excludes Cancel through finish and removal. No new claim in this span.
Finish ==
    /\ phase \in {"running", "refused"}
    /\ phase' = "terminal"
    /\ UNCHANGED <<slots, history, allRuns, issued, holders, survivor, restarted, cancelled, late, wrongReply>>

\* Over budget, keepRuns=1. All records here are settled and no group survives.
Compact ==
    /\ phase = "terminal" /\ Len(history) > 1 /\ ~survivor
    /\ history' = <<TailKey>>
    /\ UNCHANGED <<phase, slots, allRuns, issued, holders, survivor, restarted, cancelled, late, wrongReply>>

Release ==
    /\ phase = "terminal" /\ ~survivor
    /\ holders' = {}
    /\ phase' = "idle"
    /\ UNCHANGED <<slots, history, allRuns, issued, survivor, restarted, cancelled, late, wrongReply>>

Crash ==
    /\ phase \in RunningPhases /\ ~restarted
    /\ holders' = {}
    /\ phase' = "orphan"
    /\ restarted' = TRUE
    /\ UNCHANGED <<slots, history, allRuns, issued, survivor, cancelled, late, wrongReply>>

GroupExit ==
    /\ survivor /\ phase # "observed"
    /\ survivor' = FALSE
    /\ UNCHANGED <<phase, slots, history, allRuns, issued, holders, restarted, cancelled, late, wrongReply>>

\* Unknown is terminal to fold. Recovery cannot settle a live ordinary group.
Recover ==
    /\ phase = "orphan" /\ holders = {}
    /\ survivor = FALSE
    /\ phase' = "unknown"
    /\ UNCHANGED <<slots, history, allRuns, issued, holders, survivor, restarted, cancelled, late, wrongReply>>

Done == /\ (phase = "observed" \/
            (issued = 3 /\ TailKey = "login" /\ phase \in {"idle", "unknown"}))
        /\ UNCHANGED vars

Next ==
    \/ TickFold \/ Refresh \/ TickNext \/ Lookup \/ Busy \/ Claim \/ RecordMissed
    \/ Register \/ Admit \/ Refuse \/ MarkRunning \/ Cancel \/ Finish
    \/ Compact \/ Release \/ Crash \/ GroupExit \/ Recover \/ Done

Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ phase \in Phases /\ slots \subseteq Civil
    /\ history \in Seq(Keys) /\ allRuns \in Seq(Keys)
    /\ issued \in 0..3 /\ Len(history) <= issued /\ Len(allRuns) = issued
    /\ holders \subseteq 1..2
    /\ survivor \in BOOLEAN /\ restarted \in BOOLEAN /\ cancelled \in BOOLEAN
    /\ late \in BOOLEAN /\ wrongReply \in BOOLEAN

OneRunPerSlot == \A k \in Civil : Cardinality(AllPositions(k)) <= 1
ManualIdempotency == ~wrongReply /\ \A k \in Ids : Cardinality(AllPositions(k)) <= 1
OneActiveExecutor == Cardinality(holders) + (IF survivor THEN 1 ELSE 0) <= 1
AccurateRecovery == phase = "unknown" => (~survivor /\ holders = {})
TerminalCancellationOrder == ~late
================================================================================
