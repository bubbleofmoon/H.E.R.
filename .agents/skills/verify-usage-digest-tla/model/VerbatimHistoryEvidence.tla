---- MODULE VerbatimHistoryEvidence ----
(*
 * Sync commit: 99c66fd0
 * Verbatim admissions, scoped detail and replay
 *)
EXTENDS Naturals, FiniteSets, Sequences

VARIABLES receipts, stage, high, allFacts, retained, retried, intent, confirmed, published, epoch, checked, changed, patched, request, header, saved, fresh, shown, gap, needed
vars == <<receipts, stage, high, allFacts, retained, retried, intent, confirmed, published, epoch, checked, changed, patched, request, header, saved, fresh, shown, gap, needed>>

Sources == {"A","B","reply"}
\* B already holds sequence 1 in a different conversation. Only A
\* receives a delayed reply. A retention limit of one forces eviction.
Facts(s) == {p \in allFacts : p[1] = s}
Live == "A" \in retained
Matches == Live /\ ~patched /\ ~changed

Init ==
  /\ receipts = {"B"}
  /\ stage = "begin" /\ high = 0 /\ allFacts = {<<"B",1>>} /\ retained = {"B"}
  /\ retried = FALSE /\ intent = 0 /\ confirmed = FALSE /\ published = FALSE /\ epoch = 0 /\ checked = FALSE
  /\ changed = FALSE /\ patched = FALSE /\ request \in {"A","B"} /\ header \in {"absent","accepted","denied"}
  /\ saved = FALSE /\ fresh = FALSE /\ shown = "none" /\ gap = FALSE /\ needed = FALSE

Inbound ==
  /\ stage = "begin" /\ receipts' = receipts \cup {"A"} /\ high' = 1 /\ allFacts' = allFacts \cup {<<"A",1>>}
  /\ retained' = retained \cup {"A"} /\ stage' = "open"
  /\ UNCHANGED <<retried, intent, confirmed, published, epoch, checked, changed, patched, request, header, saved, fresh, shown, gap, needed>>

Begin ==
  /\ stage = "open" /\ intent' = epoch /\ stage' = "lookup"
  /\ UNCHANGED <<receipts, high, allFacts, retained, retried, confirmed, published, epoch, checked, changed, patched, request, header, saved, fresh, shown, gap, needed>>

Lookup ==
  /\ stage = "lookup" /\ saved' = Live /\ stage' = "pending"
  /\ UNCHANGED <<receipts, high, allFacts, retained, retried, intent, confirmed, published, epoch, checked, changed, patched, request, header, fresh, shown, gap, needed>>

Retry ==
  /\ stage = "pending" /\ ~retried
  /\ retried' = TRUE
  /\ high' = IF "A" \in receipts THEN high ELSE high + 1
  /\ allFacts' = allFacts \cup {<<"A",IF "A" \in receipts THEN 1 ELSE high'>>}
  /\ UNCHANGED <<receipts, stage, retained, intent, confirmed, published, epoch, checked, changed, patched, request, header, saved, fresh, shown, gap, needed>>

Confirm ==
  /\ stage = "pending" /\ ~confirmed /\ confirmed' = TRUE
  /\ UNCHANGED <<receipts, stage, high, allFacts, retained, retried, intent, published, epoch, checked, changed, patched, request, header, saved, fresh, shown, gap, needed>>

Check ==
  /\ stage = "pending" /\ ~checked /\ confirmed /\ epoch = intent
  /\ checked' = TRUE
  /\ UNCHANGED <<receipts, stage, high, allFacts, retained, retried, intent, confirmed, published, epoch, changed, patched, request, header, saved, fresh, shown, gap, needed>>

Publish ==
  /\ stage = "pending" /\ checked /\ ~published /\ high < 2
  /\ epoch = intent /\ published' = TRUE /\ high' = high + 1
  /\ allFacts' = allFacts \cup {<<"reply",high'>>}
  /\ retained' = {"B","reply"} /\ receipts' = receipts \cup {"reply"}
  /\ UNCHANGED <<stage, retried, intent, confirmed, epoch, checked, changed, patched, request, header, saved, fresh, shown, gap, needed>>

Clear ==
  /\ stage = "pending" /\ epoch = 0 /\ epoch' = 1 /\ retained' = {"B"}
  /\ UNCHANGED <<receipts, stage, high, allFacts, retried, intent, confirmed, published, checked, changed, patched, request, header, saved, fresh, shown, gap, needed>>

PatchVoice ==
  /\ stage = "pending" /\ Live /\ ~patched /\ patched' = TRUE
  /\ UNCHANGED <<receipts, stage, high, allFacts, retained, retried, intent, confirmed, published, epoch, checked, changed, request, header, saved, fresh, shown, gap, needed>>

Hide ==
  /\ stage = "pending" /\ ~changed /\ changed' = TRUE
  /\ UNCHANGED <<receipts, stage, high, allFacts, retained, retried, intent, confirmed, published, epoch, checked, patched, request, header, saved, fresh, shown, gap, needed>>

Detail ==
  /\ stage = "pending"
  /\ shown' = IF header = "denied" THEN "none" ELSE IF request = "B" THEN "B" ELSE IF Live THEN "A" ELSE "none"
  /\ stage' = "replay"
  /\ UNCHANGED <<receipts, high, allFacts, retained, retried, intent, confirmed, published, epoch, checked, changed, patched, request, header, saved, fresh, gap, needed>>

Replay ==
  /\ stage = "replay"
  /\ fresh' = (saved /\ Matches)
  /\ needed' = (~Live \/ patched \/ changed)
  /\ gap' = (~fresh') /\ stage' = "done"
  /\ UNCHANGED <<receipts, high, allFacts, retained, retried, intent, confirmed, published, epoch, checked, changed, patched, request, header, saved, shown>>

Done == (stage = "done") /\ UNCHANGED vars
Next == Inbound \/ Begin \/ Lookup \/ Retry \/ Confirm \/ Check \/ Publish \/ Clear \/ PatchVoice \/ Hide \/ Detail \/ Replay \/ Done
Spec == Init /\ [][Next]_vars

TypeOK ==
  /\ receipts \subseteq Sources
  /\ stage \in {"begin","open","lookup","pending","replay","done"}
  /\ high \in 0..2 /\ allFacts \subseteq (Sources \X (1..2)) /\ retained \subseteq Sources
  /\ {epoch,intent} \subseteq 0..1 /\ request \in {"A","B"} /\ header \in {"absent","accepted","denied"}
  /\ shown \in {"A","B","none"}
  /\ {retried,confirmed,published,checked,changed,patched,saved,fresh,gap,needed} \subseteq BOOLEAN

OneSourceOneSequence == \A s \in Sources : Cardinality(Facts(s)) <= 1

ConfirmedRepliesOnly == Facts("reply") # {} => confirmed

ScopedDetail == shown # "none" => shown = request /\ shown \in retained

ReplayRevalidatesEvidence == fresh => saved /\ Matches

ClearBoundaryPreserved == "reply" \in retained => intent = epoch

ExplicitGaps == needed => gap
====
