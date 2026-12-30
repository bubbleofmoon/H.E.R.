-------------------- MODULE InboundGapRecovery --------------------
(*
* Sync commit: 6e2795e2
* her/src/inbound.rs:2799,2905,2958,2991. Both pages repeat one in-window event.
* Page two may reach a pre-window boundary. The private gap never supports history.
* RecoveryGuard is process-local. Notice state projects the private window only.
*)
EXTENDS Naturals, FiniteSets

VARIABLES phase, owners, used, page, failed, evidence, status, ready, blank, live, copies, wake, visible, notice, dropped, verified, stage
vars == <<phase, owners, used, page, failed, evidence, status, ready, blank, live, copies, wake, visible, notice, dropped, verified, stage>>

Workers == {"first","second"}
Inserted == IF copies = 0 \/ blank THEN copies + 1 ELSE copies
Complete == evidence = "covered" /\ ~dropped

Init ==
    /\ phase = "offline"
    /\ owners = {}
    /\ used = {}
    /\ page = 1
    /\ failed = {}
    /\ evidence = "none"
    /\ status = "none"
    /\ ready = FALSE
    /\ blank \in BOOLEAN
    /\ live = FALSE
    /\ copies = 0
    /\ wake = FALSE
    /\ visible = {}
    /\ notice = "pending"
    /\ dropped = FALSE
    /\ verified = FALSE
    /\ stage = "absent"

Open ==
    /\ phase = "offline"
    /\ phase' = "idle"
    /\ status' = "open"
    /\ visible' = {1,2}
    /\ ready' = TRUE
    /\ UNCHANGED <<owners, used, page, failed, evidence, blank, live, copies, wake, notice, dropped, verified, stage>>

\* A losing CAS leaves state unchanged.
Acquire(w) ==
    /\ phase # "offline"
    /\ w \notin used
    /\ Cardinality(owners) = 0
    /\ owners' = owners \cup {w}
    /\ used' = used \cup {w}
    /\ phase' = "select"
    /\ UNCHANGED <<page, failed, evidence, status, ready, blank, live, copies, wake, visible, notice, dropped, verified, stage>>

Select ==
    /\ phase = "select"
    /\ phase' = IF ready THEN "fetch" ELSE "release"
    /\ page' = IF ready THEN 1 ELSE page
    /\ dropped' = IF ready THEN FALSE ELSE dropped
    /\ UNCHANGED <<owners, used, failed, evidence, status, ready, blank, live, copies, wake, visible, notice, verified, stage>>

Reset ==
    /\ status = "unknown"
    /\ ~ready
    /\ used # Workers
    /\ ready' = TRUE
    /\ UNCHANGED <<phase, owners, used, page, failed, evidence, status, blank, live, copies, wake, visible, notice, dropped, verified, stage>>

Fetch ==
    /\ phase = "fetch"
    /\ evidence' \in (IF page = 1 THEN {"cursor","stalled"} ELSE {"covered","stalled"})
    /\ phase' = "record"
    /\ dropped' \in (IF dropped THEN {TRUE} ELSE BOOLEAN)
    /\ UNCHANGED <<owners, used, page, failed, status, ready, blank, live, copies, wake, visible, notice, verified, stage>>

Unavailable ==
    /\ phase = "fetch"
    /\ page \notin failed
    /\ failed' = failed \cup {page}
    /\ phase' = "result"
    /\ evidence' = "error"
    /\ verified' = FALSE
    /\ UNCHANGED <<owners, used, page, status, ready, blank, live, copies, wake, visible, notice, dropped, stage>>

Backfill ==
    /\ phase = "record"
    /\ copies' = Inserted
    /\ wake' = wake
    /\ phase' = "judge"
    /\ stage' = IF Inserted > copies THEN "backfilled" ELSE stage
    /\ UNCHANGED <<owners, used, page, failed, evidence, status, ready, blank, live, visible, notice, dropped, verified>>

Live ==
    /\ phase # "offline"
    /\ ~live
    /\ live' = TRUE
    /\ copies' = Inserted
    /\ stage' = IF Inserted > copies THEN "received" ELSE stage
    /\ UNCHANGED <<phase, owners, used, page, failed, evidence, status, ready, blank, wake, visible, notice, dropped, verified>>

