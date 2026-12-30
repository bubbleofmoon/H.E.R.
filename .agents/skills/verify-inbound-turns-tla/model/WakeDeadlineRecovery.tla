-------------------- MODULE WakeDeadlineRecovery --------------------
(*
* Sync commit: 6e2795e2
* her/src/wake_sm.rs:787,997. A is the claim, B a later finite setting.
* her/src/reserved2.rs:14,632,1074. Hub retry survives error in process.
* her/src/turn_recovery.rs:567,623,1336. Startup excludes live turns.
* Elapsed redraws a fresh sleep after ordinary consumption.
* The retired case presents a stale terminal claim to an already retired config.
* Reply checks are independent of sleep. Times 1 and 2 are distinct.
*)
EXTENDS Naturals

VARIABLES kind, phase, epoch, expected, deadline, retired, newConfig, found, pending, failed, staleWrite, timer, cancel, changed, captured
vars == <<kind, phase, epoch, expected, deadline, retired, newConfig, found, pending, failed, staleWrite, timer, cancel, changed, captured>>

Kinds == {"hub","terminal","expired","elapsed","retired","observation"}
Future == kind \in {"hub","terminal"}
SameToken == expected = epoch
Writable == SameToken /\ ~newConfig /\ deadline = "none" /\ ~retired
Restore == IF found /\ Future THEN "A" ELSE "default"
DueToRetire == ~newConfig /\ deadline \in {"A","none"}

Init ==
    /\ kind \in Kinds
    /\ phase = IF kind = "terminal" THEN "consume" ELSE "pending"
    /\ epoch = 1
    /\ expected = 0
    /\ deadline \in (CASE kind = "terminal" -> {"A"} [] kind = "expired" -> {"A","none"} [] OTHER -> {"none"})
    /\ retired = (kind = "retired")
    /\ newConfig = FALSE
    /\ found = FALSE
    /\ pending = TRUE
    /\ failed = FALSE
    /\ staleWrite = FALSE
    /\ timer = 1
    /\ cancel = "view"
    /\ changed = FALSE
    /\ captured = FALSE

\* The durable terminal scenario starts with a recorded claim and the dispatch token.
Consume ==
    /\ phase = "consume"
    /\ deadline' = "none"
    /\ phase' = "pending"
    /\ UNCHANGED <<kind, epoch, expected, retired, newConfig, found, pending, failed, staleWrite, timer, cancel, changed, captured>>

Rotate ==
    /\ phase \in {"pending","read","history","write"}
    /\ epoch = 1
    /\ epoch' = 2
    /\ UNCHANGED <<kind, phase, expected, deadline, retired, newConfig, found, pending, failed, staleWrite, timer, cancel, changed, captured>>

Replace ==
    /\ phase \in {"pending","read","history","write"}
    /\ ~newConfig
    /\ newConfig' = TRUE
    /\ deadline' = "B"
    /\ retired' = FALSE
    /\ UNCHANGED <<kind, phase, epoch, expected, found, pending, failed, staleWrite, timer, cancel, changed, captured>>

ReadToken ==
    /\ phase = "pending"
    /\ pending
    /\ kind # "expired"
    /\ expected' = epoch
    /\ phase' = "read"
    /\ UNCHANGED <<kind, epoch, deadline, retired, newConfig, found, pending, failed, staleWrite, timer, cancel, changed, captured>>

ReadHistory ==
    /\ phase = "read"
    /\ captured' = (expected = 1)
    /\ phase' = "history"
    /\ UNCHANGED <<kind, epoch, expected, deadline, retired, newConfig, found, pending, failed, staleWrite, timer, cancel, changed>>

\* An unrelated rotation has no owned repair marker in this sample.
FindClaim ==
    /\ phase = "history"
    /\ found' = (captured /\ kind # "observation")
    /\ phase' = IF expected = 1 THEN "write" ELSE "done"
    /\ pending' = (expected = 1)
    /\ UNCHANGED <<kind, epoch, expected, deadline, retired, newConfig, failed, staleWrite, timer, cancel, changed, captured>>

