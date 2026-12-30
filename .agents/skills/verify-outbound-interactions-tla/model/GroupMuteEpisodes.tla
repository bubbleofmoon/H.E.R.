---------------- MODULE GroupMuteEpisodes ----------------
(*
 * Sync commit: 6e2795e2
 * HER group restrictions and notice claims
 * Source mapping, bounds and expected counterexamples are in SKILL.md.
 *)
EXTENDS Naturals

Personal == {"off", "timed", "unknown"}
Active(p, w, late) == w \/ p = "unknown" \/ (p = "timed" /\ ~late)
VARIABLES cleared, personal, whole, late, seq, seen, event, rev, noticed, sending,
          failed, restarted, reset, lostPersonal, stale, invented, wrongEpisode, erased
vars == <<cleared, personal, whole, late, seq, seen, event, rev, noticed, sending,
          failed, restarted, reset, lostPersonal, stale, invented, wrongEpisode, erased>>

TypeOK ==
    /\ personal \in Personal /\ seq \in 0..2 /\ seen \in 0..3
    /\ rev \in 1..2 /\ noticed \in 0..2 /\ sending \subseteq 1..2 /\ failed \in 0..2
    /\ {cleared, whole, late, event, restarted, reset, lostPersonal, stale, invented,
        wrongEpisode, erased} \subseteq BOOLEAN

IndependentRestrictions == ~lostPersonal
FreshObservationWins == ~stale
UnknownDurationPreserved == ~invented
EpisodeNotificationIntegrity == ~wrongEpisode
ResetIndependence == ~erased

Init ==
    /\ personal \in Personal /\ whole \in BOOLEAN /\ Active(personal, whole, FALSE)
    /\ cleared = FALSE /\ late = FALSE /\ seq = 0 /\ seen = 2 /\ event = FALSE
    /\ rev = 1 /\ noticed = 1 /\ sending = {1} /\ failed = 0
    /\ restarted = FALSE /\ reset = FALSE
    /\ lostPersonal = FALSE /\ stale = FALSE /\ invented = FALSE
    /\ wrongEpisode = FALSE /\ erased = FALSE

\* One group-mutes gate span. Unmute does not retire the revision number.
Apply(p, w, kind) ==
    LET before == Active(personal, whole, late)
        after == Active(p, w, late)
        oscillation == kind = "learn" /\ personal = "off" /\ seen = 3
                       /\ cleared
        nextRev == IF ~before /\ after /\ ~oscillation THEN rev + 1 ELSE rev
        claim == after /\ ~oscillation /\ kind # "invalidate" /\ noticed < nextRev
    IN  /\ personal' = p /\ whole' = w /\ seq' = seq + 1
        /\ rev' = nextRev /\ noticed' = IF claim THEN nextRev ELSE noticed
        /\ sending' = IF claim THEN sending \cup {nextRev} ELSE sending

\* 2 = no query yet, 3 = completed or dropped. At query start at most one event ran.
StartQuery ==
    /\ seen = 2 /\ seen' = seq
    /\ UNCHANGED <<personal, whole, late, seq, event, rev, noticed, sending, failed,
                   restarted, reset, lostPersonal, stale, invented, wrongEpisode, erased, cleared>>

Observe ==
    /\ ~event /\ event' = TRUE
    /\ \E k \in {"ban", "lift", "learn", "invalidate"} :
         LET p == CASE k = "ban" -> "unknown"
                    [] k = "lift" -> "off"
                    [] k = "learn" /\ ~Active(personal, whole, late) -> "unknown"
                    [] OTHER -> personal
         IN /\ Apply(p, whole, k)
            /\ cleared' = (cleared /\ (k = "invalidate" \/ (k = "learn" /\ Active(personal, whole, late))))
    /\ UNCHANGED <<late, seen, failed, restarted, reset, lostPersonal, stale, invented, wrongEpisode, erased>>