Inspect ==
    /\ phase = "judge"
    /\ phase' = IF evidence = "cursor" THEN "fetch" ELSE "result"
    /\ page' = IF evidence = "cursor" THEN 2 ELSE page
    /\ verified' = Complete
    /\ UNCHANGED <<owners, used, failed, evidence, status, ready, blank, live, copies, wake, visible, notice, dropped, stage>>

Commit ==
    /\ phase = "result"
    /\ status' = IF verified THEN "recovered" ELSE "unknown"
    /\ ready' = FALSE
    /\ visible' = IF verified THEN {2} ELSE visible
    /\ phase' = "release"
    /\ UNCHANGED <<owners, used, page, failed, evidence, blank, live, copies, wake, notice, dropped, verified, stage>>

Release ==
    /\ phase = "release"
    /\ owners' = {}
    /\ phase' = "idle"
    /\ UNCHANGED <<used, page, failed, evidence, status, ready, blank, live, copies, wake, visible, notice, dropped, verified, stage>>

Claim ==
    /\ phase # "offline"
    /\ notice = "pending"
    /\ notice' = "queued"
    /\ UNCHANGED <<phase, owners, used, page, failed, evidence, status, ready, blank, live, copies, wake, visible, dropped, verified, stage>>

RecoverQueued ==
    /\ phase = "idle"
    /\ notice = "queued"
    /\ notice' = "pending"
    /\ UNCHANGED <<phase, owners, used, page, failed, evidence, status, ready, blank, live, copies, wake, visible, dropped, verified, stage>>

BeginNotice ==
    /\ notice = "queued"
    /\ notice' = "unknown"
    /\ UNCHANGED <<phase, owners, used, page, failed, evidence, status, ready, blank, live, copies, wake, visible, dropped, verified, stage>>

RetryNotice ==
    /\ notice = "unknown"
    /\ notice' = "pending"
    /\ UNCHANGED <<phase, owners, used, page, failed, evidence, status, ready, blank, live, copies, wake, visible, dropped, verified, stage>>

Confirm ==
    /\ notice = "unknown"
    /\ notice' = "sent"
    /\ visible' = visible
    /\ UNCHANGED <<phase, owners, used, page, failed, evidence, status, ready, blank, live, copies, wake, dropped, verified, stage>>

\* uncertain represents unchanged unknown storage after save_gap_notice_outcome returns.
Unknown ==
    /\ notice = "unknown"
    /\ notice' = "uncertain"
    /\ UNCHANGED <<phase, owners, used, page, failed, evidence, status, ready, blank, live, copies, wake, visible, dropped, verified, stage>>

Done == phase = "idle" /\ used = Workers /\ live /\ notice \in {"uncertain","sent"} /\ UNCHANGED vars

Next ==
    \/ Open
    \/ \E w \in Workers : Acquire(w)
    \/ Select
    \/ Reset
    \/ Fetch
    \/ Unavailable
    \/ Backfill
    \/ Live
    \/ Inspect
    \/ Commit
    \/ Release
    \/ Claim
    \/ RecoverQueued
    \/ BeginNotice
    \/ RetryNotice
    \/ Confirm
    \/ Unknown
    \/ Done

Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ phase \in {"offline","idle","select","fetch","record","judge","result","release"}
    /\ owners \in SUBSET Workers
    /\ used \in SUBSET Workers
    /\ page \in 1..2
    /\ failed \in SUBSET (1..2)
    /\ evidence \in {"none","cursor","covered","stalled","error"}
    /\ status \in {"none","open","unknown","recovered"}
    /\ ready \in BOOLEAN
    /\ blank \in BOOLEAN
    /\ live \in BOOLEAN
    /\ copies \in 0..6
    /\ wake \in BOOLEAN
    /\ visible \in SUBSET (1..2)
    /\ notice \in {"pending","queued","unknown","sent","uncertain"}
    /\ dropped \in BOOLEAN
    /\ verified \in BOOLEAN
    /\ stage \in {"absent","received","backfilled"}

NoBackfillWake == ~wake /\ (~live /\ copies > 0 => stage = "backfilled")

NoFalseClosure == status = "recovered" => evidence = "covered" /\ page = 2 /\ ~dropped

NoDuplicateHistory == copies <= 1

RetryClaimsExclusive == Cardinality(owners) <= 1

GapEvidenceRetained == phase # "offline" => 2 \in visible /\ (status # "recovered" => 1 \in visible)

============================================================
