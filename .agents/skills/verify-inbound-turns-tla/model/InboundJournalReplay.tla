-------------------- MODULE InboundJournalReplay --------------------
(*
* Sync commit: 6e2795e2
* her/src/inbound.rs:1605,1767,1851,2064,2635. Each writer action is one transaction.
* her/src/live_bridge.rs:497,538,617,877. Project one conversation onto journal sequence.
* Key 2 is a minted admission. Key 3 lacks an admission. Key 1 is redelivered once.
* History variables terminal and needed survive deletion. Age advances at the prune cut.
*)
EXTENDS Naturals

VARIABLES phase, saved, rows, revision, busy, duplicate, crash, returned, cut, pick, key, rights, terminal, needed, scheduled, rechecked, policy, transient
vars == <<phase, saved, rows, revision, busy, duplicate, crash, returned, cut, pick, key, rights, terminal, needed, scheduled, rechecked, policy, transient>>

Ids == 1..3
Stages == {"absent","received","processing","interrupted","handled"}
Grants == {"learn","media"}
Original(i) == CASE i = 1 -> Grants [] i = 2 -> {"learn"} [] OTHER -> {}
Pending == {i \in Ids : rows[i] = "received"}
Eligible == {i \in Pending : cut = 0 \/ i < cut}
First(S) == CHOOSE i \in S : \A j \in S : i <= j
Interrupted == {i \in Ids : rows[i] = "interrupted"}
Idle == phase = "scan" /\ ~scheduled

Init ==
    /\ phase = "save"
    /\ saved = 0
    /\ rows = [i \in Ids |-> "absent"]
    /\ revision = 1
    /\ busy = FALSE
    /\ duplicate = FALSE
    /\ crash = FALSE
    /\ returned = FALSE
    /\ cut = 0
    /\ pick = 0
    /\ key = 0
    /\ rights = {}
    /\ terminal = {}
    /\ needed = {}
    /\ scheduled = FALSE
    /\ rechecked = FALSE
    /\ policy = [i \in Ids |-> {}]
    /\ transient = FALSE

Busy ==
    /\ phase = "save"
    /\ ~busy
    /\ busy' = TRUE
    /\ scheduled' = scheduled
    /\ UNCHANGED <<phase, saved, rows, revision, duplicate, crash, returned, cut, pick, key, rights, terminal, needed, rechecked, policy, transient>>

\* record_inner stores the policy represented by Original(i) alongside each key.
Record ==
    /\ phase = "save"
    /\ saved' = saved + 1
    /\ rows' = [rows EXCEPT ![saved + 1] = "received"]
    /\ needed' = needed \cup {saved + 1}
    /\ phase' = IF saved = 2 THEN "scan" ELSE "save"
    /\ policy' = [policy EXCEPT ![saved + 1] = Original(saved + 1)]
    /\ UNCHANGED <<revision, busy, duplicate, crash, returned, cut, pick, key, rights, terminal, scheduled, rechecked, transient>>

Duplicate ==
    /\ saved > 0
    /\ ~duplicate
    /\ phase # "recover"
    /\ duplicate' = TRUE
    /\ rows' = IF rows[1] = "absent" THEN [rows EXCEPT ![1] = "received"] ELSE rows
    /\ policy' = IF rows[1] = "absent" THEN [policy EXCEPT ![1] = Original(1)] ELSE policy
    /\ UNCHANGED <<phase, saved, revision, busy, crash, returned, cut, pick, key, rights, terminal, needed, scheduled, rechecked, transient>>

\* inbound.rs:1724 successful journal commit only. The mode file is published first.
PublishMode ==
    /\ Idle
    /\ revision = 1
    /\ revision' = 2
    /\ rows' = [i \in Ids |-> IF i \in Pending THEN "handled" ELSE rows[i]]
    /\ terminal' = terminal \cup Pending
    /\ needed' = needed \ Pending
    /\ UNCHANGED <<phase, saved, busy, duplicate, crash, returned, cut, pick, key, rights, scheduled, rechecked, policy, transient>>

