---- MODULE VisualInputAdmission ----
(* Sync commit: 799517c8
 * HER visual admission from receipt to model submission
 *)
EXTENDS Naturals, FiniteSets

VARIABLES scenario, phase, msg, revision, route, captured, receipts, verified, consumed,
              clipped, badOffer, qualified, charged, elapsed, prepared, live, wire, finalOK, sent,
              backupSent, archive, escaped, readMask, rawAtCapture, localCount
vars == <<scenario, phase, msg, revision, route, captured, receipts, verified, consumed,
              clipped, badOffer, qualified, charged, elapsed, prepared, live, wire, finalOK, sent,
              backupSent, archive, escaped, readMask, rawAtCapture, localCount>>

Messages == 1..2
Cases == {"both","denied","replay","missingAdmission","foreign","wrongMessage",
          "oldEpoch","noEpoch","wrongSeq","missingOrigin","withdrawn","heavy","slow"}
\* One opening row (first generation, optional epoch) then one live arrival.
Original == IF scenario \in {"denied","replay"} THEN {1} ELSE Messages
Cost == IF scenario = "heavy" THEN 2 ELSE 1
TimeCost == IF scenario = "slow" THEN 2 ELSE 1
RequestCount == 1
KeyMatches == msg = 1 \/ scenario # "foreign"
IdMatches == msg = 1 \/ scenario # "wrongMessage"
Epoch == IF msg = 1 \/ scenario = "noEpoch" THEN 0
         ELSE IF scenario = "oldEpoch" THEN 2 ELSE 1
