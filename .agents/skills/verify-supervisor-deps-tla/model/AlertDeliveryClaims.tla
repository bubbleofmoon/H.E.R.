---- MODULE AlertDeliveryClaims ----
(*
 * Sync commit: 6e2795e2
 * One notice in runtime A. Runtime B can spend one same-process hourly slot.
 * The first worker can still own a delivery after its caller times out.
 * The retry may claim that incident once. No network request is assumed idempotent.
*)
EXTENDS Naturals
CONSTANT Channels

VARIABLES phase, channel, incident, job, owner, recipient, pending, first, second, other, charged, denied, closed, confirmed, stale, wrong, outcome, retry, own, busy, timedOut, eligible, disposition
vars == <<phase, channel, incident, job, owner, recipient, pending, first, second, other, charged, denied, closed, confirmed, stale, wrong, outcome, retry, own, busy, timedOut, eligible, disposition>>

AllChannels == {"backup","route","dependency","login","update"}
Confirmed == channel \in {"login","update"}
Phases == {"claim","admit","offer","deferred","checkOutcome","submit","check","checkpoint","send","settle","retry","end"}
Results == {"none","sent","refused","unknown"}

TypeOK ==
    /\ phase \in Phases
    /\ channel \in AllChannels
    /\ incident \in 1..2
    /\ job \in 1..2
    /\ owner \in 1..2
    /\ recipient \in 1..2
    /\ pending \in BOOLEAN
    /\ first \in BOOLEAN
    /\ second \in BOOLEAN
    /\ other \in {"none","notice","js","memory"}
    /\ charged \in BOOLEAN
    /\ denied \in BOOLEAN
    /\ closed \in BOOLEAN
    /\ confirmed \in BOOLEAN
    /\ stale \in BOOLEAN
    /\ wrong \in BOOLEAN
    /\ outcome \in Results
    /\ retry \in BOOLEAN
    /\ own \in {"absent","failed","other"}
    /\ busy \in BOOLEAN
    /\ timedOut \in BOOLEAN
    /\ eligible \in BOOLEAN
    /\ disposition \in {"open","seen","alerted","attempting","sent","unknown","notified"}

Init ==
    /\ phase = "claim"
    /\ channel \in Channels
    /\ incident = 1
    /\ job = 1
    /\ owner = 1
    /\ recipient = 1
    /\ pending = FALSE
    /\ first = FALSE
    /\ second = FALSE
    /\ other = "none"
    /\ charged = FALSE
    /\ denied = FALSE
    /\ closed = FALSE
    /\ confirmed = FALSE
    /\ stale = FALSE
    /\ wrong = FALSE
    /\ outcome = "none"
    /\ retry = FALSE
    /\ own \in IF channel = "update" THEN {"absent","failed","other"} ELSE {"absent"}
    /\ busy \in IF channel = "update" THEN BOOLEAN ELSE {FALSE}
    /\ timedOut = FALSE
    /\ eligible = FALSE
    /\ disposition = "open"

Claim ==
    /\ phase = "offer"
    /\ pending' = (channel # "dependency")
    /\ first' = (channel # "dependency")
    /\ recipient' = owner
    /\ disposition' = IF channel = "backup" THEN "seen" ELSE disposition
    /\ job' = incident
    /\ phase' = "admit"
    /\ UNCHANGED <<channel, incident, owner, second, other, charged, denied, closed, confirmed, stale, wrong, outcome, retry, own, busy, timedOut, eligible>>

Other ==
    /\ phase = "admit" /\ other = "none" /\ ~retry
    /\ other' \in {"notice","js","memory"}
    /\ UNCHANGED <<phase, channel, incident, job, owner, recipient, pending, first, second, charged, denied, closed, confirmed, stale, wrong, outcome, retry, own, busy, timedOut, eligible, disposition>>

Admit ==
    /\ phase = "admit"
    /\ denied' = (other = "notice")
    /\ charged' = ~denied'
    /\ phase' = IF denied' THEN "end" ELSE IF channel = "dependency" THEN "checkpoint" ELSE "submit"
    /\ UNCHANGED <<channel, incident, job, owner, recipient, pending, first, second, other, closed, confirmed, stale, wrong, outcome, retry, own, busy, timedOut, eligible, disposition>>

Submit ==
    /\ phase = "submit"
    /\ phase' \in {"check","end"}
    /\ UNCHANGED <<channel, incident, job, owner, recipient, pending, first, second, other, charged, denied, closed, confirmed, stale, wrong, outcome, retry, own, busy, timedOut, eligible, disposition>>

Rotate ==
    /\ phase \in {"admit","submit","check","checkpoint","send"} /\ owner = 1
    /\ owner' = 2
    /\ UNCHANGED <<phase, channel, incident, job, recipient, pending, first, second, other, charged, denied, closed, confirmed, stale, wrong, outcome, retry, own, busy, timedOut, eligible, disposition>>

Check ==
    /\ phase = "check"
    /\ eligible' = (recipient = owner)
    /\ phase' = IF eligible' THEN "checkpoint" ELSE "end"
    /\ UNCHANGED <<channel, incident, job, owner, recipient, pending, first, second, other, charged, denied, closed, confirmed, stale, wrong, outcome, retry, own, busy, timedOut, disposition>>

