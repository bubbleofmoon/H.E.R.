---- MODULE DigestCoverageCommit ----
(*
 * Sync commit: 99c66fd0
 * Digest evidence and cursor commits
 *)
EXTENDS Naturals, FiniteSets, Sequences

VARIABLES validated, supplied, captured, phase, legacy, denied, revision, changed, corrected, active, offered, answer, checked, grounded, plan, cursor, replies, covered, findings, receipts, emptyProof, winner, stale
vars == <<validated, supplied, captured, phase, legacy, denied, revision, changed, corrected, active, offered, answer, checked, grounded, plan, cursor, replies, covered, findings, receipts, emptyProof, winner, stale>>

Inputs == 1..3
ReplyRows == 4..5
Rows == Inputs \cup ReplyRows
\* 2 is an explicit gap. Row 1 may be permanently excluded.
Eligible == IF denied THEN {3} ELSE {1,3}
Sent == offered \cap Eligible
Handled == offered \cup (Inputs \ Eligible)
Prefix(S) == IF 1 \notin S THEN 0 ELSE IF 3 \in S THEN 3 ELSE 2
ReplyPrefix(S) == IF 4 \notin S THEN 0 ELSE IF 5 \in S THEN 2 ELSE 1
Outputs == {"none","good","empty","partial","invalid","conflict"}
\* Legacy ignores the envelope and accepts parseable items with a bad quote
\* into the hygiene pass. A conflicting owner fact can also drop a note.
Valid == answer \in {"good","empty","conflict"} \/ (legacy /\ answer = "invalid")
WouldWrite == IF plan THEN Sent ELSE {}
Available == cursor = 0 /\ (legacy \/ (replies = 0 /\ covered \cap Handled = {}))

Init ==
  /\ validated = FALSE /\ supplied = {}
  /\ captured = FALSE
  /\ phase = "read" /\ legacy \in BOOLEAN /\ denied \in BOOLEAN
  /\ revision = 0 /\ changed = FALSE /\ corrected = FALSE /\ active = FALSE
  /\ offered = {} /\ answer = "none" /\ checked = FALSE /\ grounded = FALSE /\ plan = FALSE
  /\ cursor = 0 /\ replies = 0 /\ covered = {} /\ findings = {} /\ receipts = {}
  /\ emptyProof = FALSE /\ winner = 0 /\ stale = FALSE

Assemble ==
  /\ phase = "read"
  /\ offered' \in (IF legacy THEN {{1,3}} ELSE (IF denied THEN {{1,3,4,5},{3,5},{1},{3,4}} ELSE {{1,3,4,5},{3,5},{1,4},{3,4}}))
  /\ phase' = "model"
  /\ UNCHANGED <<validated, supplied, captured, legacy, denied, revision, changed, corrected, active, answer, checked, grounded, plan, cursor, replies, covered, findings, receipts, emptyProof, winner, stale>>

Respond ==
  /\ phase = "model"
  /\ answer' \in (IF Sent = {} THEN {"empty"} ELSE Outputs \ {"none"})
  /\ supplied' = Sent
  /\ phase' = IF legacy THEN (IF answer' = "partial" THEN "failed" ELSE "recheck") ELSE "initial"
  /\ UNCHANGED <<validated, captured, legacy, denied, revision, changed, corrected, active, offered, checked, grounded, plan, cursor, replies, covered, findings, receipts, emptyProof, winner, stale>>

Revise ==
  /\ phase \notin {"done","read","retry"} /\ revision = 0
  /\ revision' = 1
  /\ UNCHANGED <<validated, supplied, captured, phase, legacy, denied, changed, corrected, active, offered, answer, checked, grounded, plan, cursor, replies, covered, findings, receipts, emptyProof, winner, stale>>

Patch ==
  /\ phase \in {"model","recheck"} /\ Sent # {} /\ ~changed
  /\ changed' = TRUE
  /\ UNCHANGED <<validated, supplied, captured, phase, legacy, denied, revision, corrected, active, offered, answer, checked, grounded, plan, cursor, replies, covered, findings, receipts, emptyProof, winner, stale>>

Recheck ==
  /\ phase = "recheck"
  /\ checked' = (~changed /\ supplied = Sent)
  /\ phase' = IF checked' THEN "verify" ELSE "done"
  /\ UNCHANGED <<validated, supplied, captured, legacy, denied, revision, changed, corrected, active, offered, answer, grounded, plan, cursor, replies, covered, findings, receipts, emptyProof, winner, stale>>

Verify ==
  /\ phase = "verify"
  /\ grounded' = (Valid /\ answer # "invalid")
  /\ phase' = IF Valid THEN "plan" ELSE "done"
  /\ UNCHANGED <<validated, supplied, captured, legacy, denied, revision, changed, corrected, active, offered, answer, checked, plan, cursor, replies, covered, findings, receipts, emptyProof, winner, stale>>