EpochFits == Epoch = 1 \/ (msg = 1 /\ Epoch = 0)
ReadAllowed == msg = 1 \/ (scenario # "missingOrigin" /\ readMask)
RowMatches == msg = 1 \/ scenario # "wrongSeq"

Init ==
    /\ scenario \in Cases
    /\ phase = "capture" /\ msg = 1 /\ revision = 1 /\ route = "primary"
    /\ readMask = TRUE /\ rawAtCapture = {}
    /\ captured = {} /\ receipts = {} /\ verified = FALSE
    /\ consumed = {} /\ clipped = FALSE /\ badOffer = FALSE
    /\ qualified = {} /\ charged = 0 /\ elapsed = 0 /\ localCount = 0
    /\ prepared = {} /\ live = {} /\ wire = {} /\ finalOK = FALSE
    /\ sent = {} /\ backupSent = {} /\ archive = {} /\ escaped = {}

\* A policy edit is independent even between the last read and submission.
Revise ==
    /\ revision = 1 /\ phase # "done"
    /\ revision' = 2
    /\ UNCHANGED <<scenario, phase, msg, route, captured, receipts, verified, consumed, clipped,
              badOffer, qualified, charged, elapsed, prepared, live, wire, finalOK, sent,
              backupSent, archive, escaped, readMask, rawAtCapture, localCount>>

Capture ==
    /\ phase = "capture"
    /\ rawAtCapture' = IF msg \in Original THEN rawAtCapture \cup {msg} ELSE rawAtCapture
    /\ captured' = IF msg \in Original THEN captured \cup {msg} ELSE captured
    /\ phase' = "grant"
    /\ UNCHANGED <<scenario, msg, revision, route, receipts, verified, consumed, clipped, badOffer,
              qualified, charged, elapsed, prepared, live, wire, finalOK, sent, backupSent, archive,
              escaped, readMask, localCount>>

Bind ==
    /\ phase = "grant"
    /\ phase' = IF msg \in captured /\ KeyMatches /\ IdMatches
                    /\ (msg = 1 \/ scenario # "missingAdmission")
                THEN "publish" ELSE "done"
    /\ UNCHANGED <<scenario, msg, revision, route, captured, receipts, verified, consumed, clipped,
              badOffer, qualified, charged, elapsed, prepared, live, wire, finalOK, sent,
              backupSent, archive, escaped, readMask, rawAtCapture, localCount>>

Publish ==
    /\ phase = "publish"
    /\ receipts' = IF EpochFits THEN receipts \cup {msg} ELSE receipts
    /\ phase' = IF msg \in receipts' THEN "restrict" ELSE "done"
    /\ UNCHANGED <<scenario, msg, revision, route, captured, verified, consumed, clipped, badOffer,
              qualified, charged, elapsed, prepared, live, wire, finalOK, sent, backupSent, archive,
              escaped, readMask, rawAtCapture, localCount>>

Restrict ==
    /\ phase = "restrict"
    /\ readMask' = (readMask /\ (msg = 1 \/ scenario # "withdrawn"))
    /\ phase' = "view"
    /\ UNCHANGED <<scenario, msg, revision, route, captured, receipts, verified, consumed, clipped,
              badOffer, qualified, charged, elapsed, prepared, live, wire, finalOK, sent,
              backupSent, archive, escaped, rawAtCapture, localCount>>

\* A clipped tool projection is distinct from a complete compact preview.
Clip ==
    /\ phase = "view" /\ msg = 2 /\ ~clipped
    /\ clipped' = TRUE
    /\ phase' = "partial"
    /\ UNCHANGED <<scenario, msg, revision, route, captured, receipts, verified, consumed, badOffer,
              qualified, charged, elapsed, prepared, live, wire, finalOK, sent, backupSent, archive,
              escaped, readMask, rawAtCapture, localCount>>

RetryRead ==
    /\ phase = "partial"
    /\ phase' = "view"
    /\ UNCHANGED <<scenario, msg, revision, route, captured, receipts, verified, consumed, clipped,
              badOffer, qualified, charged, elapsed, prepared, live, wire, finalOK, sent,
              backupSent, archive, escaped, readMask, rawAtCapture, localCount>>

Preflight ==
    /\ phase = "view" /\ revision = 1
    /\ phase' = "position"
    /\ UNCHANGED <<scenario, msg, revision, route, captured, receipts, verified, consumed, clipped,
              badOffer, qualified, charged, elapsed, prepared, live, wire, finalOK, sent,
              backupSent, archive, escaped, readMask, rawAtCapture, localCount>>

Position ==
    /\ phase = "position"
    /\ verified' = (RowMatches /\ ReadAllowed)
    /\ phase' = IF verified' THEN "take" ELSE "done"
    /\ UNCHANGED <<scenario, msg, revision, route, captured, receipts, consumed, clipped, badOffer,
              qualified, charged, elapsed, prepared, live, wire, finalOK, sent, backupSent, archive,
              escaped, readMask, rawAtCapture, localCount>>

Take ==
    /\ phase = "take" /\ verified /\ msg \in receipts
    /\ receipts' = receipts \ {msg}
    /\ consumed' = consumed \cup {msg}
    /\ badOffer' = (badOffer \/ ~verified \/ phase = "partial" \/ msg \in consumed)
    /\ phase' = "source"
    /\ UNCHANGED <<scenario, msg, revision, route, captured, verified, clipped, qualified, charged,
              elapsed, prepared, live, wire, finalOK, sent, backupSent, archive, escaped, readMask,
              rawAtCapture, localCount>>

\* Receipt::sources and the independent preflight check_grant.
Sources ==
    /\ phase = "source" /\ EpochFits /\ ReadAllowed
    /\ qualified' = qualified \cup {msg}
    /\ phase' = "check"
    /\ UNCHANGED <<scenario, msg, revision, route, captured, receipts, verified, consumed, clipped,
              badOffer, charged, elapsed, prepared, live, wire, finalOK, sent, backupSent, archive,
              escaped, readMask, rawAtCapture, localCount>>

CheckGrant ==
    /\ phase = "check" /\ revision = 1
    /\ phase' = "fetch"
    /\ UNCHANGED <<scenario, msg, revision, route, captured, receipts, verified, consumed, clipped,
              badOffer, qualified, charged, elapsed, prepared, live, wire, finalOK, sent,
              backupSent, archive, escaped, readMask, rawAtCapture, localCount>>

\* One item per append. Its local slot counter starts at zero.
AppendItem ==
    /\ phase = "fetch" /\ localCount < RequestCount /\ charged + Cost <= 2 /\ elapsed + TimeCost <= 2
    /\ prepared' = prepared \cup {msg}
    /\ live' = live \cup {msg}
    /\ localCount' = localCount + 1
    /\ charged' = charged + Cost /\ elapsed' = elapsed + TimeCost
    /\ phase' = "fit"
    /\ UNCHANGED <<scenario, msg, revision, route, captured, receipts, verified, consumed, clipped,
              badOffer, qualified, wire, finalOK, sent, backupSent, archive, escaped, readMask,
              rawAtCapture>>

Exhausted ==
    /\ phase = "fetch" /\ (charged + Cost > 2 \/ elapsed + TimeCost > 2)
    /\ phase' = "done"
    /\ UNCHANGED <<scenario, msg, revision, route, captured, receipts, verified, consumed, clipped,
              badOffer, qualified, charged, elapsed, prepared, live, wire, finalOK, sent,
              backupSent, archive, escaped, readMask, rawAtCapture, localCount>>

\* Trim under pressure. Failed proof reservation keeps the original (skip Trim).
Trim ==
    /\ phase = "fit" /\ msg = 2 /\ 1 \in live /\ 1 \in sent
    /\ archive' = archive \cup {1}
    /\ live' = live \ {1}
    /\ UNCHANGED <<scenario, phase, msg, revision, route, captured, receipts, verified, consumed,
              clipped, badOffer, qualified, charged, elapsed, prepared, wire, finalOK, sent,
              backupSent, escaped, readMask, rawAtCapture, localCount>>

Fit ==
    /\ phase = "fit" /\ revision = 1
    /\ wire' = IF route = "primary" THEN {msg} ELSE {}
    /\ phase' = IF wire' = {} THEN "done" ELSE "validate"
    /\ UNCHANGED <<scenario, msg, revision, route, captured, receipts, verified, consumed, clipped,
              badOffer, qualified, charged, elapsed, prepared, live, finalOK, sent, backupSent,
              archive, escaped, readMask, rawAtCapture, localCount>>

Validate ==
    /\ phase = "validate" /\ revision = 1
    /\ finalOK' = TRUE
    /\ phase' = "submit"
    /\ UNCHANGED <<scenario, msg, revision, route, captured, receipts, verified, consumed, clipped,
              badOffer, qualified, charged, elapsed, prepared, live, wire, sent, backupSent,
              archive, escaped, readMask, rawAtCapture, localCount>>

Withdraw ==
    /\ phase \in {"view","check","fit","validate"} /\ revision = 2
    /\ wire' = {}
    /\ live' = IF phase = "check" THEN live \cap sent ELSE live
    /\ phase' = "done"
    /\ UNCHANGED <<scenario, msg, revision, route, captured, receipts, verified, consumed, clipped,
              badOffer, qualified, charged, elapsed, prepared, finalOK, sent, backupSent, archive,
              escaped, readMask, rawAtCapture, localCount>>

Cancel ==
    /\ phase \in {"fetch","validate","submit"}
    /\ phase' = "done"
    /\ UNCHANGED <<scenario, msg, revision, route, captured, receipts, verified, consumed, clipped,
              badOffer, qualified, charged, elapsed, prepared, live, wire, finalOK, sent,
              backupSent, archive, escaped, readMask, rawAtCapture, localCount>>

Submit ==
    /\ phase = "submit" /\ finalOK
    /\ sent' = sent \cup wire
    /\ backupSent' = IF route = "fallback" THEN backupSent \cup wire ELSE backupSent
    /\ phase' = "response"
    /\ UNCHANGED <<scenario, msg, revision, route, captured, receipts, verified, consumed, clipped,
              badOffer, qualified, charged, elapsed, prepared, live, wire, finalOK, archive,
              escaped, readMask, rawAtCapture, localCount>>

RetryRoute ==
    /\ phase = "response" /\ route = "primary"
    /\ route' = "fallback" /\ wire' = {} /\ finalOK' = FALSE
    /\ phase' = "fit"
    /\ UNCHANGED <<scenario, msg, revision, captured, receipts, verified, consumed, clipped, badOffer,
              qualified, charged, elapsed, prepared, live, sent, backupSent, archive, escaped,
              readMask, rawAtCapture, localCount>>

Arrival ==
    /\ phase = "response" /\ msg = 1 /\ route = "primary"
    /\ localCount' = 0
    /\ msg' = 2 /\ verified' = FALSE /\ finalOK' = FALSE /\ wire' = {}
    /\ phase' = "capture"
    /\ UNCHANGED <<scenario, revision, route, captured, receipts, consumed, clipped, badOffer, qualified,
              charged, elapsed, prepared, live, sent, backupSent, archive, escaped, readMask,
              rawAtCapture>>

Echo ==
    /\ phase = "response"
    /\ escaped' = sent \ (live \cup archive)
    /\ phase' = "done"
    /\ UNCHANGED <<scenario, msg, revision, route, captured, receipts, verified, consumed, clipped,
              badOffer, qualified, charged, elapsed, prepared, live, wire, finalOK, sent,
              backupSent, archive, readMask, rawAtCapture, localCount>>

Done == phase = "done" /\ UNCHANGED vars

TypeOK ==
    /\ scenario \in Cases /\ msg \in Messages /\ revision \in 1..2
    /\ route \in {"primary","fallback"}
    /\ phase \in {"capture","grant","publish","restrict","view","position","partial","take","source",
                  "check","fetch","fit","validate","submit","response","done"}
    /\ {readMask, verified, clipped, badOffer, finalOK} \subseteq BOOLEAN
    /\ localCount \in 0..2 /\ charged \in 0..4 /\ elapsed \in 0..4
    /\ {rawAtCapture, captured, receipts, consumed, qualified, prepared, live, wire, sent,
        backupSent, archive, escaped} \subseteq SUBSET Messages

OriginalAdmissionCeiling ==
    /\ captured \subseteq rawAtCapture /\ rawAtCapture \subseteq Original /\ (receipts \cup consumed) \subseteq captured
    /\ qualified \subseteq consumed /\ prepared \subseteq qualified
    /\ (live \cup sent) \subseteq prepared

ExactSourceBinding ==
    /\ (2 \in receipts \cup consumed =>
           scenario \notin {"missingAdmission","foreign","wrongMessage","oldEpoch","noEpoch"})
    /\ (2 \in qualified \cup live \cup sent =>
           scenario \notin {"wrongSeq","withdrawn","missingOrigin"})
    /\ wire \subseteq live /\ (wire # {} => wire = {msg})

PrimaryRouteOnly ==
    backupSent = {} /\ (route = "fallback" => wire = {})

CompleteOfferRequired ==
    /\ ~badOffer /\ receipts \cap consumed = {}
    /\ (phase = "partial" => 2 \in receipts /\ 2 \notin consumed)
    /\ (msg \in consumed => verified)

SharedCapacityConserved ==
    /\ charged = Cardinality(prepared) * Cost /\ charged <= 2
    /\ elapsed = Cardinality(prepared) * TimeCost /\ elapsed <= 2
    /\ localCount <= RequestCount /\ Cardinality(prepared) <= RequestCount
    /\ Cardinality(live) <= RequestCount /\ Cardinality(wire) <= RequestCount

NoRetiredVisualReplay ==
    /\ sent \subseteq live \cup archive /\ archive \subseteq sent
    /\ archive \cap (live \cup wire) = {} /\ escaped = {}
    /\ (scenario = "replay" => 2 \notin sent \cup live)

Next ==
    \/ Revise
    \/ Capture
    \/ Bind
    \/ Publish
    \/ Restrict
    \/ Clip
    \/ RetryRead
    \/ Preflight
    \/ Position
    \/ Take
    \/ Sources
    \/ CheckGrant
    \/ AppendItem
    \/ Exhausted
    \/ Trim
    \/ Fit
    \/ Validate
    \/ Withdraw
    \/ Cancel
    \/ Submit
    \/ RetryRoute
    \/ Arrival
    \/ Echo
    \/ Done

Spec == Init /\ [][Next]_vars
====
