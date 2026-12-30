---------------- MODULE SendBatchAttribution ----------------
(*
 * Sync commit: 6e2795e2
 * HER multi-item send attribution and refunds
 * Source mapping, bounds and expected counterexamples are in SKILL.md.
 *)
EXTENDS Naturals, FiniteSets, Sequences

A == {1, 2}
B == {3, 4}
Items == A \cup B
Uncertain == {"attempt", "unknown"}
Retryable == {"pending", "cancelled"}
VARIABLES mode, stage, run, holders, blocked, items, plan, idx, attempted,
          confirmed, resent, submitted, origin, proof, evidence, slots, wrongRefund
Control == <<mode, stage, run, holders, blocked>>
ControlRest == <<mode, run, holders, blocked>>
Batch(i) == IF i \in A THEN "A" ELSE "B"
Key(i) == IF i \in B /\ mode = "otherKey" THEN 2 ELSE 1
Turn(i) == IF i \in A THEN 2 ELSE 1
Index(i) == IF i \in A THEN i - 1 ELSE i - 3
Epoch(i) == IF i \in A THEN 2 ELSE 1
At(i) == IF i \in B /\ mode # "collision" THEN 1 ELSE 2
\* Pure batches_of_turn projection over two inclusive windows, with distinct epochs.
Rows(i) == {t \in 1..2 : Key(i) = (IF t = 1 /\ mode = "otherKey" THEN 2 ELSE 1)
                        /\ Epoch(i) = t /\ t <= At(i) /\ At(i) <= 2}
Book == <<items, plan, idx, attempted, confirmed, resent, submitted>>
History == <<origin, proof, evidence>>
Quota == <<slots, wrongRefund>>
vars == <<Control, Book, History, Quota>>

TypeOK ==
    /\ mode \in {"prior", "collision", "recent", "otherKey"}
    /\ stage \in {"preflight", "reserve", "claim", "intent", "item", "wire", "result", "cancel",
                   "settle", "drop", "resume", "chain", "fold", "verify", "record", "end"}
    /\ run \in 1..2 /\ holders \subseteq 1..3 /\ blocked \in BOOLEAN
    /\ items \in [Items -> Retryable \cup Uncertain \cup {"absent", "confirmed"}]
    /\ plan \subseteq A /\ idx \in 1..3 /\ attempted \subseteq A /\ confirmed \subseteq A
    /\ submitted \subseteq A /\ resent \in BOOLEAN /\ origin \in 0..2 /\ proof \in 0..2 /\ evidence \subseteq A
    /\ slots \in Seq(0..2) /\ Len(slots) <= 6 /\ wrongRefund \in BOOLEAN

ExclusiveBatchClaim == Cardinality(holders) <= 1
ExactAttribution ==
    /\ \A i \in Items : items[i] # "absent" => Rows(i) = {Turn(i)}
    /\ \A i \in evidence : <<Key(i), Turn(i), Batch(i), Index(i)>> =
                            <<Key(origin), Turn(origin), Batch(origin), Index(origin)>>
ConfirmedPrefixPreserved == ~resent /\ \A i \in confirmed : items[i] = "confirmed"
UniqueHistoryEvidence == Cardinality(evidence) <= 1
QuotaConservation == ~wrongRefund
IntentCrashSafety ==
    /\ \A i \in A : (items[i] \in Uncertain \cup {"confirmed"}) = (i \in attempted)
    /\ submitted \subseteq attempted
    /\ stage \in {"wire", "result"} => items[idx] = "attempt"

\* Two intents. Each pair maps to indices 0 and 1. The earlier batch is folded input.
Init ==
    /\ mode \in {"prior", "collision", "recent", "otherKey"}
    /\ stage = "preflight" /\ run = 1 /\ holders = {} /\ blocked = FALSE
    /\ items = [i \in Items |-> IF i \in A THEN "absent"
                 ELSE IF mode = "recent" /\ i = 4 THEN "unknown" ELSE "confirmed"]
    /\ plan = A /\ idx = 1 /\ attempted = {} /\ confirmed = {} /\ resent = FALSE /\ submitted = {}
    /\ origin = 0 /\ proof = 0 /\ evidence = {}
    /\ slots = IF mode = "otherKey" THEN <<>> ELSE <<0, 0>>
    /\ wrongRefund = FALSE

Preflight ==
    /\ stage = "preflight"
    /\ \E hasToken \in BOOLEAN : stage' = IF hasToken THEN "reserve" ELSE "end"
    /\ UNCHANGED <<ControlRest, Book, History, Quota>>

Reserve ==
    /\ stage = "reserve"
    /\ slots' = slots \o (IF Cardinality(plan) = 2 THEN <<run, run>> ELSE <<run>>)
    /\ stage' = IF run = 1 THEN "claim" ELSE "item"
    /\ UNCHANGED <<mode, run, holders, blocked, Book, History, wrongRefund>>

Claim ==
    /\ stage \in {"claim", "resume"} /\ holders = {}
    /\ holders' = {run} /\ stage' = IF run = 1 THEN "intent" ELSE "chain"
    /\ UNCHANGED <<mode, run, blocked, Book, History, Quota>>

Contend ==
    /\ holders # {} /\ ~blocked /\ run = 2
    /\ holders' = IF holders = {} THEN {3} ELSE holders
    /\ blocked' = TRUE
    /\ UNCHANGED <<mode, stage, run, Book, History, Quota>>

Intent ==
    /\ stage = "intent" /\ stage' = "item"
    /\ items' = [items EXCEPT ![1] = "pending", ![2] = "pending"]
    /\ UNCHANGED <<ControlRest, submitted, plan, idx, attempted, confirmed, resent, History, Quota>>

