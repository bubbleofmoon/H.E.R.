---- MODULE UsageReceiptAccounting ----
(*
 * Sync commit: 99c66fd0
 * Receipt evidence, eviction and startup accounting
 *)
EXTENDS Naturals, FiniteSets, Sequences

VARIABLES phase, identified, measure, allAttempts, allReceipts, allCharges, allReport, retired, rows, report, folded, cursor, compacted, reset, crashed, unused
vars == <<phase, identified, measure, allAttempts, allReceipts, allCharges, allReport, retired, rows, report, folded, cursor, compacted, reset, crashed, unused>>

Ids == 1..2
\* 1 is a durable harness turn. 2 is a provisional one-shot preparation.
\* 0 is missing, 1 and 2 are incompatible measurements, 3 is conflict.
\* 4 denotes an explicit provider zero, distinct from missing.
Paid == {i \in rows : report[i] # 0}
Merge(a,b) == IF a = 0 THEN b ELSE IF b = 0 \/ b = a THEN a ELSE 3
Plus(f,i) == [f EXCEPT ![i] = @ + 1]
Log(i,n) == Append(allReceipts, <<i,n>>)
Expected == {i \in allAttempts \ retired :
               \E j \in DOMAIN allReceipts : allReceipts[j][1] = i /\ allReceipts[j][2] # 0}
\* One legacy place matches one candidate with the same buckets and time.
Known == 1 \in rows /\ (identified \/ measure # 0)

Init ==
  /\ phase = "turn" /\ identified \in BOOLEAN /\ measure \in {0,1}
  /\ allAttempts = {} /\ allReceipts = <<>> /\ allCharges = [i \in Ids |-> 0] /\ allReport = [i \in Ids |-> 0]
  /\ retired = {} /\ rows = {} /\ report = [i \in Ids |-> 0]
  /\ folded = 0 /\ cursor = FALSE /\ compacted = FALSE /\ reset = FALSE /\ crashed = FALSE /\ unused = {}

Attempt ==
  /\ phase = "turn" /\ allAttempts' = {1} /\ phase' = "append"
  /\ UNCHANGED <<identified, measure, allReceipts, allCharges, allReport, retired, rows, report, folded, cursor, compacted, reset, crashed, unused>>

AppendTurn ==
  /\ phase = "append" /\ rows' = {1} /\ report' = [report EXCEPT ![1] = measure]
  /\ allReport' = [allReport EXCEPT ![1] = measure]
  /\ allReceipts' = Log(1,measure)
  /\ allCharges' = IF measure = 0 THEN allCharges ELSE Plus(allCharges,1)
  /\ phase' = "submit"
  /\ UNCHANGED <<identified, measure, allAttempts, retired, folded, cursor, compacted, reset, crashed, unused>>

Submit ==
  /\ phase = "submit" /\ rows' = rows \cup {2}
  /\ allAttempts' = allAttempts \cup {2} /\ allReceipts' = Log(2,0)
  /\ phase' = "result"
  /\ UNCHANGED <<identified, measure, allCharges, allReport, retired, report, folded, cursor, compacted, reset, crashed, unused>>

Withdraw ==
  /\ phase = "result" /\ rows' = rows \ {2} /\ phase' = "manage"
  /\ UNCHANGED <<identified, measure, allAttempts, allReceipts, allCharges, allReport, retired, report, folded, cursor, compacted, reset, crashed, unused>>

Record ==
  /\ phase = "result" /\ report' \in {[report EXCEPT ![2] = n] : n \in 0..2}
  /\ allReport' = [allReport EXCEPT ![2] = report'[2]]
  /\ allReceipts' = Log(2,report'[2])
  /\ allCharges' = IF report'[2] = 0 THEN allCharges ELSE Plus(allCharges,2)
  /\ phase' = "repeat"
  /\ UNCHANGED <<identified, measure, allAttempts, retired, rows, folded, cursor, compacted, reset, crashed, unused>>

Duplicate ==
  /\ phase = "repeat"
  /\ \E n \in 0..2 :
       /\ report' = [report EXCEPT ![2] = Merge(@,n)]
       /\ allReport' = [allReport EXCEPT ![2] = Merge(@,n)]
       /\ allReceipts' = Log(2,n)
       /\ allCharges' = IF n # 0 /\ 2 \notin Paid THEN Plus(allCharges,2) ELSE allCharges
  /\ phase' = "manage"
  /\ UNCHANGED <<identified, measure, allAttempts, retired, rows, folded, cursor, compacted, reset, crashed, unused>>

Compact ==
  /\ phase = "manage" /\ ~compacted /\ Paid = Ids
  /\ folded' = 1 /\ rows' = {2} /\ report' = [report EXCEPT ![1] = 0]
  /\ compacted' = TRUE /\ phase' = "mark"
  /\ UNCHANGED <<identified, measure, allAttempts, allReceipts, allCharges, allReport, retired, cursor, reset, crashed, unused>>

Mark ==
  /\ phase = "mark" /\ cursor' = identified /\ phase' = "manage"
  /\ UNCHANGED <<identified, measure, allAttempts, allReceipts, allCharges, allReport, retired, rows, report, folded, compacted, reset, crashed, unused>>

Truncate ==
  /\ phase = "manage" /\ rows' = {} /\ folded' = 0
  /\ report' = [i \in Ids |-> 0] /\ retired' = allAttempts /\ phase' = "boundary"
  /\ UNCHANGED <<identified, measure, allAttempts, allReceipts, allCharges, allReport, cursor, compacted, reset, crashed, unused>>

FinishReset ==
  /\ phase = "boundary" /\ cursor' \in {TRUE,cursor}
  /\ reset' = TRUE /\ phase' = "restart"
  /\ UNCHANGED <<identified, measure, allAttempts, allReceipts, allCharges, allReport, retired, rows, report, folded, compacted, crashed, unused>>

Crash ==
  /\ phase \in {"append","mark","manage"} /\ ~crashed
  /\ crashed' = TRUE /\ phase' = "restart"
  /\ UNCHANGED <<identified, measure, allAttempts, allReceipts, allCharges, allReport, retired, rows, report, folded, cursor, compacted, reset, unused>>

Reconcile ==
  /\ phase = "restart" /\ ~cursor /\ ~Known
  /\ rows' = rows \cup {1} /\ report' = [report EXCEPT ![1] = measure]
  /\ allReport' = [allReport EXCEPT ![1] = Merge(@,measure)]
  /\ allReceipts' = Log(1,measure)
  /\ allCharges' = IF measure # 0 THEN Plus(allCharges,1) ELSE allCharges
  /\ phase' = "advance"
  /\ UNCHANGED <<identified, measure, allAttempts, retired, folded, cursor, compacted, reset, crashed, unused>>

Skip ==
  /\ phase = "restart" /\ (cursor \/ Known) /\ phase' = "advance"
  /\ UNCHANGED <<identified, measure, allAttempts, allReceipts, allCharges, allReport, retired, rows, report, folded, cursor, compacted, reset, crashed, unused>>

Advance ==
  /\ phase = "advance" /\ cursor' = TRUE /\ phase' = "summary"
  /\ UNCHANGED <<identified, measure, allAttempts, allReceipts, allCharges, allReport, retired, rows, report, folded, compacted, reset, crashed, unused>>

Summarize ==
  /\ phase = "summary" /\ unused' \in SUBSET (rows \cap {2})
  /\ phase' = "done"
  /\ UNCHANGED <<identified, measure, allAttempts, allReceipts, allCharges, allReport, retired, rows, report, folded, cursor, compacted, reset, crashed>>

Done == (phase = "done") /\ UNCHANGED vars
Next == Attempt \/ AppendTurn \/ Submit \/ Withdraw \/ Record \/ Duplicate \/ Compact \/ Mark \/ Truncate \/ FinishReset \/ Crash \/ Reconcile \/ Skip \/ Advance \/ Summarize \/ Done
Spec == Init /\ [][Next]_vars

TypeOK ==
  /\ phase \in {"turn","append","submit","result","repeat","manage","mark","boundary",
                "restart","advance","summary","done"}
  /\ {identified,cursor,compacted,reset,crashed} \subseteq BOOLEAN
  /\ measure \in 0..1 /\ folded \in 0..1 /\ report \in [Ids -> 0..4] /\ allReport \in [Ids -> 0..4]
  /\ allAttempts \subseteq Ids /\ retired \subseteq Ids /\ allCharges \in [Ids -> 0..2]
  /\ Len(allReceipts) <= 5 /\ allReceipts \in Seq(Ids \X (0..2))
  /\ rows \subseteq Ids /\ unused \subseteq Ids

OnePhysicalAttempt == \A i \in Ids : allCharges[i] <= Cardinality(allAttempts \cap {i})

MissingIsUnknown == \A i \in allAttempts :
  (\A j \in DOMAIN allReceipts : allReceipts[j][1] = i => allReceipts[j][2] = 0)
  => (allReport[i] = 0 /\ (i \in rows => report[i] = 0))

ContradictionsStayUnknown ==
  {<<2,1>>,<<2,2>>} \subseteq {allReceipts[j] : j \in DOMAIN allReceipts}
  => (allReport[2] = 3 /\ (2 \in rows => report[2] = 3))

CompactionPreservesAccounting ==
  /\ folded + Cardinality(Paid) = Cardinality(Expected)
  /\ (IF folded = 1 THEN Paid \cup {1} ELSE Paid) = Expected
  /\ \A i \in Expected : allCharges[i] = 1

ResetHasBoundary == reset => rows \cap retired = {}

PreparationIsSubset == unused \subseteq (rows \cap allAttempts \cap {2})
====
