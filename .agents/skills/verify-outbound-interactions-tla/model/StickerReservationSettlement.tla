---------------- MODULE StickerReservationSettlement ----------------
(*
 * Sync commit: 6e2795e2
 * HER sticker reservations and library edits
 * Source mapping, bounds and expected counterexamples are in SKILL.md.
 *)
EXTENDS Naturals

Ids == {1, 2}
Phases == {"new", "fetch", "ready", "submitted", "release", "retain", "done"}
VARIABLES route, phase, hour, stamp, pending, revoked, spent, reset, unsafe,
          wrong, escaped, sync, complete, library, note, edited, remark, remote, desc, fetched
QuotaVars == <<route, phase, hour, stamp, pending, revoked, spent, reset, unsafe, wrong, escaped>>
CacheVars == <<sync, complete, library, note, edited, remark, remote, desc, fetched>>
vars == <<QuotaVars, CacheVars>>

TypeOK ==
    /\ route \in {"agentCollect", "consoleCollect", "send", "noTokenSend", "library"}
    /\ phase \in [Ids -> Phases] /\ hour \in 0..1 /\ stamp \in [Ids -> 0..2]
    /\ pending \subseteq Ids /\ revoked \subseteq Ids /\ spent \subseteq Ids
    /\ reset \in {"none", "session", "global"}
    /\ sync \in {"idle", "returned", "merged"} /\ library \subseteq Ids
    /\ remark \in {"old", "accepted", "saved"}
    /\ {unsafe, wrong, escaped, complete, note, edited, remote, desc, fetched} \subseteq BOOLEAN

ReserveBeforeEffect == ~unsafe
ExactSettlement == ~wrong
NoQuotaResetEscape == ~escaped
IncompleteSyncPreservesEntries == (sync = "merged" /\ ~complete) => library = Ids
LocalEditsSurviveRefresh == (edited => note) /\ (remark = "saved" => desc)

Init ==
    /\ route \in {"agentCollect", "consoleCollect", "send", "noTokenSend", "library"}
    /\ phase = [i \in Ids |-> "new"] /\ hour = 0 /\ stamp = [i \in Ids |-> 2]
    /\ pending = {} /\ revoked = {} /\ spent = {} /\ reset = "none"
    /\ unsafe = FALSE /\ wrong = FALSE /\ escaped = FALSE
    /\ sync = "idle" /\ complete = FALSE /\ library = Ids
    /\ note = FALSE /\ edited = FALSE /\ remark = "old"
    /\ remote = FALSE /\ desc = FALSE /\ fetched = FALSE

Current(s) == {i \in s : stamp[i] = hour}
Advance(i, s) == phase' = [phase EXCEPT ![i] = s]

\* Symmetry break by admission order. Both operations use the same quota bucket.
Reserve ==
    /\ route # "library"
    /\ \E i \in Ids :
        /\ phase[i] = "new" /\ (i = 1 \/ phase[1] # "new")
        /\ IF route = "noTokenSend" \/ Current(pending \cup spent) # {}
           THEN /\ Advance(i, "done") /\ UNCHANGED <<pending, revoked, stamp>>
           ELSE /\ Advance(i, "fetch")
                /\ pending' = Current(pending) \cup {i}
                /\ revoked' = Current(revoked)
                /\ stamp' = [stamp EXCEPT ![i] = hour]
    /\ UNCHANGED <<route, hour, spent, reset, unsafe, wrong, escaped, CacheVars>>

FetchImage ==
    /\ \E i \in Ids :
        /\ phase[i] = "fetch"
        /\ \E result \in {"ready", "release"} : Advance(i, result)
        /\ unsafe' = (unsafe \/ stamp[i] = 2)
    /\ UNCHANGED <<route, hour, stamp, pending, revoked, spent, reset, wrong, escaped, CacheVars>>

\* The final guard checks the live ID even for collection without an agent token.
Submit ==
    /\ \E i \in Ids :
        /\ phase[i] = "ready"
        /\ Advance(i, IF i \in pending \ revoked THEN "submitted" ELSE "release")
        /\ unsafe' = (unsafe \/ (phase'[i] = "submitted" /\ (i \notin pending \/ i \in revoked)))
    /\ UNCHANGED <<route, hour, stamp, pending, revoked, spent, reset, wrong, escaped, CacheVars>>

