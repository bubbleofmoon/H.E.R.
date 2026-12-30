-------------------- MODULE LiveTurnExecution --------------------
(*
* Sync commit: 6e2795e2
* her/src/turn_engine.rs:839,944,1376,2762,2853,2961,3066,3138. One conversation.
* her/src/harness.rs:1888,1957,2085,2347,2422,3445,3982. Watch publication and
* observation are different events. The handler owner is distinct from the outer gate.
* her/src/turn_ledger.rs:3024,3183,3347. Only current-turn decisions are retained.
* The reserved2 hub supplies both dispatch fields (bound). Admission (stamped) is independent.
*)
EXTENDS Naturals, FiniteSets

VARIABLES phase, waiting, gate, running, owner, bound, expired, replaced, checked, begun, attempt, invalid, stop, revoked, late, effect, result, claim, decisions, line, stamped, accepted, started, waitExpired, observe
vars == <<phase, waiting, gate, running, owner, bound, expired, replaced, checked, begun, attempt, invalid, stop, revoked, late, effect, result, claim, decisions, line, stamped, accepted, started, waitExpired, observe>>

Turns == 1..2
Phases == {"wait","gate","token","begin","cap","attempt","owner","verify","store",
           "ready","submit","model","intent","worker","tool","settle","finish",
           "unlock","classify","cancel","end","release","expire","revoke","precheck"}
Results == {"none","answer","failure","refusal","local","cancel"}
Decisions == {"completed","cancelled","failed"}
BeforeAdmission == phase \in {"wait","gate","token","begin","cap","attempt","owner","verify","store","precheck"}
InvalidNow == expired \/ replaced
CanStart == ~stop /\ ~InvalidNow
Decision == CASE result = "answer" -> "completed" [] result = "cancel" -> (IF claim /\ observe THEN "completed" ELSE "cancelled") [] OTHER -> "failed"

Init ==
    /\ phase = "wait"
    /\ waiting = Turns
    /\ gate = 0
    /\ running = {}
    /\ owner = FALSE
    /\ bound \in BOOLEAN
    /\ expired = FALSE
    /\ replaced = FALSE
    /\ checked = FALSE
    /\ begun = FALSE
    /\ attempt = FALSE
    /\ invalid = FALSE
    /\ stop = FALSE
    /\ revoked = FALSE
    /\ late = FALSE
    /\ effect = FALSE
    /\ result = "none"
    /\ claim = FALSE
    /\ decisions = {}
    /\ line = FALSE
    /\ stamped \in BOOLEAN
    /\ accepted = FALSE
    /\ started = FALSE
    /\ waitExpired = FALSE
    /\ observe = FALSE

\* Both requests may contend for the same gate.
Acquire(t) ==
    /\ phase = "wait"
    /\ gate = 0
    /\ t \in waiting
    /\ gate' = t
    /\ waiting' = waiting \ {t}
    /\ phase' = "gate"
    /\ UNCHANGED <<running, owner, bound, expired, replaced, checked, begun, attempt, invalid, stop, revoked, late, effect, result, claim, decisions, line, stamped, accepted, started, waitExpired, observe>>

ExpireWaiter ==
    /\ gate # 0
    /\ waiting # {}
    /\ ~waitExpired
    /\ waitExpired' = TRUE
    /\ UNCHANGED <<phase, waiting, gate, running, owner, bound, expired, replaced, checked, begun, attempt, invalid, stop, revoked, late, effect, result, claim, decisions, line, stamped, accepted, started, observe>>

Expire ==
    /\ BeforeAdmission
    /\ ~expired
    /\ gate # 0 \/ waiting # {}
    /\ expired' = TRUE
    /\ UNCHANGED <<phase, waiting, gate, running, owner, bound, replaced, checked, begun, attempt, invalid, stop, revoked, late, effect, result, claim, decisions, line, stamped, accepted, started, waitExpired, observe>>

Replace ==
    /\ BeforeAdmission
    /\ ~replaced
    /\ gate # 0 \/ waiting # {}
    /\ replaced' = TRUE
    /\ UNCHANGED <<phase, waiting, gate, running, owner, bound, expired, checked, begun, attempt, invalid, stop, revoked, late, effect, result, claim, decisions, line, stamped, accepted, started, waitExpired, observe>>

Route ==
    /\ phase = "gate"
    /\ phase' = IF bound /\ expired THEN "release" ELSE "token"
    /\ UNCHANGED <<waiting, gate, running, owner, bound, expired, replaced, checked, begun, attempt, invalid, stop, revoked, late, effect, result, claim, decisions, line, stamped, accepted, started, waitExpired, observe>>

