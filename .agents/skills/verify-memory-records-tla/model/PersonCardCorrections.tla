---- MODULE PersonCardCorrections ----
(* Sync commit: 99c66fd0
 * Card corrections, evidence and affinity.
 *)
EXTENDS Naturals, FiniteSets

\* Numbers 1 and 2 identify competing material. A merge has its own active ID.
\* "review" starts with pending 1. "correct" starts with old owner fact 1
\* already copied into pending 2. "digest" starts with an old inference.
Cases == {"review", "correct", "digest"}
VARIABLES scenario, pending, reviewed, approved, active, lines, corrected,
          digestSaved, evidence, shown, eventLink, attempts,
          score, version, pinned, due, sweeps, allDecay, manual, auto, staleApplied

vars == <<scenario, pending, reviewed, approved, active, lines, corrected,
          digestSaved, evidence, shown, eventLink, attempts,
          score, version, pinned, due, sweeps, allDecay, manual, auto, staleApplied>>
Card == <<scenario, pending, reviewed, approved, active, lines, corrected,
          digestSaved, evidence, shown>>
Event == <<eventLink, attempts>>
Affinity == <<score, version, pinned, due, sweeps, allDecay, manual, auto, staleApplied>>

Init ==
    /\ scenario \in Cases
    /\ pending = CASE scenario = "review" -> 1 [] scenario = "correct" -> 2 [] OTHER -> 0
    /\ reviewed = 0 /\ approved = 0
    /\ active = IF scenario = "review" THEN {} ELSE {1}
    /\ lines = IF scenario = "review" THEN {} ELSE {"old"}
    /\ corrected = "none" /\ digestSaved = FALSE
    /\ evidence \in (IF scenario = "digest" THEN {"local", "mixed"} ELSE {"local"})
    /\ shown = "unread"
    /\ eventLink = 0 /\ attempts = 0
    /\ score = 60 /\ version = 1 /\ pinned = FALSE /\ due = TRUE
    /\ sweeps = 0 /\ allDecay = 0
    /\ manual = "waiting" /\ auto = "waiting" /\ staleApplied = FALSE

TypeOK ==
    /\ scenario \in Cases /\ pending \in 0..2 /\ reviewed \in 0..2 /\ approved \in 0..2
    /\ active \subseteq 1..4 /\ lines \subseteq {"old", "new"}
    /\ corrected \in {"none", "append", "replace"} /\ digestSaved \in BOOLEAN
    /\ evidence \in {"local", "mixed"} /\ shown \in {"unread", "yes", "no"}
    /\ eventLink \in 0..3 /\ attempts \in 0..2
    /\ score \in 0..100 /\ version \in 1..6 /\ pinned \in BOOLEAN /\ due \in BOOLEAN
    /\ sweeps \in 0..2 /\ allDecay \in 0..4
    /\ manual \in {"waiting", "conflict", "set", "pin", "reset"}
    /\ auto \in {"waiting", "applied", "refused"} /\ staleApplied \in BOOLEAN

