----------------------- MODULE ReminderScheduleRecovery -----------------------
(*
 * Sync commit: 6e2795e2
 * One conversation, an existing recurring HER item and space for one more.
 * A tick sees at most one occurrence of each. The one-shot is earlier.
 * Revision 1 is ChatOnly. 0 and 2 are distinct Mimic selections.
 * Tick 3 means no scan yet. Only then can a new request predate both dues.
 *)
EXTENDS Naturals, Sequences

VARIABLES doc, rev, owner, phase, tick, allowed, verified, item, history,
          handed, crashed, duplicate, stale, retiredUse
vars == <<doc, rev, owner, phase, tick, allowed, verified, item, history,
          handed, crashed, duplicate, stale, retiredUse>>

Items == {"once", "repeat"}
Statuses == {"active", "auto", "owner"}
Stages == {"idle", "peek", "gate", "claimed", "ready", "retry", "down", "end"}
Epoch == IF rev = 0 THEN 1 ELSE 2
Mimic == rev # 1
Writable == phase \in {"idle", "peek", "claimed", "ready", "retry"}
Auto(s) == IF s = "active" THEN "auto" ELSE s
Resume(s) == IF s = "auto" THEN "active" ELSE s

\* Each successful update_reminder publishes this retirement AND the change
\* as one schedule replacement. A failed lookup publishes neither.
Fresh ==
    IF doc.epoch = Epoch THEN doc
    ELSE [doc EXCEPT !.epoch = Epoch, !.pending = <<>>,
                     !.repeat = IF Mimic THEN @ ELSE Auto(@),
                     !.once = IF Mimic THEN @ ELSE Auto(@)]
Occupied(d) == 1 + (IF d.once \in Statuses THEN 1 ELSE 0) + Len(d.pending)
Due(d) == IF d.once = "active" THEN "once"
          ELSE IF ~d.future /\ (d.repeat = "active" \/ d.manual) THEN "repeat"
          ELSE "none"
Flow == <<phase, tick, allowed, verified, item, history, handed, crashed, duplicate, stale>>

Init ==
    /\ doc = [repeat |-> "active", once |-> "empty", future |-> FALSE,
              manual |-> FALSE, epoch |-> 1, pending |-> <<>>, requested |-> FALSE]
    /\ rev = 0 /\ owner = FALSE
    /\ phase = "idle" /\ tick = 3 /\ allowed = TRUE /\ verified = FALSE
    /\ item = "none" /\ history = {} /\ handed = {}
    /\ crashed = FALSE /\ duplicate = FALSE /\ stale = FALSE /\ retiredUse = FALSE

\* Two alternative creation routes. With a pending create this is a group,
\* so only a competing group request can try to take the last place.
CreatePrivate ==
    /\ tick = 3 /\ Writable /\ Mimic /\ allowed /\ Fresh.once = "empty"
    /\ ~doc.requested /\ Occupied(Fresh) + 1 <= 2
    /\ doc' = [Fresh EXCEPT !.once = "active"]
    /\ UNCHANGED <<rev, owner, Flow, retiredUse>>

RequestGroup ==
    /\ tick = 3 /\ Writable /\ Mimic /\ allowed /\ Fresh.once = "empty"
    /\ (~doc.requested \/ Len(Fresh.pending) > 0)
    /\ Occupied(Fresh) < 2
    /\ doc' = [Fresh EXCEPT !.pending = Append(@, Epoch), !.requested = TRUE]
    /\ UNCHANGED <<rev, owner, Flow, retiredUse>>

Approve ==
    /\ Writable /\ Len(Fresh.pending) > 0
    /\ LET rest == [Fresh EXCEPT !.pending = Tail(@)]
       IN /\ Occupied(rest) < 2
          /\ doc' = [rest EXCEPT !.once = IF Mimic THEN "active" ELSE "auto"]
    /\ retiredUse' = (retiredUse \/ Head(Fresh.pending) # Epoch)
    /\ UNCHANGED <<rev, owner, Flow>>

Deny ==
    /\ Writable /\ Len(Fresh.pending) > 0
    /\ doc' = [Fresh EXCEPT !.pending = Tail(@)]
    /\ UNCHANGED <<rev, owner, Flow, retiredUse>>

OwnerPause ==
    /\ Writable /\ ~owner
    /\ doc' = [Fresh EXCEPT !.repeat = "owner"]
    /\ owner' = TRUE
    /\ UNCHANGED <<rev, Flow, retiredUse>>

OwnerResume ==
    /\ Writable /\ Fresh.repeat \in {"owner", "auto"}
    /\ doc' = [Fresh EXCEPT !.repeat = "active"]
    /\ owner' = FALSE
    /\ UNCHANGED <<rev, Flow, retiredUse>>

\* A run-now on a paused but already due recurring item consumes that
\* occurrence without resuming its schedule.
RunNow ==
    /\ Writable /\ owner /\ ~doc.future /\ ~doc.manual
    /\ doc' = [Fresh EXCEPT !.manual = TRUE]
    /\ UNCHANGED <<rev, owner, Flow, retiredUse>>

PublishMode ==
    /\ Writable /\ rev < 2
    /\ rev' = rev + 1
    /\ UNCHANGED <<doc, owner, Flow, retiredUse>>

Settle ==
    /\ Writable
    /\ doc' = IF Mimic THEN [Fresh EXCEPT !.repeat = Resume(@), !.once = Resume(@)] ELSE Fresh
    /\ doc' # doc
    /\ UNCHANGED <<rev, owner, Flow, retiredUse>>

