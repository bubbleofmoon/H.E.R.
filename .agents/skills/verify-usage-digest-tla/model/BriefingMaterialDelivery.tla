---- MODULE BriefingMaterialDelivery ----
(*
 * Sync commit: 99c66fd0
 * Briefing delivery and recoverable recall hits
 *)
EXTENDS Naturals, FiniteSets, Sequences

VARIABLES pending, recorded, phase, base, generation, full, required, revised, verified, attempt, db, tagged, fitted, sent, receipt, confirmed, counted, allHits, appliedTo, crashed
vars == <<pending, recorded, phase, base, generation, full, required, revised, verified, attempt, db, tagged, fitted, sent, receipt, confirmed, counted, allHits, appliedTo, crashed>>

Ids == {1,2}
Current == base = generation
Allowed == ~required \/ ~revised
CanCharge == tagged /\ db = 1 /\ receipt # {}
HitIds == {i \in Ids : allHits[i] > 0}

Init ==
  /\ pending = {} /\ recorded = {}
  /\ phase = "plan" /\ base \in 0..1 /\ generation = 1 /\ full = FALSE
  /\ required \in BOOLEAN /\ revised = FALSE /\ verified = FALSE /\ attempt = 1
  /\ db = 1 /\ tagged \in BOOLEAN /\ fitted = {} /\ sent = {} /\ receipt = {}
  /\ confirmed = FALSE /\ counted = FALSE /\ allHits = [i \in Ids |-> 0] /\ appliedTo = {} /\ crashed = FALSE

Bump ==
  /\ phase = "plan" /\ generation = 1 /\ generation' = 2
  /\ UNCHANGED <<pending, recorded, phase, base, full, required, revised, verified, attempt, db, tagged, fitted, sent, receipt, confirmed, counted, allHits, appliedTo, crashed>>

Plan ==
  /\ phase = "plan" /\ full' = (~Current) /\ phase' = "held"
  /\ UNCHANGED <<pending, recorded, base, generation, required, revised, verified, attempt, db, tagged, fitted, sent, receipt, confirmed, counted, allHits, appliedTo, crashed>>

Hold ==
  /\ phase = "held" /\ pending' = Ids /\ phase' = "check"
  /\ UNCHANGED <<recorded, base, generation, full, required, revised, verified, attempt, db, tagged, fitted, sent, receipt, confirmed, counted, allHits, appliedTo, crashed>>

Revise ==
  /\ phase \in {"check","fit","poll","submit"} /\ ~revised /\ revised' = TRUE
  /\ UNCHANGED <<pending, recorded, phase, base, generation, full, required, verified, attempt, db, tagged, fitted, sent, receipt, confirmed, counted, allHits, appliedTo, crashed>>

Replace ==
  /\ phase \notin {"plan","done"} /\ db = 1 /\ db' = 2
  /\ UNCHANGED <<pending, recorded, phase, base, generation, full, required, revised, verified, attempt, tagged, fitted, sent, receipt, confirmed, counted, allHits, appliedTo, crashed>>

Check ==
  /\ phase = "check" /\ verified' = Allowed
  /\ phase' = IF verified' THEN "fit" ELSE "done"
  /\ UNCHANGED <<pending, recorded, base, generation, full, required, revised, attempt, db, tagged, fitted, sent, receipt, confirmed, counted, allHits, appliedTo, crashed>>

Fit ==
  /\ phase = "fit"
  /\ fitted' \in (IF tagged /\ db = 1 THEN {s \in {{},{1},Ids} : attempt = 1 \/ s \subseteq sent} ELSE {{}})
  /\ phase' = "poll"
  /\ UNCHANGED <<pending, recorded, base, generation, full, required, revised, verified, attempt, db, tagged, sent, receipt, confirmed, counted, allHits, appliedTo, crashed>>

Poll ==
  /\ phase = "poll" /\ sent' = fitted /\ phase' = "submit"
  /\ UNCHANGED <<pending, recorded, base, generation, full, required, revised, verified, attempt, db, tagged, fitted, receipt, confirmed, counted, allHits, appliedTo, crashed>>