Hygiene ==
  /\ phase = "plan"
  /\ captured' = active
  /\ plan' = (grounded /\ answer = "good")
  /\ phase' = "write"
  /\ UNCHANGED <<validated, supplied, legacy, denied, revision, changed, corrected, active, offered, answer, checked, grounded, cursor, replies, covered, findings, receipts, emptyProof, winner, stale>>

Correct ==
  /\ phase \in {"plan","write"} /\ ~corrected
  /\ corrected' = TRUE /\ active' = TRUE
  /\ UNCHANGED <<validated, supplied, captured, phase, legacy, denied, revision, changed, offered, answer, checked, grounded, plan, cursor, replies, covered, findings, receipts, emptyProof, winner, stale>>

Commit ==
  /\ phase = "write" /\ revision = 0 /\ Available
  /\ winner' \in (IF legacy \/ Sent = {} THEN {1} ELSE {1,2})
  /\ cursor' = Prefix(Handled) /\ replies' = ReplyPrefix(Handled)
  /\ covered' = IF legacy THEN {} ELSE Handled
  /\ findings' = WouldWrite
  /\ receipts' = IF legacy THEN {} ELSE WouldWrite \cap covered'
  /\ emptyProof' = (~legacy /\ checked /\ grounded /\ answer = "empty")
  /\ active' = (corrected \/ captured)
  /\ phase' = IF winner' = 2 THEN "retry" ELSE "done"
  /\ UNCHANGED <<validated, supplied, captured, legacy, denied, revision, changed, corrected, offered, answer, checked, grounded, plan, stale>>

Retry ==
  /\ phase = "retry" /\ ~Available
  /\ stale' = TRUE /\ phase' = "done"
  /\ UNCHANGED <<validated, supplied, captured, legacy, denied, revision, changed, corrected, active, offered, answer, checked, grounded, plan, cursor, replies, covered, findings, receipts, emptyProof, winner>>

Abort ==
  /\ phase = "write" /\ phase' = "done"
  /\ UNCHANGED <<validated, supplied, captured, legacy, denied, revision, changed, corrected, active, offered, answer, checked, grounded, plan, cursor, replies, covered, findings, receipts, emptyProof, winner, stale>>

Validate ==
  /\ phase = "initial"
  /\ validated' = (~changed /\ answer \in {"good","empty","conflict"})
  /\ phase' = IF validated' THEN "recheck" ELSE "done"
  /\ UNCHANGED <<supplied, captured, legacy, denied, revision, changed, corrected, active, offered, answer, checked, grounded, plan, cursor, replies, covered, findings, receipts, emptyProof, winner, stale>>

Fail ==
  /\ phase = "failed" /\ phase' = "done"
  /\ UNCHANGED <<validated, supplied, captured, legacy, denied, revision, changed, corrected, active, offered, answer, checked, grounded, plan, cursor, replies, covered, findings, receipts, emptyProof, winner, stale>>

Done == (phase = "done") /\ UNCHANGED vars
Next == Assemble \/ Respond \/ Revise \/ Patch \/ Recheck \/ Verify \/ Hygiene \/ Correct \/ Commit \/ Retry \/ Abort \/ Validate \/ Fail \/ Done
Spec == Init /\ [][Next]_vars

TypeOK ==
  /\ validated \in BOOLEAN /\ supplied \subseteq Inputs
  /\ phase \in {"read","model","initial","failed","recheck","verify","plan","write","retry","done"}
  /\ {captured,legacy,denied,changed,corrected,active,checked,grounded,plan,emptyProof,stale} \subseteq BOOLEAN
  /\ revision \in 0..1 /\ answer \in Outputs /\ winner \in 0..2
  /\ cursor \in 0..3 /\ replies \in 0..2 /\ offered \subseteq Rows
  /\ covered \subseteq Rows /\ findings \subseteq Inputs /\ receipts \subseteq Inputs

ContinuousPrefixOnly ==
  /\ 1..cursor \subseteq Handled
  /\ 4..(3 + replies) \subseteq Handled
  /\ (~legacy => (1..cursor \cup 4..(3 + replies)) \subseteq covered)
  /\ (stale => winner = 2)

ExactOriginalEvidence == findings # {} => checked /\ grounded /\ ~changed /\ findings \subseteq supplied /\ supplied \subseteq Eligible /\ (legacy \/ validated)

TemporaryMeansTemporary == findings # {} => revision = 0 /\ findings \subseteq Eligible

AtomicFindingAndReceipt == findings = receipts /\ receipts \subseteq covered

CompleteEmptyRequired == (cursor > 0 \/ replies > 0 \/ covered # {}) /\ findings = {} => emptyProof

ConcurrentCorrectionPreserved == corrected => active
====