\* sync_schedule starts from an idle admitted driver. Its initial read
\* carries no lock. A config edit or whole mode round trip can intervene.
Peek ==
    /\ phase = "idle" /\ Mimic /\ allowed /\ Due(doc) # "none"
    /\ tick' = rev /\ phase' = "peek"
    /\ UNCHANGED <<doc, rev, owner, allowed, verified, item, history, handed,
                   crashed, duplicate, stale, retiredUse>>

Withdraw ==
    /\ phase = "peek" /\ allowed
    /\ allowed' = FALSE
    /\ UNCHANGED <<doc, rev, owner, phase, tick, verified, item, history, handed,
                   crashed, duplicate, stale, retiredUse>>

CheckPolicy ==
    /\ phase = "peek" /\ Mimic /\ tick = rev
    /\ verified' = TRUE /\ phase' = "gate"
    /\ UNCHANGED <<doc, rev, owner, tick, allowed, item, history, handed,
                   crashed, duplicate, stale, retiredUse>>

\* Busy/unreadable policy, failed schedule try-lock or no eligible item.
Skip ==
    /\ phase \in {"peek", "gate"}
    /\ phase' = "idle" /\ verified' = FALSE
    /\ UNCHANGED <<doc, rev, owner, tick, allowed, item, history, handed,
                   crashed, duplicate, stale, retiredUse>>

ClaimDue ==
    /\ phase = "gate" /\ verified /\ allowed /\ Due(Fresh) # "none"
    /\ item' = Due(Fresh)
    /\ doc' = IF item' = "once" THEN [Fresh EXCEPT !.once = "done"]
              ELSE [Fresh EXCEPT !.future = TRUE, !.manual = FALSE]
    /\ duplicate' = (duplicate \/ item' \in history)
    /\ stale' = (stale \/ tick # rev \/ ~Mimic \/ ~allowed \/ ~verified)
    /\ history' = history \cup {item'}
    /\ phase' = "claimed" /\ verified' = FALSE
    /\ UNCHANGED <<rev, owner, tick, allowed, handed, crashed, retiredUse>>

Move(p, q) ==
    /\ phase = p /\ phase' = q
    /\ UNCHANGED <<doc, rev, owner, tick, allowed, verified, item, history,
                   handed, crashed, duplicate, stale, retiredUse>>

Enqueue == Move("claimed", "ready")
Defer == tick = rev /\ Move("ready", "retry")
Retry == tick = rev /\ Move("retry", "ready")
Restart == Move("down", "idle")

HandOff ==
    /\ phase = "ready" /\ tick = rev
    /\ handed' = handed \cup {item}
    /\ phase' = "idle" /\ item' = "none"
    /\ UNCHANGED <<doc, rev, owner, tick, allowed, verified, history,
                   crashed, duplicate, stale, retiredUse>>

Invalidate ==
    /\ phase \in {"ready", "retry"} /\ tick # rev
    /\ phase' = "idle" /\ item' = "none"
    /\ UNCHANGED <<doc, rev, owner, tick, allowed, verified, history, handed,
                   crashed, duplicate, stale, retiredUse>>

Crash ==
    /\ ~crashed /\ phase \in {"peek", "gate", "claimed", "ready", "retry"}
    /\ crashed' = TRUE /\ phase' = "down" /\ item' = "none" /\ verified' = FALSE
    /\ UNCHANGED <<doc, rev, owner, tick, allowed, history, handed, duplicate, stale, retiredUse>>

QuietTick ==
    /\ (~allowed \/ (rev = 2 /\ Due(doc) = "none"))
    /\ Move("idle", "end")

Done == phase = "end" /\ UNCHANGED vars

Next ==
    \/ CreatePrivate \/ RequestGroup \/ Approve \/ Deny \/ OwnerPause \/ OwnerResume
    \/ RunNow \/ PublishMode \/ Settle \/ Peek \/ Withdraw \/ CheckPolicy \/ Skip
    \/ ClaimDue \/ Enqueue \/ Defer \/ Retry \/ HandOff \/ Invalidate \/ Crash \/ Restart \/ QuietTick \/ Done

Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ doc.repeat \in Statuses /\ doc.once \in {"empty", "active", "auto", "done"}
    /\ doc.future \in BOOLEAN /\ doc.manual \in BOOLEAN /\ doc.requested \in BOOLEAN
    /\ doc.epoch \in 1..2 /\ doc.pending \in Seq(1..2)
    /\ rev \in 0..2 /\ owner \in BOOLEAN /\ phase \in Stages /\ tick \in {0, 2, 3}
    /\ allowed \in BOOLEAN /\ verified \in BOOLEAN /\ item \in Items \cup {"none"}
    /\ history \subseteq Items /\ handed \subseteq history /\ crashed \in BOOLEAN
    /\ duplicate \in BOOLEAN /\ stale \in BOOLEAN /\ retiredUse \in BOOLEAN

CurrentRetirementOnly ==
    /\ ~retiredUse
    /\ doc.epoch = Epoch => \A i \in DOMAIN doc.pending : doc.pending[i] = Epoch
OwnerPausePreserved == owner => doc.repeat = "owner"
CapacityIncludesPending == Occupied(doc) <= 2
OneDueClaim == ~duplicate
\* No pending-delivery record or explicit loss classification in schedule
\* history. Even a live local vector cannot satisfy durable retryability.
DurableRetry == {}
ClassifiedLost == {}
ClaimHasDisposition == history \subseteq (handed \cup DurableRetry \cup ClassifiedLost)
FreshDeliveryAuthority == ~stale
===============================================================================
