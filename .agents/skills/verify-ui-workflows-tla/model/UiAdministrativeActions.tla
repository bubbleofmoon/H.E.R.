---------------------- MODULE UiAdministrativeActions ----------------------
(* Sync commit: 799517c8
   A target number indexes a complete, immutable request identity within
   its family. A retained turn has separate conversation and turn IDs. *)
EXTENDS Naturals, Sequences

Inspect == {"direct","list"}
Updates == {"release","dependency"}
Decision == {"approve","deny"}
Families == Inspect \cup Updates \cup Decision \cup
            {"retryTurn","abandon","gap","restore","lifecycle","restart","workspace","run","cancel"}
Stages == {"select","preview","ready","review","policy","verified","posted","settled",
           "listRead","choose","timeline","poll","error","done"}
Receipts == {"none","unknown","queued","accepted","applied","missing","unavailable"}
Notices == {"none","uncertain","queued","submitted","updated","complete","unavailable"}
VARIABLES family, phase, session, target, live, option, generation, preview, ticket,
          policy, verified, dispatch, receipt, notice, lock, settled, allSettled,
          before, rows, cursor, events, allRows, allEvents, retry, polled, effects

choice == <<target, live, option, generation, preview, ticket>>
request == <<policy, verified, dispatch, receipt, notice, lock, settled, allSettled>>
history == <<before, rows, cursor, events, allRows, allEvents, retry, polled>>
vars == <<family, phase, session, choice, request, history, effects>>
Keys == 1..2
Blank == [id |-> 0, scope |-> 0, seq |-> 0]
EmptyPost == [id |-> 0, scope |-> 0, seq |-> 0, session |-> 0, atGen |-> 0]
Init ==
    /\ family \in Families
    /\ phase = CASE family = "list" -> "listRead"
                 [] family = "direct" -> "timeline"
                 [] family \in {"restore","approve"} -> "select"
                 [] OTHER -> "review"
    /\ session = 1 /\ target \in Keys /\ live = target /\ option \in Keys
    /\ generation = 0 /\ preview = Blank /\ ticket = Blank
    /\ policy = "on" /\ verified = FALSE /\ dispatch = EmptyPost
    /\ receipt = "none" /\ notice = "none"
    /\ lock = FALSE /\ settled = {} /\ allSettled = {}
    /\ before = 0 /\ rows = <<>> /\ cursor = 0 /\ events = <<>>
    /\ allRows = {} /\ allEvents = {} /\ retry = FALSE /\ polled = FALSE
    /\ effects = 0

\* Password rotation can notify listeners without clearSession. A 401 or
\* logout also dismisses the dialog. Neither recalls a dispatched POST.
Rotate ==
    /\ session = 1 /\ phase \notin {"select","done"}
    /\ session' = 2 /\ lock' = FALSE /\ settled' = {}
    /\ phase' = IF phase \in {"choose","poll","error","settled"} THEN "done" ELSE phase
    /\ UNCHANGED <<family, choice, policy, verified, dispatch, receipt, notice,
                   allSettled, history, effects>>

Dismiss ==
    /\ phase = "review" /\ session = 1
    /\ phase' = "done" /\ session' = 2
    /\ UNCHANGED <<family, choice, request, history, effects>>

\* A table refresh changes what is visible, not the captured callback.
\* For inspection this is teardown. For restore it invalidates the preview.
ReplaceTarget ==
    /\ live = target /\ phase # "done"
    /\ live' = 3 - target
    /\ generation' = IF family = "restore" THEN generation + 1 ELSE generation
    /\ preview' = IF family = "restore" THEN Blank ELSE preview
    /\ phase' = IF phase = "ready" \/ (family \in Inspect /\ phase \in {"choose","poll","error"})
                THEN "done" ELSE phase
    /\ UNCHANGED <<family, session, target, option, ticket, request, history, effects>>

StartPreview ==
    /\ phase = "select" /\ family = "restore"
    /\ phase' = "preview" /\ generation' = generation + 1
    /\ target' = live
    /\ ticket' = [id |-> live, scope |-> option, seq |-> generation']
    /\ UNCHANGED <<family, session, live, option, preview, request, history, effects>>

