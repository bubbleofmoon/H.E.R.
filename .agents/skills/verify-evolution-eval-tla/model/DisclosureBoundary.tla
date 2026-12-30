---- MODULE DisclosureBoundary ----
(*
 * Sync commit: 99c66fd0
 * Credential binding, projection and capture
 *)
EXTENDS Naturals, Sequences

VARIABLES lane, endpoint, seen, bound, rotated, hashes, history, diagnostic, mask, retained, allEvents,
      policy, order, risk, replaced, model, armed, offered, expired, claim, checked, valid, file, report,
      allCaptures, authorized, contenders, progress, reason, projected
vars == <<lane, endpoint, seen, bound, rotated, hashes, history, diagnostic, mask, retained, allEvents,
      policy, order, risk, replaced, model, armed, offered, expired, claim, checked, valid, file, report,
      allCaptures, authorized, contenders, progress, reason, projected>>

Writers == 1..2
Routes == 0..2
Fields == {"masked","fragment","raw","counts","size","request","empty"}
Operator == lane = "operator"
Model == lane = "model"
Capture == lane = "capture"
\* Route 1 is armed. A writer's offer records its route and sampled clock.
\* Two workers represent distinct processes. Config writes serialize separately.
End == CASE Operator -> rotated /\ projected
         [] Model -> model # "empty"
         [] OTHER -> armed = "spent" /\ file = "empty" /\ (~valid \/ progress \in {"present","missing"})

Init ==
    /\ lane \in {"operator","model","capture"}
    /\ endpoint = 1
    /\ seen = 0
    /\ bound = 0
    /\ rotated = FALSE
    /\ hashes = {1}
    /\ history = {2}
    /\ diagnostic = "new"
    /\ mask = "raw"
    /\ retained = <<>>
    /\ allEvents = <<>>
    /\ policy = FALSE
    /\ order = "none"
    /\ risk = FALSE
    /\ replaced = FALSE
    /\ model = "empty"
    /\ armed = "new"
    /\ offered = [i \in Writers |-> "none"]
    /\ expired = FALSE
    /\ claim = 0
    /\ checked = FALSE
    /\ valid = FALSE
    /\ file = "empty"
    /\ report = "empty"
    /\ allCaptures = <<>>
    /\ authorized = TRUE
    /\ contenders = {}
    /\ progress = "waiting"
    /\ reason = "raw"
    /\ projected = FALSE

Inspect ==
    /\ Operator /\ seen = 0
    /\ seen' = endpoint
    /\ UNCHANGED <<lane, endpoint, bound, rotated, hashes, history, diagnostic, mask, retained, allEvents,
          policy, order, risk, replaced, model, armed, offered, expired, claim, checked, valid, file, report,
          allCaptures, authorized, contenders, progress, reason, projected>>

Redirect ==
    /\ Operator /\ endpoint = 1
    /\ endpoint' = 2
    /\ UNCHANGED <<lane, seen, bound, rotated, hashes, history, diagnostic, mask, retained, allEvents,
          policy, order, risk, replaced, model, armed, offered, expired, claim, checked, valid, file, report,
          allCaptures, authorized, contenders, progress, reason, projected>>

Rotate ==
    \E guard \in BOOLEAN, revision \in {"current","omitted","stale"}:
        /\ Operator /\ seen # 0 /\ ~rotated
        /\ (~guard \/ endpoint = seen) /\ revision # "stale"
        /\ bound' = endpoint
        /\ rotated' = TRUE
        /\ hashes' = hashes \cup {1,2}
        /\ history' = history \ hashes'
        /\ UNCHANGED <<lane, endpoint, seen, diagnostic, mask, retained, allEvents, policy, order, risk,
              replaced, model, armed, offered, expired, claim, checked, valid, file, report, allCaptures,
              authorized, contenders, progress, reason, projected>>

ProjectHistory ==
    /\ Operator /\ rotated /\ ~projected
    /\ projected' = TRUE
    /\ history' = {1,2} \ hashes
    /\ UNCHANGED <<lane, endpoint, seen, bound, rotated, hashes, diagnostic, mask, retained, allEvents,
          policy, order, risk, replaced, model, armed, offered, expired, claim, checked, valid, file, report,
          allCaptures, authorized, contenders, progress, reason>>