VersionSpecificApproval == approved # 0 => approved = reviewed
CorrectionWins ==
    /\ (corrected # "none" => "new" \in lines)
    /\ (corrected = "replace" => "old" \notin lines)
EvidenceScopeAgreement == shown = "yes" => evidence = "local"
SingleActiveReplacement ==
    /\ Cardinality(active) <= 1 /\ (lines # {} => Cardinality(active) = 1)
    /\ (attempts > 0 => eventLink = 2)
NoDoubleDecay == allDecay <= 1
ManualAffinityIntegrity ==
    /\ ~staleApplied
    /\ (manual = "set" => score = 80)
    /\ (manual = "reset" => score = 50)
    /\ (manual = "pin" => pinned)

ReviewPending ==
    /\ pending # 0 /\ reviewed = 0
    /\ reviewed' = pending
    /\ UNCHANGED <<scenario, pending, approved, active, lines, corrected, digestSaved,
                   evidence, shown, Event, Affinity>>

ReplacePending ==
    /\ scenario = "review" /\ pending = 1
    /\ pending' = 2
    /\ UNCHANGED <<scenario, reviewed, approved, active, lines, corrected, digestSaved,
                   evidence, shown, Event, Affinity>>

\* The corrected active version does not invalidate the pending pointer.
OwnerCorrection ==
    /\ scenario # "review" /\ corrected = "none" /\ approved = 0
    /\ corrected' \in {"append", "replace"}
    /\ lines' = IF corrected' = "replace" THEN {"new"} ELSE lines \cup {"new"}
    /\ active' = {IF scenario = "correct" \/ digestSaved THEN 3 ELSE 2}
    /\ UNCHANGED <<scenario, pending, reviewed, approved, digestSaved, evidence, shown,
                   Event, Affinity>>

\* Pending 2 can carry the old owner quote. Approval adds missing active
\* facts without filtering obsolete pending quotes against superseded evidence.
Approve ==
    /\ reviewed # 0 /\ pending # 0
    /\ approved' = pending /\ pending' = 0
    /\ active' = IF corrected = "none" THEN {approved'} ELSE {4}
    /\ lines' = IF scenario = "review" /\ approved' = 2 THEN {"new"}
                ELSE IF corrected = "none" THEN {"old"} ELSE {"old", "new"}
    /\ UNCHANGED <<scenario, reviewed, corrected, digestSaved, evidence, shown,
                   Event, Affinity>>

\* Delayed group digest carries an inference, not a superseded owner quote.
SaveDigest ==
    /\ scenario = "digest" /\ ~digestSaved
    /\ digestSaved' = TRUE
    /\ active' = IF corrected = "none" THEN {2} ELSE {3}
    /\ lines' = IF corrected = "none" THEN {"old"} ELSE {"new", "old"}
    /\ UNCHANGED <<scenario, pending, reviewed, approved, corrected, evidence, shown,
                   Event, Affinity>>

\* Read the seeded group card before its first edit. Both evidence rows are active.
Source(i) == IF i = 2 /\ evidence = "mixed" THEN "privateB" ELSE "groupA"
Visible(i) == Source(i) = "groupA"

ReadCard ==
    /\ scenario = "digest" /\ shown = "unread" /\ active = {1}
    /\ shown' = IF (\A i \in 1..2 : Visible(i)) THEN "yes" ELSE "no"
    /\ UNCHANGED <<scenario, pending, reviewed, approved, active, lines, corrected,
                   digestSaved, evidence, Event, Affinity>>

\* Old event 1 belongs to the caller. 2 exists, 3 is missing. SQL checks only 1.
\* Retry a valid link once. Invalid targets already constitute a witness.
LinksComplete == attempts = 2 \/ (attempts = 1 /\ eventLink # 2)

LinkEvent ==
    /\ ~LinksComplete
    /\ attempts' = attempts + 1
    /\ eventLink' \in (IF eventLink = 0 THEN {1, 2, 3} ELSE {eventLink})
    /\ UNCHANGED <<Card, Affinity>>

Decay == IF due /\ ~pinned /\ score # 50 THEN 1 ELSE 0

Sweep ==
    /\ sweeps < 2
    /\ sweeps' = sweeps + 1
    /\ score' = score - Decay /\ version' = version + Decay
    /\ due' = FALSE
    /\ allDecay' = allDecay + Decay
    /\ UNCHANGED <<Card, Event, pinned, manual, auto, staleApplied>>

\* UI captured version 1. The route also accepts a missing or null expectedVersion.
OwnerAffinity ==
    /\ manual = "waiting"
    /\ \E guarded \in BOOLEAN, choice \in {"set", "pin", "reset"} :
        /\ manual' = IF guarded /\ version # 1 THEN "conflict" ELSE choice
        /\ LET d == IF manual' = "pin" THEN Decay ELSE 0
           IN /\ score' = CASE manual' = "set" -> 80 [] manual' = "reset" -> 50
                               [] OTHER -> score - d
              /\ version' = IF manual' = "conflict" THEN version ELSE version + d + 1
              /\ allDecay' = allDecay + d
        /\ pinned' = (manual' = "pin")
        /\ due' = (due /\ manual' = "conflict")
    /\ UNCHANGED <<Card, Event, sweeps, auto, staleApplied>>

\* One outstanding +3 interaction at version 1, with unused daily capacity.
AutomatedAffinity ==
    /\ auto = "waiting"
    /\ auto' = IF ~pinned /\ version = 1 THEN "applied" ELSE "refused"
    /\ staleApplied' = (auto' = "applied" /\ manual \in {"pin", "set", "reset"})
    /\ IF auto' = "applied"
       THEN /\ score' = (score - Decay) + 3 /\ version' = version + Decay + 1
            /\ allDecay' = allDecay + Decay /\ due' = FALSE
       ELSE UNCHANGED <<score, version, allDecay, due>>
    /\ UNCHANGED <<Card, Event, manual, pinned, sweeps>>

Done == pending = 0 /\ (scenario # "digest" \/ (digestSaved /\ corrected # "none"))
        /\ LinksComplete /\ sweeps = 2 /\ manual # "waiting" /\ auto # "waiting"
        /\ UNCHANGED vars

Next == ReviewPending
     \/ ReplacePending
     \/ OwnerCorrection
     \/ Approve
     \/ SaveDigest
     \/ ReadCard
     \/ LinkEvent
     \/ Sweep
     \/ OwnerAffinity
     \/ AutomatedAffinity
     \/ Done

Spec == Init /\ [][Next]_vars
====