Submit ==
  /\ phase = "submit" /\ recorded' = fitted /\ phase' = "response"
  /\ UNCHANGED <<pending, base, generation, full, required, revised, verified, attempt, db, tagged, fitted, sent, receipt, confirmed, counted, allHits, appliedTo, crashed>>

Retry ==
  /\ phase = "response" /\ attempt = 1 /\ attempt' = 2
  /\ verified' = FALSE /\ phase' = "check"
  /\ UNCHANGED <<pending, recorded, base, generation, full, required, revised, db, tagged, fitted, sent, receipt, confirmed, counted, allHits, appliedTo, crashed>>

Confirm ==
  /\ phase = "response" /\ confirmed' = TRUE /\ receipt' = sent
  /\ phase' = "hits"
  /\ UNCHANGED <<pending, recorded, base, generation, full, required, revised, verified, attempt, db, tagged, fitted, sent, counted, allHits, appliedTo, crashed>>

DefaultConfirm ==
  /\ phase = "response" /\ confirmed' = TRUE /\ receipt' = pending
  /\ phase' = "recover"
  /\ UNCHANGED <<pending, recorded, base, generation, full, required, revised, verified, attempt, db, tagged, fitted, sent, counted, allHits, appliedTo, crashed>>

Crash ==
  /\ phase \in {"submit","response","hits","ack"} /\ ~crashed
  /\ crashed' = TRUE /\ phase' = "recover"
  /\ UNCHANGED <<pending, recorded, base, generation, full, required, revised, verified, attempt, db, tagged, fitted, sent, receipt, confirmed, counted, allHits, appliedTo>>

Recover ==
  /\ phase = "recover"
  /\ phase' = IF confirmed THEN "hits" ELSE "done"
  /\ UNCHANGED <<pending, recorded, base, generation, full, required, revised, verified, attempt, db, tagged, fitted, sent, receipt, confirmed, counted, allHits, appliedTo, crashed>>

Apply ==
  /\ phase = "hits"
  /\ LET charge == CanCharge /\ ~counted
     IN /\ allHits' = [i \in Ids |-> IF charge /\ i \in receipt THEN allHits[i] + 1 ELSE allHits[i]]
        /\ appliedTo' = IF charge THEN appliedTo \cup {db} ELSE appliedTo
  /\ counted' = (counted \/ CanCharge)
  /\ phase' = "ack"
  /\ UNCHANGED <<pending, recorded, base, generation, full, required, revised, verified, attempt, db, tagged, fitted, sent, receipt, confirmed, crashed>>

Ack ==
  /\ phase = "ack" /\ phase' = "done"
  /\ UNCHANGED <<pending, recorded, base, generation, full, required, revised, verified, attempt, db, tagged, fitted, sent, receipt, confirmed, counted, allHits, appliedTo, crashed>>

Done == (phase = "done") /\ UNCHANGED vars
Next == Bump \/ Plan \/ Hold \/ Revise \/ Replace \/ Check \/ Fit \/ Poll \/ Submit \/ Retry \/ Confirm \/ DefaultConfirm \/ Crash \/ Recover \/ Apply \/ Ack \/ Done
Spec == Init /\ [][Next]_vars

TypeOK ==
  /\ pending \subseteq Ids /\ recorded \subseteq Ids
  /\ phase \in {"plan","held","check","fit","poll","submit","response","recover","hits","ack","done"}
  /\ base \in 0..1 /\ {generation,attempt,db} \subseteq 1..2
  /\ {full,required,revised,verified,tagged,confirmed,counted,crashed} \subseteq BOOLEAN
  /\ fitted \subseteq Ids /\ sent \subseteq Ids /\ receipt \subseteq Ids
  /\ appliedTo \subseteq 1..2 /\ allHits \in [Ids -> 0..2]

SubmittedMaterialOnly == HitIds \subseteq sent /\ HitIds \subseteq fitted /\ HitIds \subseteq recorded

ConfirmedBeforeHit == HitIds # {} => confirmed

IdempotentHitRecovery == \A i \in Ids : allHits[i] <= 1

CurrentRelationshipOnly == phase \in {"fit","poll","submit","response"} => verified /\ Allowed

GenerationCorrectBriefing == phase # "plan" /\ ~full => Current

IncarnationScopedReceipt == appliedTo \subseteq {1} /\ (HitIds # {} => tagged)
====