\* cut encodes the first unavailable validation in this scan, zero for none.
Reconnect ==
    /\ Idle
    /\ Pending # {}
    /\ phase' = "filter"
    /\ cut' \in Pending \cup {0}
    /\ UNCHANGED <<saved, rows, revision, busy, duplicate, crash, returned, pick, key, rights, terminal, needed, scheduled, rechecked, policy, transient>>

Defer ==
    /\ phase = "filter"
    /\ Eligible = {}
    /\ phase' = "scan"
    /\ pick' = 0
    /\ key' = 0
    /\ rights' = {}
    /\ cut' = 0
    /\ UNCHANGED <<saved, rows, revision, busy, duplicate, crash, returned, terminal, needed, scheduled, rechecked, policy, transient>>

Select ==
    /\ phase = "filter"
    /\ Eligible # {}
    /\ pick' = First(Eligible)
    /\ phase' = "check"
    /\ UNCHANGED <<saved, rows, revision, busy, duplicate, crash, returned, cut, key, rights, terminal, needed, scheduled, rechecked, policy, transient>>

\* next_replay_admitted:856 retains the entry. The next ordered scan projects its retry.
Park ==
    /\ phase = "check"
    /\ ~transient
    /\ transient' = TRUE
    /\ phase' = "scan"
    /\ cut' = 0
    /\ pick' = 0
    /\ UNCHANGED <<saved, rows, revision, busy, duplicate, crash, returned, key, rights, terminal, needed, scheduled, rechecked, policy>>

Validate ==
    /\ phase = "check"
    /\ rows[pick] = "received"
    /\ rechecked' = TRUE
    /\ phase' = "bind"
    /\ rights' = policy[pick] \cap {"learn"}
    /\ UNCHANGED <<saved, rows, revision, busy, duplicate, crash, returned, cut, pick, key, terminal, needed, scheduled, policy, transient>>

Bind ==
    /\ phase = "bind"
    /\ rechecked
    /\ key' = pick
    /\ phase' = "media"
    /\ UNCHANGED <<saved, rows, revision, busy, duplicate, crash, returned, cut, pick, rights, terminal, needed, scheduled, rechecked, policy, transient>>

ReadPolicy ==
    /\ phase = "media"
    /\ rights' = rights \cup (policy[pick] \cap {"media"})
    /\ phase' = "queue"
    /\ UNCHANGED <<saved, rows, revision, busy, duplicate, crash, returned, cut, pick, key, terminal, needed, scheduled, rechecked, policy, transient>>

Dispatch ==
    /\ phase = "queue"
    /\ scheduled' = TRUE
    /\ phase' = "worker"
    /\ UNCHANGED <<saved, rows, revision, busy, duplicate, crash, returned, cut, pick, key, rights, terminal, needed, rechecked, policy, transient>>

Process ==
    /\ phase = "worker"
    /\ rows' = [rows EXCEPT ![pick] = "processing"]
    /\ phase' = "run"
    /\ UNCHANGED <<saved, revision, busy, duplicate, crash, returned, cut, pick, key, rights, terminal, needed, scheduled, rechecked, policy, transient>>

Requeue ==
    /\ phase = "run"
    /\ ~returned
    /\ rows' = [rows EXCEPT ![pick] = "received"]
    /\ phase' = "scan"
    /\ returned' = TRUE
    /\ scheduled' = FALSE
    /\ pick' = 0
    /\ key' = 0
    /\ rights' = {}
    /\ cut' = 0
    /\ rechecked' = FALSE
    /\ UNCHANGED <<saved, revision, busy, duplicate, crash, terminal, needed, policy, transient>>

Finish ==
    /\ phase = "run"
    /\ rows' = [rows EXCEPT ![pick] = "handled"]
    /\ terminal' = terminal \cup {pick}
    /\ needed' = needed \ {pick}
    /\ phase' = "scan"
    /\ scheduled' = FALSE
    /\ pick' = 0
    /\ key' = 0
    /\ rights' = {}
    /\ cut' = 0
    /\ rechecked' = FALSE
    /\ UNCHANGED <<saved, revision, busy, duplicate, crash, returned, policy, transient>>