\* Parsed answers. Exemption and an explicit group lift both produce FALSE.
Refresh ==
    /\ seen < 2 /\ seen' = 3
    /\ IF seen = seq
       THEN \E member \in {"missing", "zero"}, info \in {"missing", "muted", "exempt"} :
          LET keep == member = "missing" \/ (personal = "unknown" /\ info = "missing")
              p == IF keep THEN personal ELSE "off"
              w == IF info = "missing" THEN whole ELSE info = "muted"
          IN /\ (member # "missing" \/ info # "missing")
             /\ Apply(p, w, "refresh")
             /\ lostPersonal' = (lostPersonal \/ (whole /\ ~w /\ member = "missing" /\ p # personal))
             /\ stale' = (stale \/ (seen # seq /\ (p # personal \/ w # whole)))
             /\ cleared' = (personal = "unknown" /\ p = "off" /\ info = "exempt")
       ELSE UNCHANGED <<personal, whole, seq, rev, noticed, sending, lostPersonal, stale, cleared>>
    /\ UNCHANGED <<late, event, failed, restarted, reset, invented, wrongEpisode, erased>>

Expire ==
    /\ ~late /\ late' = TRUE
    /\ personal' = personal  \* clock only
    /\ invented' = (personal = "unknown" /\ ~Active(personal', FALSE, late'))
    /\ UNCHANGED <<whole, seq, seen, event, rev, noticed, sending, failed, restarted,
                   reset, lostPersonal, stale, wrongEpisode, erased, cleared>>

Notify ==
    /\ failed = 0
    /\ \E r \in sending :
        /\ sending' = sending \ {r}
        /\ failed' \in {0, r}
    /\ UNCHANGED <<personal, whole, late, seq, seen, event, rev, noticed, restarted,
                   reset, lostPersonal, stale, invented, wrongEpisode, erased, cleared>>

ClearClaim ==
    /\ failed # 0
    /\ noticed' = IF rev = failed /\ noticed = failed THEN rev - 1 ELSE noticed
    /\ wrongEpisode' = (wrongEpisode \/ (failed # rev /\ noticed' # noticed))
    /\ failed' = 0
    /\ UNCHANGED <<personal, whole, late, seq, seen, event, rev, sending, restarted,
                   reset, lostPersonal, stale, invented, erased, cleared>>

Flush ==
    /\ Active(personal, whole, late) /\ noticed < rev
    /\ noticed' = rev /\ sending' = sending \cup {rev}
    /\ UNCHANGED <<personal, whole, late, seq, seen, event, rev, failed, restarted,
                   reset, lostPersonal, stale, invented, wrongEpisode, erased, cleared>>

ResetConversation ==
    /\ ~reset /\ reset' = TRUE
    /\ whole' = whole /\ personal' = personal
    /\ erased' = (whole' # whole \/ personal' # personal)
    /\ UNCHANGED <<late, seq, seen, event, rev, noticed, sending, failed, restarted,
                   lostPersonal, stale, invented, wrongEpisode, cleared>>

Restart ==
    /\ ~restarted /\ restarted' = TRUE /\ failed' = 0 /\ sending' = {}
    /\ seen' = IF seen < 2 THEN 3 ELSE seen
    /\ UNCHANGED <<personal, whole, late, seq, event, rev, noticed, reset, lostPersonal,
                   stale, invented, wrongEpisode, erased, cleared>>

Done == reset /\ restarted /\ event /\ seen = 3 /\ late /\ sending = {} /\ failed = 0
        /\ (~Active(personal, whole, late) \/ noticed = rev) /\ UNCHANGED vars

Next ==
    \/ StartQuery
    \/ Observe
    \/ Refresh
    \/ Expire
    \/ Notify
    \/ ClearClaim
    \/ Flush
    \/ ResetConversation
    \/ Restart
    \/ Done

Spec == Init /\ [][Next]_vars
=============================================================================