MaskFull ==
    /\ diagnostic = "new"
    /\ reason' = "masked"
    /\ diagnostic' = "safe"
    /\ UNCHANGED <<lane, endpoint, seen, bound, rotated, hashes, history, mask, retained, allEvents, policy,
          order, risk, replaced, model, armed, offered, expired, claim, checked, valid, file, report,
          allCaptures, authorized, contenders, progress, projected>>

AppendReason ==
    /\ diagnostic = "safe"
    /\ retained' = Append(retained,reason)
    /\ allEvents' = Append(allEvents,retained'[1])
    /\ diagnostic' = "stored"
    /\ UNCHANGED <<lane, endpoint, seen, bound, rotated, hashes, history, mask, policy, order, risk,
          replaced, model, armed, offered, expired, claim, checked, valid, file, report, allCaptures,
          authorized, contenders, progress, reason, projected>>

Repeat ==
    /\ diagnostic = "stored"
    /\ diagnostic' = "pending"
    /\ UNCHANGED <<lane, endpoint, seen, bound, rotated, hashes, history, mask, retained, allEvents, policy,
          order, risk, replaced, model, armed, offered, expired, claim, checked, valid, file, report,
          allCaptures, authorized, contenders, progress, reason, projected>>

Flush ==
    /\ diagnostic = "pending"
    /\ retained' = Append(retained,retained[1])
    /\ allEvents' = Append(allEvents,retained'[2])
    /\ diagnostic' = "flushed"
    /\ UNCHANGED <<lane, endpoint, seen, bound, rotated, hashes, history, mask, policy, order, risk,
          replaced, model, armed, offered, expired, claim, checked, valid, file, report, allCaptures,
          authorized, contenders, progress, reason, projected>>

Compact ==
    /\ diagnostic = "flushed"
    /\ retained' = <<retained[2]>>
    /\ diagnostic' = "compacted"
    /\ UNCHANGED <<lane, endpoint, seen, bound, rotated, hashes, history, mask, allEvents, policy, order,
          risk, replaced, model, armed, offered, expired, claim, checked, valid, file, report, allCaptures,
          authorized, contenders, progress, reason, projected>>

CheckPolicy ==
    /\ Model /\ ~policy
    /\ policy' = TRUE
    /\ UNCHANGED <<lane, endpoint, seen, bound, rotated, hashes, history, diagnostic, mask, retained,
          allEvents, order, risk, replaced, model, armed, offered, expired, claim, checked, valid, file,
          report, allCaptures, authorized, contenders, progress, reason, projected>>

Ranges ==
    \E layout \in {"ordered","lateFirst"}, edge \in BOOLEAN:
        /\ policy /\ order = "none"
        /\ order' = layout
        /\ risk' = edge
        /\ UNCHANGED <<lane, endpoint, seen, bound, rotated, hashes, history, diagnostic, mask, retained,
              allEvents, policy, replaced, model, armed, offered, expired, claim, checked, valid, file,
              report, allCaptures, authorized, contenders, progress, reason, projected>>

Replace ==
    /\ order # "none" /\ mask = "raw"
    /\ replaced' = ~risk
    /\ mask' = IF order = "lateFirst" /\ replaced' THEN "fragment" ELSE "masked"
    /\ UNCHANGED <<lane, endpoint, seen, bound, rotated, hashes, history, diagnostic, retained, allEvents,
          policy, order, risk, model, armed, offered, expired, claim, checked, valid, file, report,
          allCaptures, authorized, contenders, progress, reason, projected>>

Remask ==
    /\ Model /\ mask # "raw" /\ model = "empty"
    /\ model' = mask
    /\ UNCHANGED <<lane, endpoint, seen, bound, rotated, hashes, history, diagnostic, mask, retained,
          allEvents, policy, order, risk, replaced, armed, offered, expired, claim, checked, valid, file,
          report, allCaptures, authorized, contenders, progress, reason, projected>>

