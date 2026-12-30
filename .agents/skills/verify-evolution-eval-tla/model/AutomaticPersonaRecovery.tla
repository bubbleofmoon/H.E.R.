---- MODULE AutomaticPersonaRecovery ----
(*
 * Sync commit: 99c66fd0
 * Automatic persona edits and receipt recovery
 *)
EXTENDS Naturals

VARIABLES row, gate, base, cited, pause, pauseLog, seed, writer, phase, receipt, allApplied, permitted,
      fresh, exact, missing, reviewed
vars == <<row, gate, base, cited, pause, pauseLog, seed, writer, phase, receipt, allApplied, permitted,
      fresh, exact, missing, reviewed>>

P == 1..2
Rows == {"new","checked","admitted","approved","verifying","publishing","review","applied","inactive"}
Verdicts == {"none","pass","veto","error","lost"}
Free == writer = 0
Claims == {i \in P : row[i] = "publishing"}
Eligible(i) == row[i] = "verifying" /\ gate[i] \in {"pass","veto"}
Terminal == Free /\ (\A i \in P : row[i] \in {"review","applied","inactive"})
\* Each i denotes a distinct immutable proposal, with its own evidence and gate.
\* Both submitters read the initial auto base. Only i=1 cites untagged evidence
\* from a second conversation. The other has an explicit persona stamp.

Init ==
    /\ row = [i \in P |-> "new"]
    /\ gate = [i \in P |-> "none"]
    /\ base = "original"
    /\ cited = TRUE
    /\ pause = FALSE
    /\ pauseLog = "none"
    /\ seed = FALSE
    /\ writer = 0
    /\ phase = "free"
    /\ receipt = 0
    /\ allApplied = [i \in P |-> 0]
    /\ permitted = TRUE
    /\ fresh = TRUE
    /\ exact = TRUE
    /\ missing = {}
    /\ reviewed = <<0,"none">>

VerifyEvidence ==
    \E i \in P:
        /\ row[i] = "new"
        /\ row' = [row EXCEPT ![i] = "checked"]
        /\ UNCHANGED <<gate, base, cited, pause, pauseLog, seed, writer, phase, receipt, allApplied,
              permitted, fresh, exact, missing, reviewed>>

Preflight ==
    \E i \in P:
        /\ Free /\ row[i] = "checked" /\ ~pause
        /\ row' = [row EXCEPT ![i] = "admitted"]
        /\ UNCHANGED <<gate, base, cited, pause, pauseLog, seed, writer, phase, receipt, allApplied,
              permitted, fresh, exact, missing, reviewed>>

Checker ==
    \E i \in P:
        /\ row[i] = "admitted"
        /\ row' = [row EXCEPT ![i] = "approved"]
        /\ UNCHANGED <<gate, base, cited, pause, pauseLog, seed, writer, phase, receipt, allApplied,
              permitted, fresh, exact, missing, reviewed>>

QueueEarly ==
    \E i \in P:
        /\ Free
        /\ ((row[i] = "checked" /\ pause) \/ row[i] = "admitted")
        /\ row' = [row EXCEPT ![i] = "review"]
        /\ UNCHANGED <<gate, base, cited, pause, pauseLog, seed, writer, phase, receipt, allApplied,
              permitted, fresh, exact, missing, reviewed>>

\* Distinct successful insertions: i=1 uses a fresh key, i=2 omits it.
\* A duplicate key cannot insert. A retry may hand the original back.
RetryKey ==
    /\ Free /\ row[1] = "verifying"
    /\ row' = [row EXCEPT ![1] = "review"]
    /\ UNCHANGED <<gate, base, cited, pause, pauseLog, seed, writer, phase, receipt, allApplied, permitted,
          fresh, exact, missing, reviewed>>

Insert ==
    \E i \in P:
        /\ Free
        /\ row[i] = "approved"
        /\ row' = [row EXCEPT ![i] = "verifying"]
        /\ UNCHANGED <<gate, base, cited, pause, pauseLog, seed, writer, phase, receipt, allApplied,
              permitted, fresh, exact, missing, reviewed>>