StoreError ==
    /\ phase \in {"pending","history","write"}
    /\ pending
    /\ ~failed
    /\ failed' = TRUE
    /\ phase' = "pending"
    /\ pending' = TRUE
    /\ expected' = 0
    /\ found' = FALSE
    /\ captured' = FALSE
    /\ UNCHANGED <<kind, epoch, deadline, retired, newConfig, staleWrite, timer, cancel, changed>>

\* clear_deadline still checks confirmation and ownership of the wake and deadline.
Retire ==
    /\ phase = "pending"
    /\ kind = "expired"
    /\ pending
    /\ retired' = IF DueToRetire THEN TRUE ELSE retired
    /\ deadline' = IF DueToRetire THEN "none" ELSE deadline
    /\ phase' = "done"
    /\ pending' = FALSE
    /\ UNCHANGED <<kind, epoch, expected, newConfig, found, failed, staleWrite, timer, cancel, changed, captured>>

\* Only the original generation can restore this unmarked claim.
Repair ==
    /\ phase = "write"
    /\ deadline' = IF Writable THEN Restore ELSE deadline
    /\ staleWrite' = (Writable /\ epoch # 1)
    /\ phase' = "done"
    /\ pending' = FALSE
    /\ UNCHANGED <<kind, epoch, expected, retired, newConfig, found, failed, timer, cancel, changed, captured>>

Observe ==
    /\ cancel = "view"
    /\ cancel' = "seen"
    /\ UNCHANGED <<kind, phase, epoch, expected, deadline, retired, newConfig, found, pending, failed, staleWrite, timer, changed, captured>>

Queue ==
    /\ cancel = "seen"
    /\ cancel' = "queued"
    /\ UNCHANGED <<kind, phase, epoch, expected, deadline, retired, newConfig, found, pending, failed, staleWrite, timer, changed, captured>>

Reschedule ==
    /\ ~changed
    /\ cancel \in {"view","seen","queued"}
    /\ changed' = TRUE
    /\ timer' = 2
    /\ UNCHANGED <<kind, phase, epoch, expected, deadline, retired, newConfig, found, pending, failed, staleWrite, cancel, captured>>

Take ==
    /\ cancel = "queued"
    /\ cancel' = "taken"
    /\ UNCHANGED <<kind, phase, epoch, expected, deadline, retired, newConfig, found, pending, failed, staleWrite, timer, changed, captured>>

Apply ==
    /\ cancel = "taken"
    /\ timer' = IF timer = 1 THEN 0 ELSE timer
    /\ cancel' = "done"
    /\ UNCHANGED <<kind, phase, epoch, expected, deadline, retired, newConfig, found, pending, failed, staleWrite, changed, captured>>

Done == phase = "done" /\ cancel = "done" /\ UNCHANGED vars

Next ==
    \/ Consume
    \/ Rotate
    \/ Replace
    \/ ReadToken
    \/ ReadHistory
    \/ FindClaim
    \/ StoreError
    \/ Retire
    \/ Repair
    \/ Observe
    \/ Queue
    \/ Reschedule
    \/ Take
    \/ Apply
    \/ Done

Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ kind \in Kinds
    /\ phase \in {"consume","pending","read","history","write","done"}
    /\ epoch \in 1..2
    /\ expected \in 0..2
    /\ deadline \in {"none","A","B","default"}
    /\ retired \in BOOLEAN
    /\ newConfig \in BOOLEAN
    /\ found \in BOOLEAN
    /\ pending \in BOOLEAN
    /\ failed \in BOOLEAN
    /\ staleWrite \in BOOLEAN
    /\ timer \in 0..2
    /\ cancel \in {"view","seen","queued","taken","done"}
    /\ changed \in BOOLEAN
    /\ captured \in BOOLEAN

RetiredDeadlineNeverReturns == (retired => deadline = "none") /\ (kind \in {"expired","elapsed"} /\ phase = "done" => deadline # "A")

FutureDeadlinePreserved == phase = "done" /\ Future /\ epoch = 1 /\ ~newConfig => deadline = "A"

ReplacementWins == newConfig => deadline = "B"

GenerationScopedRepair == ~staleWrite

CancelTargetsObservedTimer == changed => timer = 2

RepairBeforeFinalLoss == failed /\ phase # "done" => pending

============================================================