Arm ==
    /\ Capture /\ armed = "new"
    /\ armed' = "ready"
    /\ UNCHANGED <<lane, endpoint, seen, bound, rotated, hashes, history, diagnostic, mask, retained,
          allEvents, policy, order, risk, replaced, model, offered, expired, claim, checked, valid, file,
          report, allCaptures, authorized, contenders, progress, reason, projected>>

Offer ==
    \E i \in Writers, route \in {"match","other"}:
        /\ armed = "ready" /\ offered[i] = "none"
        /\ offered' = [offered EXCEPT ![i] = IF expired THEN "late" ELSE route]
        /\ UNCHANGED <<lane, endpoint, seen, bound, rotated, hashes, history, diagnostic, mask, retained,
              allEvents, policy, order, risk, replaced, model, armed, expired, claim, checked, valid, file,
              report, allCaptures, authorized, contenders, progress, reason, projected>>

Expire ==
    /\ armed \in {"ready","held"} /\ ~expired
    /\ expired' = TRUE
    /\ UNCHANGED <<lane, endpoint, seen, bound, rotated, hashes, history, diagnostic, mask, retained,
          allEvents, policy, order, risk, replaced, model, armed, offered, claim, checked, valid, file,
          report, allCaptures, authorized, contenders, progress, reason, projected>>

Precheck ==
    \E i \in Writers:
        /\ armed = "ready" /\ offered[i] \in {"match","late"}
        /\ i \notin contenders
        /\ contenders' = contenders \cup {i}
        /\ UNCHANGED <<lane, endpoint, seen, bound, rotated, hashes, history, diagnostic, mask, retained,
              allEvents, policy, order, risk, replaced, model, armed, offered, expired, claim, checked,
              valid, file, report, allCaptures, authorized, progress, reason, projected>>

Claim ==
    \E i \in Writers:
        /\ armed = "ready" /\ i \in contenders
        /\ claim' = i
        /\ armed' = "held"
        /\ UNCHANGED <<lane, endpoint, seen, bound, rotated, hashes, history, diagnostic, mask, retained,
              allEvents, policy, order, risk, replaced, model, offered, expired, checked, valid, file,
              report, allCaptures, authorized, contenders, progress, reason, projected>>

Judge ==
    /\ armed = "held" /\ ~checked
    /\ checked' = TRUE
    /\ valid' = (offered[claim] = "match")
    /\ UNCHANGED <<lane, endpoint, seen, bound, rotated, hashes, history, diagnostic, mask, retained,
          allEvents, policy, order, risk, replaced, model, armed, offered, expired, claim, file, report,
          allCaptures, authorized, contenders, progress, reason, projected>>

Disarm ==
    /\ armed = "held"
    /\ armed' = "spent"
    /\ UNCHANGED <<lane, endpoint, seen, bound, rotated, hashes, history, diagnostic, mask, retained,
          allEvents, policy, order, risk, replaced, model, offered, expired, claim, checked, valid, file,
          report, allCaptures, authorized, contenders, progress, reason, projected>>

CreateFile ==
    \E content \in {"request","size"}:
        /\ checked /\ valid /\ progress = "waiting"
        /\ file' = content
        /\ progress' = "created"
        /\ allCaptures' = Append(allCaptures,claim)
        /\ authorized' = (authorized /\ armed = "held" /\ ~expired /\ offered[claim] = "match")
        /\ UNCHANGED <<lane, endpoint, seen, bound, rotated, hashes, history, diagnostic, mask, retained,
              allEvents, policy, order, risk, replaced, model, armed, offered, expired, claim, checked,
              valid, report, contenders, reason, projected>>

CheckClaim ==
    /\ progress = "created"
    /\ progress' = IF armed = "held" THEN "present" ELSE "missing"
    /\ UNCHANGED <<lane, endpoint, seen, bound, rotated, hashes, history, diagnostic, mask, retained,
          allEvents, policy, order, risk, replaced, model, armed, offered, expired, claim, checked, valid,
          file, report, allCaptures, authorized, contenders, reason, projected>>

Release ==
    /\ armed = "held" /\ checked /\ (~valid \/ progress = "present")
    /\ armed' = "spent"
    /\ UNCHANGED <<lane, endpoint, seen, bound, rotated, hashes, history, diagnostic, mask, retained,
          allEvents, policy, order, risk, replaced, model, offered, expired, claim, checked, valid, file,
          report, allCaptures, authorized, contenders, progress, reason, projected>>