Evaluate ==
    \E i \in P, g \in {"pass","veto","error"}:
        /\ row[i] = "verifying" /\ gate[i] = "none"
        /\ gate' = [gate EXCEPT ![i] = g]
        /\ missing' = IF g = "error" THEN missing \cup {i} ELSE missing
        /\ UNCHANGED <<row, base, cited, pause, pauseLog, seed, writer, phase, receipt, allApplied,
              permitted, fresh, exact, reviewed>>

Interrupt ==
    \E i \in P:
        /\ Free /\ Eligible(i)
        /\ gate' = [gate EXCEPT ![i] = "lost"]
        /\ UNCHANGED <<row, base, cited, pause, pauseLog, seed, writer, phase, receipt, allApplied,
              permitted, fresh, exact, missing, reviewed>>

HandBack ==
    \E i \in P:
        /\ Free /\ row[i] = "verifying"
        /\ (gate[i] = "error" \/ (Eligible(i) /\ (base # "original" \/ pause)))
        /\ row' = [row EXCEPT ![i] = ("review")]
        /\ UNCHANGED <<gate, base, cited, pause, pauseLog, seed, writer, phase, receipt, allApplied,
              permitted, fresh, exact, missing, reviewed>>

ReassignEvidence ==
    /\ Free /\ cited
    /\ cited' = FALSE
    /\ UNCHANGED <<row, gate, base, pause, pauseLog, seed, writer, phase, receipt, allApplied, permitted,
          fresh, exact, missing, reviewed>>

OwnerChange ==
    \E b \in {"off","reselected"}:
        /\ Free /\ base = "original"
        /\ base' = b
        /\ UNCHANGED <<row, gate, cited, pause, pauseLog, seed, writer, phase, receipt, allApplied,
              permitted, fresh, exact, missing, reviewed>>

Pause ==
    \E i \in P:
        /\ Free /\ Claims = {} /\ Eligible(i) /\ base = "original"
        /\ ~pause /\ pauseLog # "resumed"
        /\ pause' = TRUE
        /\ pauseLog' = "raised"
        /\ row' = [row EXCEPT ![i] = "review"]
        /\ UNCHANGED <<gate, base, cited, seed, writer, phase, receipt, allApplied, permitted, fresh, exact,
              missing, reviewed>>

Resume ==
    /\ Free /\ pause /\ pauseLog # "resumed"
    /\ pause' = FALSE
    /\ pauseLog' = "resumed"
    /\ UNCHANGED <<row, gate, base, cited, seed, writer, phase, receipt, allApplied, permitted, fresh, exact,
          missing, reviewed>>

TakeWriter ==
    \E i \in P:
        /\ Free /\ Claims = {} /\ Eligible(i)
        /\ receipt = 0 /\ (base # "off")
        /\ base \in {"original","off"} /\ ~pause
        /\ writer' = i
        /\ phase' = "guarded"
        /\ UNCHANGED <<row, gate, base, cited, pause, pauseLog, seed, receipt, allApplied, permitted, fresh,
              exact, missing, reviewed>>

Seed ==
    /\ phase = "guarded" /\ ~seed
    /\ seed' = TRUE
    /\ UNCHANGED <<row, gate, base, cited, pause, pauseLog, writer, phase, receipt, allApplied, permitted,
          fresh, exact, missing, reviewed>>

Reserve ==
    /\ phase = "guarded" /\ seed
    /\ Eligible(writer) /\ ~pause
    /\ row' = [row EXCEPT ![writer] = "publishing"]
    /\ phase' = "reserved"
    /\ UNCHANGED <<gate, base, cited, pause, pauseLog, seed, writer, receipt, allApplied, permitted, fresh,
          exact, missing, reviewed>>

Publish ==
    /\ phase = "reserved"
    /\ receipt' = writer
    /\ base' = IF gate[writer] = "pass" THEN "changed" ELSE base
    /\ allApplied' = [allApplied EXCEPT ![writer] = @ + (IF base' = "changed" THEN 1 ELSE 0)]
    /\ permitted' = (permitted /\ base # "off" /\ ~pause)
    /\ fresh' = (fresh /\ receipt' = writer /\ base = "original" /\ (writer = 2 \/ cited) /\ row[writer] = "publishing")
    /\ phase' = "visible"
    /\ UNCHANGED <<row, gate, cited, pause, pauseLog, seed, writer, exact, missing, reviewed>>

Crash ==
    /\ ~Free
    /\ gate' = IF phase = "guarded" THEN [gate EXCEPT ![writer] = "lost"] ELSE gate
    /\ writer' = 0
    /\ phase' = "free"
    /\ UNCHANGED <<row, base, cited, pause, pauseLog, seed, receipt, allApplied, permitted, fresh, exact,
          missing, reviewed>>

Finalize ==
    /\ phase = "visible"
    /\ row' = [row EXCEPT ![writer] = IF gate[writer] = "pass" THEN "applied" ELSE "inactive"]
    /\ writer' = 0
    /\ phase' = "free"
    /\ UNCHANGED <<gate, base, cited, pause, pauseLog, seed, receipt, allApplied, permitted, fresh, exact,
          missing, reviewed>>

ReadRecovery ==
    \E i \in P:
        /\ Free /\ row[i] \in {"verifying","publishing"}
        /\ reviewed' = <<i,row[i]>>
        /\ UNCHANGED <<row, gate, base, cited, pause, pauseLog, seed, writer, phase, receipt, allApplied,
              permitted, fresh, exact, missing>>

SyncClaim ==
    \E i \in P:
        /\ Free /\ row[i] = "publishing" /\ reviewed = <<i,"publishing">>
        /\ writer' = i
        /\ phase' = "synced"
        /\ UNCHANGED <<row, gate, base, cited, pause, pauseLog, seed, receipt, allApplied, permitted, fresh,
              exact, missing, reviewed>>

Recover ==
    \E i \in P:
        /\ ((Free /\ row[i] = "verifying") \/ (phase = "synced" /\ writer = i /\ row[i] = "publishing"))
        /\ writer' = 0
        /\ phase' = "free"
        /\ (reviewed = <<i,row[i]>>)
        /\ reviewed' = <<0,"none">>
        /\ allApplied' = allApplied
        /\ exact' = (exact /\ reviewed = <<i,row[i]>>)
        /\ row' = [row EXCEPT ![i] = IF row[i] = "verifying" \/ receipt # i THEN "review" ELSE IF gate[i] = "pass" THEN "applied" ELSE "inactive"]
        /\ UNCHANGED <<gate, base, cited, pause, pauseLog, seed, receipt, permitted, fresh, missing>>

Done == (Terminal) /\ UNCHANGED vars

Next ==
    \/ VerifyEvidence
    \/ Preflight
    \/ Checker
    \/ QueueEarly
    \/ RetryKey
    \/ Insert
    \/ Evaluate
    \/ Interrupt
    \/ HandBack
    \/ ReassignEvidence
    \/ OwnerChange
    \/ Pause
    \/ Resume
    \/ TakeWriter
    \/ Seed
    \/ Reserve
    \/ Publish
    \/ Crash
    \/ Finalize
    \/ ReadRecovery
    \/ SyncClaim
    \/ Recover
    \/ Done

Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ row \in [P -> Rows] /\ gate \in [P -> Verdicts]
    /\ base \in {"original","off","reselected","changed"}
    /\ cited \in BOOLEAN /\ pause \in BOOLEAN /\ pauseLog \in {"none","raised","resumed"} /\ seed \in BOOLEAN
    /\ writer \in 0..2 /\ receipt \in 0..2
    /\ phase \in {"free","guarded","reserved","visible","synced"}
    /\ allApplied \in [P -> 0..2] /\ missing \subseteq P
    /\ reviewed \in ((0..2) \X {"none","verifying","publishing"})
    /\ permitted \in BOOLEAN /\ fresh \in BOOLEAN /\ exact \in BOOLEAN

AutomaticPermissionCurrent ==
    /\ permitted

EvidenceAndBaseCurrent ==
    /\ fresh

NoDuplicateRecovery ==
    /\ \A i \in P : allApplied[i] <= 1

UnavailableReturnsToReview ==
    /\ \A i \in missing : row[i] \in {"verifying","review"} /\ allApplied[i] = 0

PauseSurvivesFailure ==
    /\ pause = (pauseLog = "raised")

ExactRecoveryIdentity ==
    /\ exact

====
