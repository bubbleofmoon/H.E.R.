---- MODULE OfflineEvaluationIsolation ----
(*
 * Sync commit: 99c66fd0
 * Offline evidence, blind votes and receipt claims
 *)
EXTENDS Naturals, Sequences

VARIABLES suite, stage, source, history, frozen, gold, hashed, arms, floors, destination, output, safe,
      checked, writes, session, vote, shown, observation, result, receipt, copied, verified, local, marker,
      allRuns
vars == <<suite, stage, source, history, frozen, gold, hashed, arms, floors, destination, output, safe,
      checked, writes, session, vote, shown, observation, result, receipt, copied, verified, local, marker,
      allRuns>>

People == 1..2
Images == 0..2
Replay == suite = "shadow"
Calibration == suite = "regression"
\* 0 denotes missing input. Both consumers have separate output directories
\* containing copies of the same development artifacts and one shared ledger.
Finished == IF Replay THEN stage \in {"report","refused"} ELSE (verified = People /\ local = People /\ marker # 0)

Init ==
    /\ suite \in {"shadow","regression"}
    /\ stage = "start"
    /\ source = 1
    /\ history = 0
    /\ frozen = 0
    /\ gold = 0
    /\ hashed = FALSE
    /\ arms = << <<0,0>>, <<0,0>> >>
    /\ floors = {}
    /\ destination = "none"
    /\ output \in (IF Replay THEN {"private","summary","input"} ELSE {"summary"})
    /\ safe = FALSE
    /\ checked = FALSE
    /\ writes = {}
    /\ session = FALSE
    /\ vote = FALSE
    /\ shown = FALSE
    /\ observation = "none"
    /\ result = "pending"
    /\ receipt = "empty"
    /\ copied = {}
    /\ verified = {}
    /\ local = {}
    /\ marker = 0
    /\ allRuns = <<>>

ReadRoot ==
    /\ Replay /\ stage = "start"
    /\ stage' = "admitted"
    /\ UNCHANGED <<suite, source, history, frozen, gold, hashed, arms, floors, destination, output, safe,
          checked, writes, session, vote, shown, observation, result, receipt, copied, verified, local,
          marker, allRuns>>

ValidateFloors ==
    /\ stage = "admitted"
    /\ stage' \in {"root","refused"}
    /\ UNCHANGED <<suite, source, history, frozen, gold, hashed, arms, floors, destination, output, safe,
          checked, writes, session, vote, shown, observation, result, receipt, copied, verified, local,
          marker, allRuns>>

CheckOutput ==
    /\ stage = "root"
    /\ safe' = (output # "input")
    /\ stage' = IF safe' THEN "config" ELSE "refused"
    /\ UNCHANGED <<suite, source, history, frozen, gold, hashed, arms, floors, destination, output, checked,
          writes, session, vote, shown, observation, result, receipt, copied, verified, local, marker,
          allRuns>>

ReadConfig ==
    /\ stage = "config"
    /\ stage' \in {"configured","refused"}
    /\ UNCHANGED <<suite, source, history, frozen, gold, hashed, arms, floors, destination, output, safe,
          checked, writes, session, vote, shown, observation, result, receipt, copied, verified, local,
          marker, allRuns>>

Isolate ==
    /\ stage = "configured"
    /\ destination' = "shadow"
    /\ stage' = "isolated"
    /\ UNCHANGED <<suite, source, history, frozen, gold, hashed, arms, floors, output, safe, checked, writes,
          session, vote, shown, observation, result, receipt, copied, verified, local, marker, allRuns>>

SelectHistory ==
    /\ stage = "isolated"
    /\ history' = source
    /\ stage' = "selected"
    /\ UNCHANGED <<suite, source, frozen, gold, hashed, arms, floors, destination, output, safe, checked,
          writes, session, vote, shown, observation, result, receipt, copied, verified, local, marker,
          allRuns>>

CheckGold ==
    \E ok \in BOOLEAN:
        /\ stage = "selected"
        /\ gold' = IF ok THEN history ELSE 0
        /\ stage' = IF ok THEN "gold" ELSE "refused"
        /\ UNCHANGED <<suite, source, history, frozen, hashed, arms, floors, destination, output, safe,
              checked, writes, session, vote, shown, observation, result, receipt, copied, verified, local,
              marker, allRuns>>

Freeze ==
    /\ stage = "gold"
    /\ frozen' = source
    /\ writes' = writes \cup {"copy"}
    /\ stage' = "frozen"
    /\ UNCHANGED <<suite, source, history, gold, hashed, arms, floors, destination, output, safe, checked,
          session, vote, shown, observation, result, receipt, copied, verified, local, marker, allRuns>>

HashInputs ==
    /\ stage = "frozen"
    /\ hashed' = TRUE
    /\ stage' = "ready"
    /\ UNCHANGED <<suite, source, history, frozen, gold, arms, floors, destination, output, safe, checked,
          writes, session, vote, shown, observation, result, receipt, copied, verified, local, marker,
          allRuns>>

SourceChanges ==
    /\ Replay /\ source = 1
    /\ source' = 2
    /\ UNCHANGED <<suite, stage, history, frozen, gold, hashed, arms, floors, destination, output, safe,
          checked, writes, session, vote, shown, observation, result, receipt, copied, verified, local,
          marker, allRuns>>

Baseline ==
    /\ stage = "ready"
    /\ arms' = [arms EXCEPT ![1] = <<history,frozen>>]
    /\ writes' = writes \cup {"baseline"}
    /\ stage' = "baseline"
    /\ UNCHANGED <<suite, source, history, frozen, gold, hashed, floors, destination, output, safe, checked,
          session, vote, shown, observation, result, receipt, copied, verified, local, marker, allRuns>>

Candidate ==
    /\ stage = "baseline"
    /\ arms' = [arms EXCEPT ![2] = <<history,frozen>>]
    /\ writes' = writes \cup {"candidate"}
    /\ stage' = IF output = "private" THEN "sample" ELSE "score"
    /\ UNCHANGED <<suite, source, history, frozen, gold, hashed, floors, destination, output, safe, checked,
          session, vote, shown, observation, result, receipt, copied, verified, local, marker, allRuns>>

RecheckPath ==
    \E stable \in BOOLEAN:
        /\ stage = "sample"
        /\ checked' = stable
        /\ stage' = IF stable THEN "link" ELSE "refused"
        /\ UNCHANGED <<suite, source, history, frozen, gold, hashed, arms, floors, destination, output, safe,
              writes, session, vote, shown, observation, result, receipt, copied, verified, local, marker,
              allRuns>>

LinkSample ==
    /\ stage = "link" /\ checked
    /\ writes' = writes \cup {"private"}
    /\ stage' = "score"
    /\ UNCHANGED <<suite, source, history, frozen, gold, hashed, arms, floors, destination, output, safe,
          checked, session, vote, shown, observation, result, receipt, copied, verified, local, marker,
          allRuns>>

CheckBaseline ==
    /\ stage = "score"
    /\ floors' = {1}
    /\ stage' = "second"
    /\ UNCHANGED <<suite, source, history, frozen, gold, hashed, arms, destination, output, safe, checked,
          writes, session, vote, shown, observation, result, receipt, copied, verified, local, marker,
          allRuns>>

CheckCandidate ==
    /\ stage = "second"
    /\ floors' = floors \cup {2}
    /\ stage' = "report"
    /\ UNCHANGED <<suite, source, history, frozen, gold, hashed, arms, destination, output, safe, checked,
          writes, session, vote, shown, observation, result, receipt, copied, verified, local, marker,
          allRuns>>

AdmitLocal ==
    \E ok \in BOOLEAN:
        /\ Calibration /\ destination = "none"
        /\ destination' = IF ok THEN "local" ELSE "refused"
        /\ UNCHANGED <<suite, stage, source, history, frozen, gold, hashed, arms, floors, output, safe,
              checked, writes, session, vote, shown, observation, result, receipt, copied, verified, local,
              marker, allRuns>>

CreateBlind ==
    /\ Calibration /\ ~session
    /\ session' = TRUE
    /\ UNCHANGED <<suite, stage, source, history, frozen, gold, hashed, arms, floors, destination, output,
          safe, checked, writes, vote, shown, observation, result, receipt, copied, verified, local, marker,
          allRuns>>

Vote ==
    /\ session /\ ~shown
    /\ vote' = TRUE
    /\ UNCHANGED <<suite, stage, source, history, frozen, gold, hashed, arms, floors, destination, output,
          safe, checked, writes, session, shown, observation, result, receipt, copied, verified, local,
          marker, allRuns>>

Reveal ==
    /\ session /\ ~shown
    /\ shown' = TRUE
    /\ UNCHANGED <<suite, stage, source, history, frozen, gold, hashed, arms, floors, destination, output,
          safe, checked, writes, session, vote, observation, result, receipt, copied, verified, local,
          marker, allRuns>>

Scenario ==
    \E o \in {"complete","missing","veto"}:
        /\ observation = "none"
        /\ observation' = o
        /\ UNCHANGED <<suite, stage, source, history, frozen, gold, hashed, arms, floors, destination,
              output, safe, checked, writes, session, vote, shown, result, receipt, copied, verified, local,
              marker, allRuns>>

Assess ==
    /\ observation # "none" /\ result = "pending"
    /\ result' = CASE observation = "missing" -> "unavailable" [] observation = "veto" -> "rejected" [] OTHER -> "passed"
    /\ UNCHANGED <<suite, stage, source, history, frozen, gold, hashed, arms, floors, destination, output,
          safe, checked, writes, session, vote, shown, observation, receipt, copied, verified, local, marker,
          allRuns>>

ClaimDevelopment ==
    /\ Calibration /\ receipt = "empty"
    /\ receipt' = "claimed"
    /\ UNCHANGED <<suite, stage, source, history, frozen, gold, hashed, arms, floors, destination, output,
          safe, checked, writes, session, vote, shown, observation, result, copied, verified, local, marker,
          allRuns>>

FreezeReceipt ==
    /\ receipt = "claimed"
    /\ receipt' = "stored"
    /\ UNCHANGED <<suite, stage, source, history, frozen, gold, hashed, arms, floors, destination, output,
          safe, checked, writes, session, vote, shown, observation, result, copied, verified, local, marker,
          allRuns>>

CopyReceipt ==
    \E i \in People:
        /\ receipt = "stored" /\ i \notin copied
        /\ copied' = copied \cup {i}
        /\ UNCHANGED <<suite, stage, source, history, frozen, gold, hashed, arms, floors, destination,
              output, safe, checked, writes, session, vote, shown, observation, result, receipt, verified,
              local, marker, allRuns>>

VerifyReceipt ==
    \E i \in People:
        /\ i \in copied /\ i \notin verified
        /\ verified' = verified \cup {i}
        /\ UNCHANGED <<suite, stage, source, history, frozen, gold, hashed, arms, floors, destination,
              output, safe, checked, writes, session, vote, shown, observation, result, receipt, copied,
              local, marker, allRuns>>

ClaimDirectory ==
    \E i \in People:
        /\ i \in verified /\ i \notin local
        /\ local' = local \cup {i}
        /\ UNCHANGED <<suite, stage, source, history, frozen, gold, hashed, arms, floors, destination,
              output, safe, checked, writes, session, vote, shown, observation, result, receipt, copied,
              verified, marker, allRuns>>

Consume ==
    \E i \in People:
        /\ i \in local /\ marker = 0
        /\ marker' = i
        /\ allRuns' = Append(allRuns,i)
        /\ UNCHANGED <<suite, stage, source, history, frozen, gold, hashed, arms, floors, destination,
              output, safe, checked, writes, session, vote, shown, observation, result, receipt, copied,
              verified, local>>

Done == (Finished /\ result # "pending" /\ (Replay \/ shown)) /\ UNCHANGED vars

Next ==
    \/ ReadRoot
    \/ ValidateFloors
    \/ CheckOutput
    \/ ReadConfig
    \/ Isolate
    \/ SelectHistory
    \/ CheckGold
    \/ Freeze
    \/ HashInputs
    \/ SourceChanges
    \/ Baseline
    \/ Candidate
    \/ RecheckPath
    \/ LinkSample
    \/ CheckBaseline
    \/ CheckCandidate
    \/ AdmitLocal
    \/ CreateBlind
    \/ Vote
    \/ Reveal
    \/ Scenario
    \/ Assess
    \/ ClaimDevelopment
    \/ FreezeReceipt
    \/ CopyReceipt
    \/ VerifyReceipt
    \/ ClaimDirectory
    \/ Consume
    \/ Done

Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ suite \in {"shadow","regression"}
    /\ stage \in {"start","admitted","root","config","configured","isolated","selected","gold","frozen","ready","baseline","sample","link","score","second","report","refused"}
    /\ source \in People /\ history \in Images /\ frozen \in Images /\ gold \in Images
    /\ hashed \in BOOLEAN /\ arms \in [People -> (Images \X Images)] /\ floors \subseteq People
    /\ destination \in {"none","local","shadow","refused","live"}
    /\ output \in {"summary","private","input"} /\ safe \in BOOLEAN /\ checked \in BOOLEAN
    /\ writes \subseteq {"copy","baseline","candidate","private","input"}
    /\ session \in BOOLEAN /\ vote \in BOOLEAN /\ shown \in BOOLEAN
    /\ observation \in {"none","complete","missing","veto"}
    /\ result \in {"pending","passed","unavailable","rejected"}
    /\ receipt \in {"empty","claimed","stored"}
    /\ copied \subseteq People /\ verified \subseteq People /\ local \subseteq People /\ marker \in Images /\ allRuns \in Seq(People)

SourceImmutable ==
    /\ "input" \notin writes
    /\ "private" \in writes => safe /\ checked /\ output = "private"

OfflineDestinationsOnly ==
    /\ destination # "live"
    /\ "baseline" \in writes => destination = "shadow"

ComparableArms ==
    /\ \A i \in People : arms[i] # <<0,0>> => hashed /\ gold = history /\ history # 0 /\ frozen # 0 /\ arms[i] = <<history,frozen>>
    /\ stage = "report" => floors = People /\ arms[1] = arms[2]

NoPrematureReveal ==
    /\ shown => vote

OneUseRegressionReceipt ==
    /\ Len(allRuns) <= 1
    /\ local \subseteq verified /\ verified \subseteq copied
    /\ \A j \in DOMAIN allRuns : allRuns[j] \in local /\ marker = allRuns[j]

MissingEvidenceIsInconclusive ==
    /\ result = "passed" => observation = "complete"
    /\ observation = "missing" => result \in {"pending","unavailable"}

====