ChangeScope ==
    /\ phase \in {"preview","ready"} /\ family = "restore"
    /\ option = ticket.scope
    /\ option' = 3 - option /\ generation' = generation + 1 /\ preview' = Blank
    /\ phase' = IF phase = "ready" THEN "done" ELSE phase
    /\ UNCHANGED <<family, session, target, live, ticket, request, history, effects>>

PreviewReply ==
    /\ phase = "preview"
    /\ preview' = IF generation = ticket.seq THEN ticket ELSE Blank
    /\ phase' = IF preview' = Blank THEN "done" ELSE "ready"
    /\ UNCHANGED <<family, session, target, live, option, generation, ticket,
                   request, history, effects>>

ReviewRestore ==
    /\ phase = "ready" /\ preview # Blank
    /\ phase' = "review" /\ ticket' = preview
    /\ UNCHANGED <<family, session, target, live, option, generation, preview,
                   request, history, effects>>

RejectPreview ==
    /\ phase = "review" /\ family = "restore" /\ generation # ticket.seq
    /\ phase' = "done"
    /\ UNCHANGED <<family, session, choice, request, history, effects>>

ConfirmUpdate ==
    /\ family \in Updates /\ phase = "review"
    /\ phase' = "policy"
    /\ UNCHANGED <<family, session, choice, request, history, effects>>

ChangePolicy ==
    /\ family \in Updates /\ phase # "done" /\ policy = "on"
    /\ policy' \in {"off","pending"}
    /\ UNCHANGED <<family, phase, session, choice, verified, dispatch, receipt,
                   notice, lock, settled, allSettled, history, effects>>

ReadPolicy ==
    /\ phase = "policy"
    /\ \E current \in BOOLEAN :
        /\ verified' = (current /\ policy # "off" /\ (family = "dependency" \/ policy # "pending"))
        /\ phase' = IF verified' THEN "verified" ELSE "done"
    /\ UNCHANGED <<family, session, choice, policy, dispatch, receipt, notice,
                   lock, settled, allSettled, history, effects>>