Crash ==
    /\ phase \in {"scan","worker","run"}
    /\ ~crash
    /\ crash' = TRUE
    /\ scheduled' = FALSE
    /\ phase' = "recover"
    /\ key' = 0
    /\ pick' = 0
    /\ cut' = 0
    /\ rights' = {}
    /\ rechecked' = FALSE
    /\ UNCHANGED <<saved, rows, revision, busy, duplicate, returned, terminal, needed, policy, transient>>

Interrupt ==
    /\ phase = "recover"
    /\ rows' = [i \in Ids |-> IF rows[i] = "processing" THEN "interrupted" ELSE rows[i]]
    /\ phase' = "scan"
    /\ UNCHANGED <<saved, revision, busy, duplicate, crash, returned, cut, pick, key, rights, terminal, needed, scheduled, rechecked, policy, transient>>

HandBack ==
    /\ Idle
    /\ Interrupted # {}
    /\ revision = 1 \/ 3 \in Interrupted
    /\ rows' = [i \in Ids |-> IF rows[i] = "interrupted" THEN "received" ELSE rows[i]]
    /\ UNCHANGED <<phase, saved, revision, busy, duplicate, crash, returned, cut, pick, key, rights, terminal, needed, scheduled, rechecked, policy, transient>>

RetireOrphan ==
    /\ Idle
    /\ revision = 2
    /\ Interrupted # {}
    /\ 3 \notin Interrupted
    /\ rows' = [i \in Ids |-> IF i \in Interrupted THEN "handled" ELSE rows[i]]
    /\ needed' = needed \ Interrupted
    /\ terminal' = terminal \cup Interrupted
    /\ UNCHANGED <<phase, saved, revision, busy, duplicate, crash, returned, cut, pick, key, rights, scheduled, rechecked, policy, transient>>

\* An orphan may still be deferred by turn_recovery.rs:1154.
Prune ==
    /\ Idle
    /\ phase' = "aged"
    /\ rows' = [i \in Ids |-> IF rows[i] \in {"handled","interrupted"} THEN "absent" ELSE rows[i]]
    /\ policy' = [i \in Ids |-> IF rows[i] \in {"handled","interrupted"} THEN {} ELSE policy[i]]
    /\ UNCHANGED <<saved, revision, busy, duplicate, crash, returned, cut, pick, key, rights, terminal, needed, scheduled, rechecked, transient>>

Done == phase = "aged" /\ duplicate /\ UNCHANGED vars

Next ==
    \/ Busy
    \/ Record
    \/ Duplicate
    \/ PublishMode
    \/ Reconnect
    \/ Defer
    \/ Select
    \/ Park
    \/ Validate
    \/ Bind
    \/ ReadPolicy
    \/ Dispatch
    \/ Process
    \/ Requeue
    \/ Finish
    \/ Crash
    \/ Interrupt
    \/ HandBack
    \/ RetireOrphan
    \/ Prune
    \/ Done

Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ phase \in {"save","scan","filter","check","bind","media","queue","worker","run","recover","aged"}
    /\ saved \in 0..3
    /\ rows \in [Ids -> Stages]
    /\ revision \in 1..2
    /\ busy \in BOOLEAN
    /\ duplicate \in BOOLEAN
    /\ crash \in BOOLEAN
    /\ returned \in BOOLEAN
    /\ cut \in 0..3
    /\ pick \in 0..3
    /\ key \in 0..4
    /\ rights \in SUBSET Grants
    /\ terminal \in SUBSET Ids
    /\ needed \in SUBSET Ids
    /\ scheduled \in BOOLEAN
    /\ rechecked \in BOOLEAN
    /\ policy \in [Ids -> SUBSET Grants]
    /\ transient \in BOOLEAN

DurableBeforeScheduling == scheduled => pick \in {i \in needed : rows[i] \in {"received","processing"}}

StableIdentity == scheduled => key = pick

OrderedRecovery == scheduled => (cut = 0 \/ pick < cut) /\ (\A j \in Pending : j >= pick)

OriginalAdmissionPreserved == scheduled => rechecked /\ rights \subseteq Original(pick)

TerminalRowsStayTerminal == \A i \in terminal : rows[i] \in {"handled","absent"}

RetentionProtectsLiveWork == \A i \in needed : rows[i] # "absent"

============================================================