Checkpoint ==
    /\ phase = "checkpoint"
    /\ pending' = IF channel \in {"dependency","route"} THEN job = incident ELSE pending
    /\ first' = IF channel = "dependency" THEN TRUE ELSE first
    /\ disposition' = IF channel = "dependency" THEN "attempting"
        ELSE IF channel = "route" /\ job = incident THEN "alerted" ELSE disposition
    /\ phase' = IF channel = "route" /\ job # incident THEN "end" ELSE "send"
    /\ UNCHANGED <<channel, incident, job, owner, recipient, second, other, charged, denied, closed, confirmed, stale, wrong, outcome, retry, own, busy, timedOut, eligible>>

Replace ==
    /\ phase \in {"check","send","settle"} /\ incident = 1 /\ (Confirmed \/ channel = "route")
    /\ incident' = 2
    /\ disposition' = "open"
    /\ pending' = FALSE
    /\ UNCHANGED <<phase, channel, job, owner, recipient, first, second, other, charged, denied, closed, confirmed, stale, wrong, outcome, retry, own, busy, timedOut, eligible>>

Expire ==
    /\ phase = "check" /\ ~retry /\ job = incident /\ (Confirmed \/ channel = "route")
    /\ timedOut' = Confirmed
    /\ phase' = "retry"
    /\ UNCHANGED <<channel, incident, job, owner, recipient, pending, first, second, other, charged, denied, closed, confirmed, stale, wrong, outcome, retry, own, busy, eligible, disposition>>

Reclaim ==
    /\ phase = "retry"
    /\ disposition = "open"
    /\ second' = pending
    /\ retry' = TRUE
    /\ phase' = "check"
    /\ UNCHANGED <<channel, incident, job, owner, recipient, pending, first, other, charged, denied, closed, confirmed, stale, wrong, outcome, own, busy, timedOut, eligible, disposition>>

Send ==
    /\ phase = "send"
    /\ outcome' \in Results \ {"none"}
    /\ wrong' = (recipient # owner /\ outcome' # "refused")
    /\ phase' = "checkOutcome"
    /\ UNCHANGED <<channel, incident, job, owner, recipient, pending, first, second, other, charged, denied, closed, confirmed, stale, retry, own, busy, timedOut, eligible, disposition>>

Settle ==
    /\ phase = "settle"
    /\ LET matches == job = incident
           complete == matches /\ outcome = "sent" /\ ~timedOut
       IN /\ closed' = complete
          /\ confirmed' = (outcome = "sent")
          /\ pending' = IF matches THEN
                 (IF Confirmed THEN ~complete ELSE channel # "backup" /\ outcome = "refused")
                 ELSE pending
          /\ disposition' = IF ~matches \/ channel = "backup" THEN disposition
               ELSE IF channel = "route" THEN (IF outcome = "refused" THEN "open" ELSE "alerted")
               ELSE IF channel = "dependency" THEN (IF outcome = "refused" THEN "open" ELSE outcome)
               ELSE IF complete THEN "sent" ELSE disposition
          /\ stale' = (job # incident /\ (closed' \/ pending' \/ disposition' # disposition))
    /\ first' = FALSE
    /\ phase' = "end"
    /\ UNCHANGED <<channel, incident, job, owner, recipient, second, other, charged, denied, wrong, outcome, retry, own, busy, timedOut, eligible>>

Inspect ==
    /\ phase = "claim"
    /\ closed' \in IF channel = "login" THEN BOOLEAN ELSE {FALSE}
    /\ disposition' = IF closed' THEN "notified" ELSE "open"
    /\ phase' = IF closed' THEN "end"
        ELSE IF channel = "update" /\ busy /\ own # "other" THEN "deferred" ELSE "offer"
    /\ UNCHANGED <<channel, incident, job, owner, recipient, pending, first, second, other, charged, denied, confirmed, stale, wrong, outcome, retry, own, busy, timedOut, eligible>>

Result ==
    /\ phase = "checkOutcome"
    /\ timedOut' \in IF Confirmed /\ ~timedOut THEN BOOLEAN ELSE {timedOut}
    /\ phase' = "settle"
    /\ UNCHANGED <<channel, incident, job, owner, recipient, pending, first, second, other, charged, denied, closed, confirmed, stale, wrong, outcome, retry, own, busy, eligible, disposition>>

Done ==
    /\ phase \in {"end","deferred"}
    /\ UNCHANGED vars

Next ==
    \/ Claim
    \/ Other
    \/ Admit
    \/ Submit
    \/ Rotate
    \/ Check
    \/ Checkpoint
    \/ Replace
    \/ Expire
    \/ Reclaim
    \/ Send
    \/ Settle
    \/ Inspect
    \/ Result
    \/ Done

Spec == Init /\ [][Next]_vars

OneOutstandingClaim ==
    ~(first /\ second)

ConfirmationBeforeNotified ==
    Confirmed /\ closed => confirmed

CurrentRecipient ==
    ~wrong

BudgetIsolation ==
    ~denied /\ (charged => other # "notice")

StaleCompletionIgnored ==
    ~stale
====