Outcome ==
    /\ \E i \in Ids :
        /\ phase[i] = "submitted"
        /\ \E result \in {"retain", "release"} : Advance(i, result)
    /\ UNCHANGED <<route, hour, stamp, pending, revoked, spent, reset, unsafe, wrong, escaped, CacheVars>>

Settle ==
    /\ \E i \in Ids :
        /\ phase[i] \in {"release", "retain"} /\ Advance(i, "done")
        /\ pending' = pending \ {i}
        /\ revoked' = revoked \ {i}
        \* Missing ID uses the original reservation time, never the new holder's time.
        /\ spent' = IF phase[i] = "retain" THEN spent \cup {i} ELSE spent
        /\ wrong' = (wrong \/ pending' # (pending \ {i})
                            \/ (spent' \ {i}) # (spent \ {i})
                            \/ ((i \in spent') # (phase[i] = "retain")))
    /\ UNCHANGED <<route, hour, stamp, reset, unsafe, escaped, CacheVars>>

ElapseHour ==
    /\ route # "library" /\ hour = 0 /\ hour' = 1
    /\ UNCHANGED <<route, phase, stamp, pending, revoked, spent, reset, unsafe, wrong, escaped, CacheVars>>

Reset ==
    /\ route # "library" /\ reset = "none" /\ reset' \in {"session", "global"}
    /\ pending' = pending /\ revoked' = pending /\ spent' = {}
    /\ escaped' = ~(Current(pending \cup spent) \subseteq (pending' \cup spent'))
    /\ UNCHANGED <<route, phase, hour, stamp, unsafe, wrong, CacheVars>>

FetchList ==
    /\ route = "library" /\ sync = "idle" /\ sync' = "returned"
    /\ complete' \in BOOLEAN /\ fetched' = remote
    /\ UNCHANGED <<QuotaVars, library, note, edited, remark, remote, desc>>

EditNote ==
    /\ route = "library" /\ ~edited /\ edited' = TRUE /\ note' = TRUE
    /\ UNCHANGED <<QuotaVars, sync, complete, library, remark, remote, desc, fetched>>

ChangeRemark ==
    /\ route = "library" /\ remark = "old" /\ remote' = TRUE /\ remark' = "accepted"
    /\ UNCHANGED <<QuotaVars, sync, complete, library, note, edited, desc, fetched>>

SaveRemark ==
    /\ remark = "accepted" /\ desc' = TRUE /\ remark' = "saved"
    /\ UNCHANGED <<QuotaVars, sync, complete, library, note, edited, remote, fetched>>

Merge ==
    /\ sync = "returned" /\ sync' = "merged"
    /\ library' = IF complete THEN {1} ELSE library
    /\ note' = note /\ desc' = fetched
    /\ UNCHANGED <<QuotaVars, complete, edited, remark, remote, fetched>>

Terminal == IF route = "library" THEN sync = "merged" /\ edited /\ remark = "saved"
            ELSE hour = 1 /\ reset # "none" /\ (\A i \in Ids : phase[i] = "done")
Done == Terminal /\ UNCHANGED vars

Next ==
    \/ Reserve
    \/ FetchImage
    \/ Submit
    \/ Outcome
    \/ Settle
    \/ ElapseHour
    \/ Reset
    \/ FetchList
    \/ EditNote
    \/ ChangeRemark
    \/ SaveRemark
    \/ Merge
    \/ Done

Spec == Init /\ [][Next]_vars
=============================================================================