Token ==
    /\ phase = "token"
    /\ phase' = IF (bound \/ stamped) /\ replaced THEN "release" ELSE "begin"
    /\ replaced' = (bound /\ replaced)
    /\ UNCHANGED <<waiting, gate, running, owner, bound, expired, checked, begun, attempt, invalid, stop, revoked, late, effect, result, claim, decisions, line, stamped, accepted, started, waitExpired, observe>>

\* A missing admission supplies no expected reset count.
Begin ==
    /\ phase = "begin"
    /\ begun' = ~(stamped /\ replaced)
    /\ phase' = IF stamped /\ replaced THEN "release" ELSE "cap"
    /\ UNCHANGED <<waiting, gate, running, owner, bound, expired, replaced, checked, attempt, invalid, stop, revoked, late, effect, result, claim, decisions, line, stamped, accepted, started, waitExpired, observe>>

Cap ==
    /\ phase = "cap"
    /\ phase' = IF replaced THEN "end" ELSE (IF expired THEN "expire" ELSE "precheck")
    /\ result' = IF replaced THEN "local" ELSE (IF expired THEN "cancel" ELSE "none")
    /\ UNCHANGED <<waiting, gate, running, owner, bound, expired, replaced, checked, begun, attempt, invalid, stop, revoked, late, effect, claim, decisions, line, stamped, accepted, started, waitExpired, observe>>

FinalCap ==
    /\ phase = "precheck"
    /\ phase' = IF replaced THEN "end" ELSE (IF expired THEN "expire" ELSE "attempt")
    /\ result' = IF replaced THEN "local" ELSE (IF expired THEN "cancel" ELSE "none")
    /\ UNCHANGED <<waiting, gate, running, owner, bound, expired, replaced, checked, begun, attempt, invalid, stop, revoked, late, effect, claim, decisions, line, stamped, accepted, started, waitExpired, observe>>

NoteExpiry ==
    /\ phase = "expire"
    /\ phase' = "revoke"
    /\ UNCHANGED <<waiting, gate, running, owner, bound, expired, replaced, checked, begun, attempt, invalid, stop, revoked, late, effect, result, claim, decisions, line, stamped, accepted, started, waitExpired, observe>>

RevokeExpired ==
    /\ phase = "revoke"
    /\ phase' = "end"
    /\ revoked' = TRUE
    /\ UNCHANGED <<waiting, gate, running, owner, bound, expired, replaced, checked, begun, attempt, invalid, stop, late, effect, result, claim, decisions, line, stamped, accepted, started, waitExpired, observe>>

Attempt ==
    /\ phase = "attempt"
    /\ attempt' = TRUE
    /\ phase' = "owner"
    /\ UNCHANGED <<waiting, gate, running, owner, bound, expired, replaced, checked, begun, invalid, stop, revoked, late, effect, result, claim, decisions, line, stamped, accepted, started, waitExpired, observe>>

Own ==
    /\ phase = "owner"
    /\ owner' = TRUE
    /\ phase' = "verify"
    /\ UNCHANGED <<waiting, gate, running, bound, expired, replaced, checked, begun, attempt, invalid, stop, revoked, late, effect, result, claim, decisions, line, stamped, accepted, started, waitExpired, observe>>

Verify ==
    /\ phase = "verify"
    /\ checked' = ~replaced
    /\ phase' = IF replaced THEN "unlock" ELSE "store"
    /\ result' = IF replaced THEN "local" ELSE result
    /\ UNCHANGED <<waiting, gate, running, owner, bound, expired, replaced, begun, attempt, invalid, stop, revoked, late, effect, claim, decisions, line, stamped, accepted, started, waitExpired, observe>>

\* Store::admit_with_briefing checks unfinished rows, without another cap or token read.
Admit ==
    /\ phase = "store"
    /\ checked
    /\ running = {}
    /\ running' = {gate}
    /\ phase' = "ready"
    /\ invalid' = InvalidNow
    /\ UNCHANGED <<waiting, gate, owner, bound, expired, replaced, checked, begun, attempt, stop, revoked, late, effect, result, claim, decisions, line, stamped, accepted, started, waitExpired, observe>>

Accept ==
    /\ phase \in {"ready","submit","model","intent","worker","tool","settle","finish","unlock","classify"}
    /\ checked
    /\ ~accepted
    /\ accepted' = TRUE
    /\ UNCHANGED <<phase, waiting, gate, running, owner, bound, expired, replaced, checked, begun, attempt, invalid, stop, revoked, late, effect, result, claim, decisions, line, stamped, started, waitExpired, observe>>

Signal ==
    /\ phase \in {"ready","submit","model","intent","worker","tool","settle","finish"}
    /\ attempt
    /\ ~stop
    /\ accepted
    /\ stop' = TRUE
    /\ observe' \in BOOLEAN
    /\ UNCHANGED <<phase, waiting, gate, running, owner, bound, expired, replaced, checked, begun, attempt, invalid, revoked, late, effect, result, claim, decisions, line, stamped, accepted, started, waitExpired>>