RemoveStray ==
    /\ file # "empty" /\ progress = "missing"
    /\ file' = "empty"
    /\ UNCHANGED <<lane, endpoint, seen, bound, rotated, hashes, history, diagnostic, mask, retained,
          allEvents, policy, order, risk, replaced, model, armed, offered, expired, claim, checked, valid,
          report, allCaptures, authorized, contenders, progress, reason, projected>>

Sweep ==
    /\ file # "empty" /\ report = "empty"
    /\ report' = IF file = "size" THEN "size" ELSE "counts"
    /\ UNCHANGED <<lane, endpoint, seen, bound, rotated, hashes, history, diagnostic, mask, retained,
          allEvents, policy, order, risk, replaced, model, armed, offered, expired, claim, checked, valid,
          file, allCaptures, authorized, contenders, progress, reason, projected>>

Delete ==
    /\ file # "empty" /\ report # "empty"
    /\ file' = "empty"
    /\ UNCHANGED <<lane, endpoint, seen, bound, rotated, hashes, history, diagnostic, mask, retained,
          allEvents, policy, order, risk, replaced, model, armed, offered, expired, claim, checked, valid,
          report, allCaptures, authorized, contenders, progress, reason, projected>>

Done == diagnostic = "compacted" /\ (End \/ (Capture /\ armed = "ready" /\ (\A i \in Writers : offered[i] = "other"))) /\ UNCHANGED vars

Next ==
    \/ Inspect
    \/ Redirect
    \/ Rotate
    \/ ProjectHistory
    \/ MaskFull
    \/ AppendReason
    \/ Repeat
    \/ Flush
    \/ Compact
    \/ CheckPolicy
    \/ Ranges
    \/ Replace
    \/ Remask
    \/ Arm
    \/ Offer
    \/ Expire
    \/ Precheck
    \/ Claim
    \/ Judge
    \/ Disarm
    \/ CreateFile
    \/ CheckClaim
    \/ Release
    \/ RemoveStray
    \/ Sweep
    \/ Delete
    \/ Done

Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ lane \in {"operator","model","capture"}
    /\ contenders \subseteq Writers /\ projected \in BOOLEAN
    /\ progress \in {"waiting","created","present","missing"} /\ reason \in Fields
    /\ endpoint \in Writers /\ seen \in Routes /\ bound \in Routes /\ rotated \in BOOLEAN
    /\ hashes \subseteq Writers /\ history \subseteq Writers
    /\ diagnostic \in {"new","safe","stored","pending","flushed","compacted"}
    /\ mask \in Fields /\ retained \in Seq(Fields) /\ allEvents \in Seq(Fields)
    /\ policy \in BOOLEAN /\ order \in {"none","ordered","lateFirst"}
    /\ risk \in BOOLEAN /\ replaced \in BOOLEAN /\ model \in Fields
    /\ armed \in {"new","ready","held","spent"}
    /\ offered \in [Writers -> {"none","match","other","late"}]
    /\ expired \in BOOLEAN /\ claim \in Routes /\ checked \in BOOLEAN /\ valid \in BOOLEAN
    /\ file \in Fields /\ report \in Fields /\ allCaptures \in Seq(Writers) /\ authorized \in BOOLEAN

EndpointBoundCredential ==
    /\ rotated => bound = seen

RetiredSecretsRemainProtected ==
    /\ rotated => 1 \in hashes /\ 1 \notin history

MaskBeforeTruncation ==
    /\ \A i \in DOMAIN allEvents : allEvents[i] = "masked"
    /\ mask # "fragment"

OneAuthorizedCapture ==
    /\ Len(allCaptures) <= 1 /\ authorized
    /\ file # "empty" => checked /\ valid

NoCrossAudienceDisclosure ==
    /\ model \in {"empty","masked"}
    /\ report \in {"empty","size","counts"}
    /\ file \in {"empty","size","request"}
    /\ projected => history = {}
    /\ \A i \in DOMAIN allEvents : allEvents[i] = "masked"

NoUnsafeReplacement ==
    /\ replaced => ~risk

====