Attempt ==
    /\ stage = "item"
    /\ items' = [items EXCEPT ![idx] = "attempt"]
    /\ attempted' = attempted \cup {idx}
    /\ resent' = (resent \/ idx \in confirmed)
    /\ stage' = "wire"
    /\ UNCHANGED <<ControlRest, submitted, plan, idx, confirmed, History, Quota>>

Transmit ==
    /\ stage = "wire" /\ stage' \in {"result", "cancel"}
    /\ submitted' = IF stage' = "result" THEN submitted \cup {idx} ELSE submitted
    /\ UNCHANGED <<ControlRest, items, plan, idx, attempted, confirmed, resent, History, Quota>>

\* Definite pre-write refusal stops the rest of this run. Each cancellation is one line.
Cancel ==
    /\ stage \in {"item", "cancel"}
    /\ items' = [items EXCEPT ![idx] = "cancelled"]
    /\ attempted' = attempted \ {idx}
    /\ stage' = IF idx = 1 /\ 2 \in plan THEN "cancel" ELSE "settle"
    /\ idx' = idx + 1
    /\ UNCHANGED <<ControlRest, submitted, plan, confirmed, resent, History, Quota>>

Outcome ==
    /\ stage = "result"
    /\ \E outcome \in {"confirmed", "unknown"} :
         /\ items' = [items EXCEPT ![idx] = outcome]
         /\ confirmed' = IF outcome = "confirmed" THEN confirmed \cup {idx} ELSE confirmed
    /\ stage' = IF idx = 1 /\ 2 \in plan THEN "item" ELSE "settle"
    /\ idx' = idx + 1
    /\ UNCHANGED <<ControlRest, submitted, plan, attempted, resent, History, Quota>>

\* Successful settlement for the cancellation subset. Slot labels are ghost provenance.
Settle ==
    /\ stage = "settle" /\ stage' = "drop"
    /\ LET n == Cardinality({i \in plan : items[i] = "cancelled"})
           tied == mode = "collision" /\ run = 1
           start == IF tied THEN 1 ELSE Len(slots) - Cardinality(plan) + 1
       IN /\ slots' = SubSeq(slots, 1, start - 1) \o SubSeq(slots, start + n, Len(slots))
          /\ wrongRefund' = (wrongRefund
                             \/ Len(slots) - Len(slots') > Cardinality(plan \ attempted)
                             \/ (\E j \in start..(start + n - 1) : slots[j] # run))
    /\ UNCHANGED <<ControlRest, Book, History>>

Release ==
    /\ stage = "drop" /\ holders' = {}
    /\ stage' = IF run = 1 THEN "resume" ELSE "end"
    /\ run' = 2
    /\ UNCHANGED <<mode, blocked, Book, History, Quota>>

\* A torn line contributes no foldable record. The same cut covers a crash before append.
Crash ==
    /\ run = 1 /\ stage \in {"intent", "item", "wire", "result", "cancel", "settle"}
    /\ stage' = IF stage = "intent" THEN "end" ELSE "resume"
    /\ holders' = {} /\ run' = 2
    /\ UNCHANGED <<mode, blocked, Book, History, Quota>>

TakeChain ==
    /\ stage = "chain" /\ stage' = "fold"
    /\ UNCHANGED <<ControlRest, Book, History, Quota>>

\* Choose one later visible gateway observation. The two A texts may be identical.
Fold ==
    /\ stage = "fold"
    /\ \E requestKey, requestEpoch \in 1..2 :
          stage' = IF requestKey = Key(1) /\ requestEpoch = Epoch(1) THEN "verify" ELSE "drop"
    /\ idx' = 1
    /\ origin' \in {0} \cup {i \in submitted : items[i] \in Uncertain}
    /\ UNCHANGED <<ControlRest, submitted, items, plan, attempted, confirmed, resent, proof, evidence, Quota>>

\* One confirm_from_history call up to the append, on a stable send chain.
Verify ==
    /\ stage = "verify" /\ idx \in A
    /\ LET other == \E i \in B : items[i] \in Uncertain
           found == items[idx] \in Uncertain /\ ~other /\ origin # 0 /\ evidence = {}
       IN /\ proof' = IF found THEN idx ELSE 0
          /\ stage' = IF found THEN "record" ELSE "verify"
          /\ idx' = IF found THEN idx ELSE idx + 1
    /\ UNCHANGED <<ControlRest, submitted, items, plan, attempted, confirmed, resent, origin, evidence, Quota>>

RecordProof ==
    /\ stage = "record" /\ proof = idx
    /\ items' = [items EXCEPT ![idx] = "confirmed"]
    /\ evidence' = evidence \cup {idx} /\ confirmed' = confirmed \cup {idx}
    /\ idx' = idx + 1 /\ proof' = 0 /\ stage' = "verify"
    /\ UNCHANGED <<ControlRest, submitted, plan, attempted, resent, origin, Quota>>

PlanRetry ==
    /\ stage = "verify" /\ idx = 3
    /\ plan' = {i \in A : items[i] \in Retryable}
    /\ idx' = IF 1 \in plan' THEN 1 ELSE 2
    /\ stage' = IF plan' = {} THEN "drop" ELSE "reserve"
    /\ UNCHANGED <<ControlRest, submitted, items, attempted, confirmed, resent, History, Quota>>

Done == stage = "end" /\ UNCHANGED vars

Next ==
    \/ Preflight
    \/ Reserve
    \/ Claim
    \/ Contend
    \/ Intent
    \/ Attempt
    \/ Transmit
    \/ Cancel
    \/ Outcome
    \/ Settle
    \/ Release
    \/ Crash
    \/ TakeChain
    \/ Fold
    \/ Verify
    \/ RecordProof
    \/ PlanRetry
    \/ Done

Spec == Init /\ [][Next]_vars
=============================================================================