Revoke ==
    /\ stop
    /\ ~revoked
    /\ phase \in {"model","worker","settle","finish"}
    /\ revoked' = TRUE
    /\ owner' = owner
    /\ UNCHANGED <<phase, waiting, gate, running, bound, expired, replaced, checked, begun, attempt, invalid, stop, late, effect, result, claim, decisions, line, stamped, accepted, started, waitExpired, observe>>

CheckModel ==
    /\ phase = "ready"
    /\ phase' = IF CanStart THEN "submit" ELSE "finish"
    /\ result' = IF CanStart THEN "none" ELSE "cancel"
    /\ UNCHANGED <<waiting, gate, running, owner, bound, expired, replaced, checked, begun, attempt, invalid, stop, revoked, late, effect, claim, decisions, line, stamped, accepted, started, waitExpired, observe>>

\* A watch sender can run between check_time and exec_chat_stream.
Submit ==
    /\ phase = "submit"
    /\ phase' = "model"
    /\ late' = (late \/ stop)
    /\ started' = TRUE
    /\ UNCHANGED <<waiting, gate, running, owner, bound, expired, replaced, checked, begun, attempt, invalid, stop, revoked, effect, result, claim, decisions, line, stamped, accepted, waitExpired, observe>>

Answer ==
    /\ phase = "model"
    /\ result' \in (IF stop THEN {"cancel","answer"} ELSE {"answer","failure","refusal","local"})
    /\ phase' = "finish"
    /\ UNCHANGED <<waiting, gate, running, owner, bound, expired, replaced, checked, begun, attempt, invalid, stop, revoked, late, effect, claim, decisions, line, stamped, accepted, started, waitExpired, observe>>

CheckTool ==
    /\ phase = "model"
    /\ CanStart
    /\ phase' = "intent"
    /\ UNCHANGED <<waiting, gate, running, owner, bound, expired, replaced, checked, begun, attempt, invalid, stop, revoked, late, effect, result, claim, decisions, line, stamped, accepted, started, waitExpired, observe>>

Intent ==
    /\ phase = "intent"
    /\ phase' = "worker"
    /\ UNCHANGED <<waiting, gate, running, owner, bound, expired, replaced, checked, begun, attempt, invalid, stop, revoked, late, effect, result, claim, decisions, line, stamped, accepted, started, waitExpired, observe>>

CheckWorker ==
    /\ phase = "worker"
    /\ phase' = IF stop THEN "settle" ELSE "tool"
    /\ UNCHANGED <<waiting, gate, running, owner, bound, expired, replaced, checked, begun, attempt, invalid, stop, revoked, late, effect, result, claim, decisions, line, stamped, accepted, started, waitExpired, observe>>

DispatchTool ==
    /\ phase = "tool"
    /\ effect' = TRUE
    /\ late' = (late \/ stop)
    /\ phase' = "settle"
    /\ UNCHANGED <<waiting, gate, running, owner, bound, expired, replaced, checked, begun, attempt, invalid, stop, revoked, result, claim, decisions, line, stamped, accepted, started, waitExpired, observe>>

Settle ==
    /\ phase = "settle"
    /\ effect' = FALSE
    /\ phase' = IF stop THEN "finish" ELSE "ready"
    /\ result' = IF stop THEN "cancel" ELSE "none"
    /\ UNCHANGED <<waiting, gate, running, owner, bound, expired, replaced, checked, begun, attempt, invalid, stop, revoked, late, claim, decisions, line, stamped, accepted, started, waitExpired, observe>>

Finish ==
    /\ phase = "finish"
    /\ ~effect
    /\ running' = {}
    /\ phase' = "unlock"
    /\ result' = IF revoked THEN "cancel" ELSE result
    /\ UNCHANGED <<waiting, gate, owner, bound, expired, replaced, checked, begun, attempt, invalid, stop, revoked, late, effect, claim, decisions, line, stamped, accepted, started, waitExpired, observe>>

Unlock ==
    /\ phase = "unlock"
    /\ owner' = FALSE
    /\ phase' = "classify"
    /\ UNCHANGED <<waiting, gate, running, bound, expired, replaced, checked, begun, attempt, invalid, stop, revoked, late, effect, result, claim, decisions, line, stamped, accepted, started, waitExpired, observe>>

Classify ==
    /\ phase = "classify"
    /\ ~checked \/ accepted
    /\ phase' = IF stop /\ result # "answer" THEN "cancel" ELSE "end"
    /\ UNCHANGED <<waiting, gate, running, owner, bound, expired, replaced, checked, begun, attempt, invalid, stop, revoked, late, effect, result, claim, decisions, line, stamped, accepted, started, waitExpired, observe>>