\* approve is direct. deny, system run and timer cancellation use a dialog.
\* The schedule session is sampled inside execute, not at dialog creation.
Submit ==
    /\ (\/ phase = "verified"
        \/ phase = "select" /\ family = "approve" /\ session = 1 /\ live = target
        \/ phase = "review" /\ family \notin Updates /\
           (family # "restore" \/ generation = ticket.seq))
    /\ ~lock
    /\ phase' = "posted" /\ lock' = (family \in Decision)
    /\ dispatch' = [id |-> target, scope |-> IF family = "restore" THEN ticket.scope ELSE option,
                    seq |-> IF family = "restore" THEN ticket.seq ELSE 0, session |-> session,
                    atGen |-> generation]
    /\ effects' = effects + 1
    /\ UNCHANGED <<family, session, choice, policy, verified, receipt, notice,
                   settled, allSettled, history>>

\* No usable scheduled timestamp or a busy decision blocks submission.
Skip ==
    /\ (\/ phase = "review" /\ family = "cancel"
        \/ phase = "select" /\ family = "approve")
    /\ phase' = "done"
    /\ UNCHANGED <<family, session, choice, request, history, effects>>

Outcomes ==
    {"unknown"} \cup
    CASE family = "lifecycle" -> {"queued","applied","missing"}
      [] family = "workspace" -> {"accepted","unavailable"}
      [] family \in {"restore","restart","run","retryTurn"} -> {"queued"}
      [] OTHER -> {"accepted"}

Reply ==
    /\ phase = "posted" /\ receipt' \in Outcomes
    /\ lock' = FALSE
    /\ settled' = IF family \in Decision /\ dispatch.session = session /\ receipt' = "accepted"
                  THEN {target} ELSE settled
    /\ allSettled' = allSettled \cup settled'
    /\ phase' = IF settled' # {} THEN "settled" ELSE "done"
    /\ notice' = CASE family \in (Decision \cup {"run","cancel"}) /\ dispatch.session # session -> "none"
                   [] receipt' = "unknown" -> "uncertain"
                   [] receipt' = "queued" /\ family \in {"run","retryTurn"} -> "submitted"
                   [] receipt' = "queued" -> "queued"
                   [] receipt' = "unavailable" -> "unavailable"
                   [] receipt' \in {"applied","missing"} -> "updated"
                   [] OTHER -> "submitted"
    /\ preview' = IF family = "restore" /\ receipt' = "queued" THEN Blank ELSE preview
    /\ generation' = IF family = "restore" /\ receipt' = "queued" THEN generation + 1 ELSE generation
    /\ UNCHANGED <<family, session, target, live, option, ticket, policy, verified,
                   dispatch, history, effects>>

RefreshQueue ==
    /\ phase = "settled"
    /\ phase' = "done"
    /\ UNCHANGED <<family, session, choice, request, history, effects>>

\* List and timeline responses are checked against the issuing mount.
Active == session = 1 /\ live = target
DropRead ==
    /\ phase \in {"timeline","listRead"} /\ ~Active
    /\ phase' = "done"
    /\ UNCHANGED <<family, session, choice, request, history, effects>>

\* Two one-row pages. The second row must be new. A continuation, when
\* present, is the last actual turn. Invalid echoes never enter rows.
Seen == {rows[i][3] : i \in DOMAIN rows}
ListReply ==
    /\ phase = "listRead" /\ Active
    /\ \E conv \in Keys, echo \in 0..2, id \in Keys, nextId \in 0..2 :
         LET ok == conv = target /\ echo = before /\ id \notin Seen
                   /\ (nextId = 0 \/ nextId = id) /\ (before = 0 \/ nextId = 0)
         IN /\ rows' = IF ok THEN Append(rows, <<conv,echo,id>>) ELSE rows
            /\ before' = IF ok THEN nextId ELSE before
            /\ allRows' = IF ok THEN allRows \cup {<<conv,echo,id>>} ELSE allRows
            /\ phase' = IF ok THEN "choose" ELSE "done"
    /\ UNCHANGED <<family, session, choice, request, cursor, events, allEvents,
                   retry, polled, effects>>

Older ==
    /\ phase = "choose" /\ before # 0
    /\ phase' = "listRead"
    /\ UNCHANGED <<family, session, choice, request, history, effects>>

OpenTimeline ==
    /\ phase = "choose"
    /\ option' \in Seen /\ phase' = "timeline" /\ effects' = effects
    /\ UNCHANGED <<family, session, target, live, generation, preview, ticket,
                   request, history>>

\* Two increasing event positions. Do not synthesize a contiguous cursor.
\* Inject one bad echo per reply, including a repeated sequence or wrong tail.
Faults == {"valid","conversation","turn","after","order","tail","emptyMore","empty"}
TimelineReply ==
    /\ phase = "timeline" /\ Active
    /\ \E fault \in Faults, more \in BOOLEAN, running \in BOOLEAN :
        LET conv == IF fault = "conversation" THEN 3 - target ELSE target
            turn == IF fault = "turn" THEN 3 - option ELSE option
            after == IF fault = "after" THEN 1 ELSE cursor
            empty == fault \in {"empty","emptyMore"}
            pos == IF empty \/ fault = "order" THEN cursor ELSE IF cursor = 0 THEN 2 ELSE 5
            tail == IF fault = "tail" THEN 1 ELSE pos
            ok == conv = target /\ turn = option /\ after = cursor /\ tail = pos
                  /\ (empty \/ pos > cursor) /\ ~(empty /\ more)
            row == <<conv,turn,after,pos>>
        IN /\ (fault = "emptyMore" => more)
           /\ events' = IF ok /\ ~empty THEN Append(events,row) ELSE events
           /\ allEvents' = IF ok /\ ~empty THEN allEvents \cup {row} ELSE allEvents
           /\ cursor' = IF ok THEN tail ELSE cursor
           /\ phase' = CASE ~ok -> IF retry THEN "done" ELSE "error"
                         [] cursor' = 5 -> "done"
                         [] more -> "timeline"
                         [] running /\ ~polled -> "poll"
                         [] OTHER -> "done"
    /\ UNCHANGED <<family, session, choice, request, before, rows, allRows,
                   retry, polled, effects>>

Poll ==
    /\ phase = "poll" /\ Active
    /\ polled' = TRUE /\ phase' = "timeline"
    /\ UNCHANGED <<family, session, choice, request, before, rows, cursor,
                   events, allRows, allEvents, retry, effects>>

Retry ==
    /\ phase = "error" /\ Active /\ ~retry
    /\ retry' = TRUE /\ phase' = "timeline"
    /\ UNCHANGED <<family, session, choice, request, before, rows, cursor,
                   events, allRows, allEvents, polled, effects>>

Done == phase = "done" /\ UNCHANGED vars
Next ==
    \/ Rotate \/ Dismiss \/ ReplaceTarget \/ StartPreview \/ ChangeScope
    \/ PreviewReply \/ ReviewRestore \/ RejectPreview \/ ConfirmUpdate \/ ChangePolicy
    \/ ReadPolicy \/ Submit \/ Skip \/ Reply \/ RefreshQueue \/ DropRead
    \/ ListReply \/ Older \/ OpenTimeline \/ TimelineReply \/ Poll \/ Retry \/ Done
Spec == Init /\ [][Next]_vars

EventType == (Keys \X Keys \X (0..5) \X (0..5))
TypeOK ==
    /\ family \in Families /\ phase \in Stages /\ session \in Keys
    /\ target \in Keys /\ live \in Keys /\ option \in Keys /\ generation \in 0..5
    /\ {preview,ticket} \subseteq [id : 0..2, scope : 0..2, seq : 0..5]
    /\ dispatch \in [id : 0..2, scope : 0..2, seq : 0..5, session : 0..2, atGen : 0..5]
    /\ policy \in {"on","off","pending"} /\ verified \in BOOLEAN
    /\ receipt \in Receipts /\ notice \in Notices /\ lock \in BOOLEAN
    /\ settled \subseteq Keys /\ allSettled \subseteq Keys /\ effects \in 0..1
    /\ before \in 0..2 /\ rows \in Seq(Keys \X (0..2) \X Keys) /\ Len(rows) <= 2
    /\ allRows \subseteq (Keys \X (0..2) \X Keys)
    /\ cursor \in 0..5 /\ events \in Seq(EventType) /\ Len(events) <= 2
    /\ allEvents \subseteq EventType /\ retry \in BOOLEAN /\ polled \in BOOLEAN
ExactActionTarget ==
    /\ (effects > 0 => dispatch.id = target /\ (family = "restore" \/ dispatch.scope = option))
    /\ (family \in Updates /\ effects > 0 => verified)
    /\ allSettled \subseteq {target} /\ settled \subseteq allSettled
SessionScopedContinuation ==
    /\ (effects > 0 => dispatch.session = 1)
    /\ (settled # {} => dispatch.session = session)
    /\ (dispatch.session = session => settled = allSettled)
    /\ (allSettled # {} => dispatch.session = 1 /\ receipt = "accepted")
PreviewStillCurrent ==
    family = "restore" =>
        /\ (preview # Blank => preview.seq = generation /\ preview.scope = option /\ preview.id = live)
        /\ (effects > 0 => dispatch.atGen = dispatch.seq /\ dispatch.seq = ticket.seq /\ dispatch.scope = ticket.scope /\ dispatch.id = ticket.id)
        /\ (phase = "posted" /\ preview # Blank => dispatch.seq = preview.seq)
CorrectRows == {<<target,option,0,2>>, <<target,option,2,5>>}
CursorContinuity ==
    /\ allRows = {rows[i] : i \in DOMAIN rows}
    /\ \A row \in allRows : row[1] = target
    /\ (Len(rows) > 0 => rows[1][2] = 0)
    /\ (Len(rows) = 2 => rows[1][3] # rows[2][3] /\ rows[2][2] = rows[1][3])
    /\ (before # 0 => Len(rows) > 0 /\ before = rows[Len(rows)][3])
    /\ allEvents \subseteq CorrectRows
    /\ allEvents = {events[i] : i \in DOMAIN events}
    /\ \A i \in DOMAIN events :
         events[i] = IF i = 1 THEN <<target,option,0,2>> ELSE <<target,option,2,5>>
    /\ cursor = (IF events = <<>> THEN 0 ELSE events[Len(events)][4])
InspectionHasNoEffects ==
    family \in Inspect => effects = 0 /\ dispatch = EmptyPost /\ allSettled = {} /\ settled = {}
QueuedIsNotCompleted ==
    /\ (receipt \in {"queued","unknown","missing","unavailable"} => notice # "complete")
    /\ (receipt = "queued" => notice \in {"queued","submitted","none"} /\ allSettled = {} /\ settled = {})
=============================================================================
