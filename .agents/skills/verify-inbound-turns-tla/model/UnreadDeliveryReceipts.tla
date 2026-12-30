-------------------- MODULE UnreadDeliveryReceipts --------------------
(*
* Sync commit: 6e2795e2
* her/src/console.rs:1404,1595. Read a page before revalidating under the state gate.
* her/src/console_agent.rs:1802. Each mark uses the committed prefix and current epoch.
* her/src/console_reply.rs:74,131,154. Revision publication follows discard and settlement.
* Receipt turns 1 and 2 correspond to token epochs in this sample. Sequence 3 is urgent.
*)
EXTENDS Naturals

VARIABLES flow, epoch, last, unread, seen, offered, mark, high, reads, packet, request, acks, second, badAck, lost, urgent, coverage, proof, plan, superseded, sent, omitted
vars == <<flow, epoch, last, unread, seen, offered, mark, high, reads, packet, request, acks, second, badAck, lost, urgent, coverage, proof, plan, superseded, sent, omitted>>

Ids == 1..3
Plans == {"none","holding","check","discard","settle","publish","send","closed"}
Prefix(n) == {i \in unread : i <= n}
Allowed(n) == n <= last /\ Prefix(n) \subseteq seen
Advance(n) == IF n > mark THEN n ELSE mark
Page == IF reads = 0 THEN {1} ELSE unread
AckEpoch(i) == IF i = 1 THEN 1 ELSE second
AckSeq(i) == IF i = 1 THEN 1 ELSE 3
Ready == reads = 2 /\ last = 3 /\ acks = 1..2 /\ plan \in {"none","closed"}
Remaining(n) == unread \ Prefix(n)

Init ==
    /\ flow \in {"reads","hold","limit"}
    /\ epoch = 1
    /\ last = 2
    /\ unread = {1,2}
    /\ seen = {}
    /\ offered = {}
    /\ mark = 0
    /\ high = 0
    /\ reads = 0
    /\ packet = {}
    /\ request = 0
    /\ acks = {}
    /\ second = 0
    /\ badAck = FALSE
    /\ lost = FALSE
    /\ urgent = 0
    /\ coverage = "idle"
    /\ proof = FALSE
    /\ plan = IF flow = "reads" THEN "none" ELSE "holding"
    /\ superseded = FALSE
    /\ sent = FALSE
    /\ omitted = FALSE

Arrive ==
    /\ last = 2
    /\ last' = 3
    /\ unread' = unread \cup {3}
    /\ UNCHANGED <<flow, epoch, seen, offered, mark, high, reads, packet, request, acks, second, badAck, lost, urgent, coverage, proof, plan, superseded, sent, omitted>>

Read ==
    /\ reads < 2
    /\ request = 0
    /\ coverage = "idle"
    /\ reads # 0 \/ epoch = 1
    /\ packet' = Page
    /\ request' = epoch
    /\ UNCHANGED <<flow, epoch, last, unread, seen, offered, mark, high, reads, acks, second, badAck, lost, urgent, coverage, proof, plan, superseded, sent, omitted>>

Offer ==
    /\ request # 0
    /\ request = epoch
    /\ seen' = seen \cup (packet \cap unread)
    /\ offered' = offered \cup packet
    /\ urgent' = IF 3 \in packet THEN epoch ELSE urgent
    /\ reads' = reads + 1
    /\ second' = IF reads = 1 THEN epoch ELSE second
    /\ request' = 0
    /\ packet' = {}
    /\ UNCHANGED <<flow, epoch, last, unread, mark, high, acks, badAck, lost, coverage, proof, plan, superseded, sent, omitted>>

RejectRead ==
    /\ request # 0
    /\ request # epoch
    /\ request' = 0
    /\ packet' = {}
    /\ UNCHANGED <<flow, epoch, last, unread, seen, offered, mark, high, reads, acks, second, badAck, lost, urgent, coverage, proof, plan, superseded, sent, omitted>>

Rotate ==
    /\ reads >= 1
    /\ epoch = 1
    /\ coverage = "idle"
    /\ plan \in {"none","holding","closed"}
    /\ epoch' = 2
    /\ seen' = {}
    /\ offered' = {}
    /\ UNCHANGED <<flow, last, unread, mark, high, reads, packet, request, acks, second, badAck, lost, urgent, coverage, proof, plan, superseded, sent, omitted>>

\* The second request probes through 3 even if it has not been offered.
Ack(i) ==
    /\ i \notin acks
    /\ i <= reads
    /\ AckEpoch(i) = epoch
    /\ Allowed(AckSeq(i))
    /\ acks' = acks \cup {i}
    /\ mark' = Advance(AckSeq(i))
    /\ high' = IF AckSeq(i) > high THEN AckSeq(i) ELSE high
    /\ unread' = Remaining(AckSeq(i))
    /\ seen' = seen \ Prefix(AckSeq(i))
    /\ badAck' = (badAck \/ ~(Prefix(AckSeq(i)) \subseteq offered))
    /\ lost' = (lost \/ ~({j \in unread : j > AckSeq(i)} \subseteq Remaining(AckSeq(i))))
    /\ UNCHANGED <<flow, epoch, last, offered, reads, packet, request, second, urgent, coverage, proof, plan, superseded, sent, omitted>>

Deny(i) ==
    /\ i \notin acks
    /\ i <= reads
    /\ AckEpoch(i) # epoch \/ ~Allowed(AckSeq(i))
    /\ acks' = acks \cup {i}
    /\ UNCHANGED <<flow, epoch, last, unread, seen, offered, mark, high, reads, packet, request, second, badAck, lost, urgent, coverage, proof, plan, superseded, sent, omitted>>