\* Live audible non-reminder, exhausted routes, no prior batch, authority still valid.
FailureLine ==
    /\ phase = "end"
    /\ result = "failure"
    /\ ~stop
    /\ ~line
    /\ line' = TRUE
    /\ UNCHANGED <<phase, waiting, gate, running, owner, bound, expired, replaced, checked, begun, attempt, invalid, stop, revoked, late, effect, result, claim, decisions, stamped, accepted, started, waitExpired, observe>>

ClaimCancel ==
    /\ phase = "cancel"
    /\ begun
    /\ claim' = TRUE
    /\ phase' = "end"
    /\ result' = "cancel"
    /\ UNCHANGED <<waiting, gate, running, owner, bound, expired, replaced, checked, begun, attempt, invalid, stop, revoked, late, effect, decisions, line, stamped, accepted, started, waitExpired, observe>>

End ==
    /\ phase = "end"
    /\ decisions = {}
    /\ ~claim \/ Decision = (IF observe THEN "completed" ELSE "cancelled")
    /\ decisions' = decisions \cup {Decision}
    /\ phase' = "release"
    /\ UNCHANGED <<waiting, gate, running, owner, bound, expired, replaced, checked, begun, attempt, invalid, stop, revoked, late, effect, result, claim, line, stamped, accepted, started, waitExpired, observe>>

Release ==
    /\ phase = "release"
    /\ gate' = 0
    /\ phase' = "wait"
    /\ bound' \in BOOLEAN
    /\ expired' = waitExpired
    /\ replaced' = FALSE
    /\ checked' = FALSE
    /\ begun' = FALSE
    /\ attempt' = FALSE
    /\ invalid' = FALSE
    /\ stop' = FALSE
    /\ revoked' = FALSE
    /\ late' = FALSE
    /\ result' = "none"
    /\ claim' = FALSE
    /\ decisions' = {}
    /\ line' = FALSE
    /\ waitExpired' = FALSE
    /\ stamped' \in BOOLEAN
    /\ started' = FALSE
    /\ accepted' = FALSE
    /\ observe' = FALSE
    /\ UNCHANGED <<waiting, running, owner, effect>>

Done == phase = "wait" /\ waiting = {} /\ UNCHANGED vars

Next ==
    \/ \E t \in Turns : Acquire(t)
    \/ ExpireWaiter
    \/ Expire
    \/ Replace
    \/ Route
    \/ Token
    \/ Begin
    \/ Cap
    \/ FinalCap
    \/ NoteExpiry
    \/ RevokeExpired
    \/ Attempt
    \/ Own
    \/ Verify
    \/ Admit
    \/ Accept
    \/ Signal
    \/ Revoke
    \/ CheckModel
    \/ Submit
    \/ Answer
    \/ CheckTool
    \/ Intent
    \/ CheckWorker
    \/ DispatchTool
    \/ Settle
    \/ Finish
    \/ Unlock
    \/ Classify
    \/ FailureLine
    \/ ClaimCancel
    \/ End
    \/ Release
    \/ Done

Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ phase \in Phases
    /\ waiting \in SUBSET Turns
    /\ gate \in 0..2
    /\ running \in SUBSET Turns
    /\ owner \in BOOLEAN
    /\ bound \in BOOLEAN
    /\ expired \in BOOLEAN
    /\ replaced \in BOOLEAN
    /\ checked \in BOOLEAN
    /\ begun \in BOOLEAN
    /\ attempt \in BOOLEAN
    /\ invalid \in BOOLEAN
    /\ stop \in BOOLEAN
    /\ revoked \in BOOLEAN
    /\ late \in BOOLEAN
    /\ effect \in BOOLEAN
    /\ result \in Results
    /\ claim \in BOOLEAN
    /\ decisions \in SUBSET Decisions
    /\ line \in BOOLEAN
    /\ stamped \in BOOLEAN
    /\ accepted \in BOOLEAN
    /\ started \in BOOLEAN
    /\ waitExpired \in BOOLEAN
    /\ observe \in BOOLEAN

ExclusiveActiveTurn == Cardinality(running) <= 1 /\ running \subseteq {gate}

AdmissionStillValid == ~invalid

CancellationOwnsSettlement == effect => owner /\ gate \in running /\ started

SingleLiveTerminalDecision == Cardinality(decisions) <= 1 /\ (claim => decisions \subseteq {IF observe THEN "completed" ELSE "cancelled"})

NoPostStopWork == ~late

FailureLineEligibility == line => result = "failure" /\ attempt /\ ~stop /\ ~claim /\ started /\ accepted

============================================================
