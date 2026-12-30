---------------- MODULE OwnerInteractionMailbox ----------------
(*
 * Sync commit: 6e2795e2
 * HER owner questions and group approval
 * Source mapping, bounds and expected counterexamples are in SKILL.md.
 *)
EXTENDS Naturals, Sequences

Requests == {1, 2}
Question == 1
Group == 2
Inputs == {"text", "approve", "deny", "wrongId", "mixedCase"}
VARIABLES used, slot, status, owner, bound, stop, display, offline, lost,
          input, sender, peek, worker, approval, sent, stolen, mismatch, leaked, late
LeaseVars == <<used, slot, status, owner, bound, stop, display, offline, lost>>
ReplyVars == <<input, sender, peek>>
EffectVars == <<worker, approval, sent>>
Flags == <<stolen, mismatch, leaked, late>>
vars == <<LeaseVars, ReplyVars, EffectVars, Flags>>

TypeOK ==
    /\ used \subseteq Requests /\ slot \in 0..2 /\ display \in 0..2 /\ lost \subseteq Requests
    /\ owner \in Requests /\ bound \in Requests /\ sender \in 0..2 /\ peek \in 0..2
    /\ status \in {"empty", "delivering", "delivered", "open", "text", "approve", "deny"}
    /\ stop \in {"none", "expiry", "cancel", "deadline"}
    /\ input \in Inputs \cup {"none"} /\ worker \in {"idle", "check", "ready"}
    /\ approval \in 0..2 /\ sent \in Seq(Requests) /\ Len(sent) <= 2
    /\ {offline, stolen, mismatch, leaked, late} \subseteq BOOLEAN

OneMailboxOwner == ~stolen
ReplyIdentity == ~mismatch
ApprovalCannotBecomeOrdinaryText == ~leaked
ExpiredMeansClosed == ~late
SingleUseGroupApproval == Len(sent) <= 1 /\ \A i \in 1..Len(sent) : sent[i] = approval /\ approval = Group
RestartDoesNotResumeLostContinuation == slot \notin lost /\ (Group \in lost => worker = "idle")

Init ==
    /\ used = {} /\ slot = 0 /\ status = "empty" /\ owner = 1 /\ bound = 1
    /\ stop = "none" /\ display = 0 /\ offline = FALSE /\ lost = {}
    /\ input = "none" /\ sender = 0 /\ peek = 0
    /\ worker = "idle" /\ approval = 0 /\ sent = <<>>
    /\ stolen = FALSE /\ mismatch = FALSE /\ leaked = FALSE /\ late = FALSE

Reserve ==
    /\ ~offline /\ worker = "idle" /\ slot = 0
    /\ \E r \in Requests \ used : slot' = r /\ used' = used \cup {r}
    /\ bound' = owner /\ stop' = "none" /\ status' = "delivering"
    /\ stolen' = (stolen \/ slot # 0)
    /\ UNCHANGED <<owner, display, offline, lost, ReplyVars, EffectVars, mismatch, leaked, late>>

Deliver ==
    /\ status = "delivering" /\ owner = bound /\ stop = "none"
    /\ status' = "delivered"
    /\ UNCHANGED <<used, slot, owner, bound, stop, display, offline, lost, ReplyVars, EffectVars, Flags>>

Confirm ==
    /\ status = "delivered" /\ stop = "none"
    /\ status' = "open" /\ display' = slot
    /\ UNCHANGED <<used, slot, owner, bound, stop, offline, lost, ReplyVars, EffectVars, Flags>>

\* Owner-private ingress. Non-text inputs are deferred by the reminder resolver.
Route ==
    /\ ~offline /\ status \in {"delivering", "delivered", "open"}
    /\ stop = "none" /\ input = "none" /\ owner = bound
    /\ input' \in Inputs /\ sender' = owner
    /\ UNCHANGED <<LeaseVars, peek, EffectVars, Flags>>

ClearInput == input' = "none" /\ sender' = 0 /\ peek' = 0

ReadSlot ==
    /\ input # "none" /\ peek = 0
    /\ IF status = "open" /\ sender = bound
       THEN /\ peek' = slot /\ UNCHANGED <<input, sender, leaked>>
       ELSE /\ ClearInput
            /\ LET forward == input = "text"
               IN leaked' = (leaked \/ (forward /\ input # "text"))
    /\ UNCHANGED <<LeaseVars, EffectVars, stolen, mismatch, late>>