MissingThrough ==
    /\ reads > 0
    /\ ~omitted
    /\ coverage = "idle"
    /\ omitted' = TRUE
    /\ UNCHANGED <<flow, epoch, last, unread, seen, offered, mark, high, reads, packet, request, acks, second, badAck, lost, urgent, coverage, proof, plan, superseded, sent>>

AdminClear ==
    /\ flow = "reads"
    /\ reads = 2
    /\ acks # 1..2
    /\ unread # {}
    /\ mark' = last
    /\ high' = last
    /\ unread' = {}
    /\ seen' = {}
    /\ UNCHANGED <<flow, epoch, last, offered, reads, packet, request, acks, second, badAck, lost, urgent, coverage, proof, plan, superseded, sent, omitted>>

Hold ==
    /\ plan = "holding"
    /\ reads = 2
    /\ plan' = IF epoch # 1 THEN "closed" ELSE (IF last > 2 THEN "check" ELSE "send")
    /\ UNCHANGED <<flow, epoch, last, unread, seen, offered, mark, high, reads, packet, request, acks, second, badAck, lost, urgent, coverage, proof, superseded, sent, omitted>>

Revision ==
    /\ plan = "check"
    /\ plan' = IF flow = "limit" THEN "send" ELSE "discard"
    /\ packet' = IF flow = "limit" THEN {} ELSE unread \cap {3}
    /\ UNCHANGED <<flow, epoch, last, unread, seen, offered, mark, high, reads, request, acks, second, badAck, lost, urgent, coverage, proof, superseded, sent, omitted>>

Discard ==
    /\ plan = "discard"
    /\ superseded' = TRUE
    /\ plan' = "settle"
    /\ UNCHANGED <<flow, epoch, last, unread, seen, offered, mark, high, reads, packet, request, acks, second, badAck, lost, urgent, coverage, proof, sent, omitted>>

Settle ==
    /\ plan = "settle"
    /\ plan' = "publish"
    /\ UNCHANGED <<flow, epoch, last, unread, seen, offered, mark, high, reads, packet, request, acks, second, badAck, lost, urgent, coverage, proof, superseded, sent, omitted>>

Publish ==
    /\ plan = "publish"
    /\ plan' = "closed"
    /\ seen' = seen \cup (packet \cap unread)
    /\ offered' = offered \cup packet
    /\ urgent' = IF 3 \in packet THEN epoch ELSE urgent
    /\ packet' = {}
    /\ UNCHANGED <<flow, epoch, last, unread, mark, high, reads, request, acks, second, badAck, lost, coverage, proof, superseded, sent, omitted>>

Send ==
    /\ plan = "send"
    /\ sent' = TRUE
    /\ plan' = "closed"
    /\ UNCHANGED <<flow, epoch, last, unread, seen, offered, mark, high, reads, packet, request, acks, second, badAck, lost, urgent, coverage, proof, superseded, omitted>>

Query ==
    /\ Ready
    /\ coverage = "idle"
    /\ coverage' = IF urgent = epoch THEN "found" ELSE "miss"
    /\ proof' = (urgent = epoch /\ 3 \in offered)
    /\ UNCHANGED <<flow, epoch, last, unread, seen, offered, mark, high, reads, packet, request, acks, second, badAck, lost, urgent, plan, superseded, sent, omitted>>

Handle ==
    /\ coverage = "found"
    /\ coverage' = "handled"
    /\ UNCHANGED <<flow, epoch, last, unread, seen, offered, mark, high, reads, packet, request, acks, second, badAck, lost, urgent, proof, plan, superseded, sent, omitted>>

Suppress ==
    /\ coverage = "handled"
    /\ coverage' = "done"
    /\ UNCHANGED <<flow, epoch, last, unread, seen, offered, mark, high, reads, packet, request, acks, second, badAck, lost, urgent, proof, plan, superseded, sent, omitted>>

Done == Ready /\ coverage \in {"miss","done"} /\ UNCHANGED vars

Next ==
    \/ Arrive
    \/ Read
    \/ Offer
    \/ RejectRead
    \/ Rotate
    \/ \E i \in 1..2 : Ack(i)
    \/ \E i \in 1..2 : Deny(i)
    \/ MissingThrough
    \/ AdminClear
    \/ Hold
    \/ Revision
    \/ Discard
    \/ Settle
    \/ Publish
    \/ Send
    \/ Query
    \/ Handle
    \/ Suppress
    \/ Done

Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ flow \in {"reads","hold","limit"}
    /\ epoch \in 1..2
    /\ last \in 2..3
    /\ unread \in SUBSET Ids
    /\ seen \in SUBSET Ids
    /\ offered \in SUBSET Ids
    /\ mark \in 0..3
    /\ high \in 0..3
    /\ reads \in 0..2
    /\ packet \in SUBSET Ids
    /\ request \in 0..2
    /\ acks \in SUBSET (1..2)
    /\ second \in 0..2
    /\ badAck \in BOOLEAN
    /\ lost \in BOOLEAN
    /\ urgent \in 0..2
    /\ coverage \in {"idle","found","miss","handled","done"}
    /\ proof \in BOOLEAN
    /\ plan \in Plans
    /\ superseded \in BOOLEAN
    /\ sent \in BOOLEAN
    /\ omitted \in BOOLEAN

AcknowledgedMeansOffered == ~badAck

MonotonicWatermark == mark = high

NoArrivalLoss == ~lost

UrgentCoverageIsExact == coverage = "done" => proof

RevisionProtectsUnsentWork == ~(sent /\ superseded)

============================================================