\* The gate protects current-owner verification through the final slot mutex.
Answer ==
    /\ peek # 0
    /\ LET current == sender = owner /\ bound = owner
           matches == slot = peek /\ status = "open"
           decider == slot = Group /\ input \in {"approve", "deny"}
           ordinary == slot = Question /\ input = "text"
           accept == current /\ matches /\ stop \notin {"expiry", "deadline"} /\ (ordinary \/ decider)
       IN /\ status' = IF accept THEN input ELSE status
          /\ mismatch' = (mismatch \/ (accept /\ (peek # slot \/ owner # sender \/ owner # bound
                          \/ (slot = Group /\ input \notin {"approve", "deny"}))))
          /\ leaked' = (leaked \/ (accept /\ slot = Question /\ input # "text"))
    /\ ClearInput
    /\ UNCHANGED <<used, slot, owner, bound, stop, display, offline, lost, EffectVars, stolen, late>>

Interrupt ==
    /\ (slot # 0 \/ worker # "idle") /\ stop = "none"
    /\ stop' \in (IF slot = 0 THEN {"cancel", "deadline"} ELSE {"expiry", "cancel", "deadline"})
    /\ UNCHANGED <<used, slot, status, owner, bound, display, offline, lost, ReplyVars, EffectVars, Flags>>

ChangeOwner ==
    /\ ~offline /\ owner = 1 /\ owner' = 2
    /\ (used # Requests \/ slot # 0 \/ worker # "idle" \/ input # "none")
    /\ UNCHANGED <<used, slot, status, bound, stop, display, offline, lost, ReplyVars, EffectVars, Flags>>

Accepted == status \in {"text", "approve", "deny"}
Take ==
    /\ slot # 0 /\ (Accepted \/ stop # "none" \/ (status = "delivering" /\ owner # bound))
    /\ slot' = 0 /\ status' = "empty" /\ display' \in {0, display}
    /\ late' = (late \/ (Accepted /\ (stop # "none" \/ owner # bound)))
    /\ worker' = IF status = "approve" THEN "check" ELSE "idle"
    /\ approval' = IF status = "approve" THEN slot ELSE approval
    /\ UNCHANGED <<used, owner, bound, stop, offline, lost, ReplyVars, sent, stolen, mismatch, leaked>>

Allowed == owner = bound /\ stop \notin {"cancel", "deadline"}
CheckGroup ==
    /\ worker = "check" /\ worker' = IF Allowed THEN "ready" ELSE "idle"
    /\ UNCHANGED <<LeaseVars, ReplyVars, approval, sent, Flags>>

HandOff ==
    /\ worker = "ready" /\ worker' = "idle"
    /\ sent' = IF Allowed THEN Append(sent, Group) ELSE sent
    /\ late' = (late \/ (Len(sent') > Len(sent) /\ (stop # "none" \/ owner # bound)))
    /\ UNCHANGED <<LeaseVars, ReplyVars, approval, stolen, mismatch, leaked>>

Crash ==
    /\ ~offline /\ lost = {} /\ slot # 0
    /\ offline' = TRUE /\ lost' = {slot} /\ slot' = 0 /\ status' = "empty"
    /\ ClearInput
    /\ UNCHANGED <<used, owner, bound, stop, display, EffectVars, Flags>>

Start ==
    /\ offline /\ offline' = FALSE /\ display' = 0
    /\ slot' = 0 /\ status' = "empty"  \* startup
    /\ UNCHANGED <<used, owner, bound, stop, lost, ReplyVars, EffectVars, Flags>>

Done == used = Requests /\ slot = 0 /\ ~offline /\ worker = "idle" /\ input = "none" /\ UNCHANGED vars

Next ==
    \/ Reserve
    \/ Deliver
    \/ Confirm
    \/ Route
    \/ ReadSlot
    \/ Answer
    \/ Interrupt
    \/ ChangeOwner
    \/ Take
    \/ CheckGroup
    \/ HandOff
    \/ Crash
    \/ Start
    \/ Done

Spec == Init /\ [][Next]_vars
=============================================================================
