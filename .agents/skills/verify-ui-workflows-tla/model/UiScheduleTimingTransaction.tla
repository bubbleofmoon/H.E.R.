-------------------- MODULE UiScheduleTimingTransaction --------------------
(* Sync commit: 799517c8
   Ui schedule callbacks in one browser. Triples are digest, backup, minute.
   Values are equality classes of valid times. No server durability claim. *)
EXTENDS Naturals, Sequences

Kinds == {"page", "drawer", "backup", "reset", "undo"}
Restore == {"reset", "undo"}
Initial == <<0, 0, 0>>
Triples == {<<d,b,m>> : d \in 0..1, b \in 0..1, m \in 0..2}
Results == {"none", "committed", "partial", "conflict", "uncertain", "refused"}
Stages == {"ready", "review", "post", "read", "refresh", "retry", "policy", "done"}
VARIABLES kind, phase, server, checked, baseline, writers, generation,
          peer, peerDraft, typed, own, continued, policy, late,
          proposal, stamp, version, reviewed, sends, result, verified,
          readStarted, uncertainAt, retryTime, backupVerified, allCleared

world == <<server, checked, writers, generation>>
drafts == <<peerDraft, typed, own, continued, policy, allCleared>>
dialog == <<proposal, stamp, version, reviewed>>
proof == <<readStarted, uncertainAt, retryTime, backupVerified>>
vars == <<kind, phase, world, baseline, peer, drafts, late, dialog, sends,
          result, verified, proof>>

Init ==
    /\ kind \in Kinds
    /\ phase = "ready"
    /\ server = Initial /\ checked = Initial /\ baseline = Initial
    /\ writers = {} /\ generation = 0
    /\ peer = "ready" /\ peerDraft = 1 /\ typed = FALSE
    /\ own = 1 /\ continued = FALSE /\ policy = (kind = "backup")
    /\ late = TRUE
    /\ proposal = Initial /\ stamp = 0 /\ version = 0 /\ reviewed = FALSE
    /\ sends = <<>> /\ result = "none" /\ verified = FALSE
    /\ readStarted = FALSE /\ uncertainAt = 0 /\ retryTime = FALSE /\ backupVerified = FALSE
    /\ allCleared = {}

\* A second mount starts a digest-only publication with its own original base.
PeerStart ==
    /\ peer = "ready" /\ phase # "done" /\ writers = {} /\ ~typed
    /\ peer' = "post" /\ writers' = writers \cup {"peer"}
    /\ generation' = generation + 1
    /\ UNCHANGED <<kind, phase, server, checked, baseline, drafts, late,
                   dialog, sends, result, verified, proof>>

PeerReply ==
    /\ peer = "post"
    /\ server' = IF server = Initial THEN <<1,0,0>> ELSE server
    /\ peer' = "read" /\ generation' = generation + 1
    /\ UNCHANGED <<kind, phase, checked, writers, baseline, drafts, late,
                   dialog, sends, result, verified, proof>>

PeerRead ==
    /\ peer = "read"
    /\ checked' = server /\ writers' = writers \ {"peer"} /\ peer' = "done"
    /\ peerDraft' = IF server[1] = 1 /\ ~typed THEN 0 ELSE peerDraft
    /\ allCleared' = IF peerDraft' = 0 THEN allCleared \cup {"peer"} ELSE allCleared
    /\ UNCHANGED <<kind, phase, server, generation, baseline, typed, own,
                   continued, policy, late, dialog, sends, result, verified, proof>>

\* A distinct later digest edit, including while the primary save is pending.
PeerEdit ==
    /\ ~typed /\ phase # "done" /\ peer \in {"ready","done","post","read"}
    /\ typed' = TRUE /\ peerDraft' = 2
    /\ UNCHANGED <<kind, phase, world, baseline, peer, own, continued, policy,
                   allCleared, late, dialog, sends, result, verified, proof>>

\* Another client has no browser lock. Its minute change can land even after review.
ChangeMinute ==
    /\ server[3] # 1 /\ phase # "done"
    /\ server' = [server EXCEPT ![3] = 1]
    /\ UNCHANGED <<kind, phase, checked, writers, generation, baseline, peer,
                   drafts, late, dialog, sends, result, verified, proof>>

\* A generation-zero checked response is ignored after either writer starts.
DelayedRead ==
    /\ late /\ phase # "done"
    /\ late' = FALSE
    /\ checked' = IF generation = 0 THEN server ELSE checked
    /\ UNCHANGED <<kind, phase, server, writers, generation, baseline, peer,
                   drafts, dialog, sends, result, verified, proof>>

NeedsReview == kind \in Restore \/ (IF kind = "page" THEN result = "conflict"
                                   ELSE checked # baseline)
OpenReview ==
    /\ phase = "ready" /\ writers = {} /\ NeedsReview
    /\ phase' = "review" /\ proposal' = checked /\ stamp' = generation
    /\ UNCHANGED <<kind, world, baseline, peer, drafts, late, version,
                   reviewed, sends, result, verified, proof>>

\* Discard or retirement invalidates the version captured by the open dialog.
Retire ==
    /\ phase = "review" /\ version = 0 /\ kind \notin Restore
    /\ version' = 1 /\ own' = 0 /\ allCleared' = allCleared \cup {"retired"}
    /\ UNCHANGED <<kind, phase, world, baseline, peer, peerDraft, typed,
                   continued, policy, late, proposal, stamp, reviewed, sends,
                   result, verified, proof>>

SessionChanged ==
    /\ phase = "review"
    /\ phase' = "done"
    /\ UNCHANGED <<kind, world, baseline, peer, drafts, late, dialog, sends,
                   result, verified, proof>>

CancelStale ==
    /\ phase = "review" /\ (version # 0 \/ generation # stamp)
    /\ phase' = "done"
    /\ UNCHANGED <<kind, world, baseline, peer, drafts, late, dialog, sends,
                   result, verified, proof>>

\* The synchronous guard and register precede the first await.
Submit ==
    /\ writers = {}
    /\ (\/ phase = "ready" /\ ~NeedsReview
        \/ phase = "review" /\ version = 0 /\ generation = stamp)
    /\ phase' = "post" /\ writers' = writers \cup {"main"}
    /\ generation' = generation + 1
    /\ reviewed' = (phase = "review")
    /\ LET expected == IF phase = "review" THEN proposal
                       ELSE IF kind = "page" THEN baseline ELSE checked
       IN sends' = Append(sends, [base |-> baseline, expected |-> expected,
                                 approved |-> reviewed', valid |-> version = 0 /\ stamp = generation])
    /\ result' = "none" /\ verified' = FALSE /\ readStarted' = FALSE /\ backupVerified' = FALSE
    /\ UNCHANGED <<kind, server, checked, baseline, peer, drafts, late,
                   proposal, stamp, version, uncertainAt, retryTime>>

ContinueBackup ==
    /\ kind = "backup" /\ phase = "post" /\ ~continued
    /\ continued' = TRUE /\ own' = 2
    /\ UNCHANGED <<kind, phase, world, baseline, peer, peerDraft, typed, policy,
                   allCleared, late, dialog, sends, result, verified, proof>>

\* Environment observation of a conditional request. A lost receipt permits
\* both effects. "partial" is the exact backup.time echo in a 503.
Expected == sends[Len(sends)].expected
Accepted == {"committed", "partial"}
WithChanges(t) == IF kind = "page" THEN <<t[1],1,2>> ELSE [t EXCEPT ![2] = 1]
Reply ==
    /\ phase = "post"
    /\ result' \in IF server # Expected THEN {"conflict","uncertain"}
                   ELSE {"committed","uncertain","refused"} \cup
                        (IF kind = "backup" THEN {"partial"} ELSE {})
    /\ LET saved == WithChanges(server)
       IN server' \in IF result' \in Accepted THEN {saved}
                      ELSE IF result' = "uncertain" /\ server = Expected THEN {server,saved}
                      ELSE {server}
    /\ phase' = "read" /\ generation' = generation + 1
    /\ readStarted' = TRUE
    /\ uncertainAt' = IF result' = "uncertain" THEN Len(sends) ELSE uncertainAt
    /\ baseline' = IF result' \in Accepted /\ (kind = "page" \/ (kind = "backup" /\ continued))
                   THEN WithChanges(Expected) ELSE baseline
    /\ own' = IF kind = "backup" /\ result' \in Accepted /\ ~continued THEN 0 ELSE own
    /\ policy' = (policy /\ result' # "committed")
    /\ allCleared' = IF own' = 0 THEN allCleared \cup {"main"} ELSE allCleared
    /\ UNCHANGED <<kind, checked, writers, peer, peerDraft, typed, continued,
                   late, dialog, sends, verified, retryTime, backupVerified>>

\* Check a complete triple independently of the receipt. No automatic retry.
Readback ==
    /\ phase = "read" /\ verified' \in BOOLEAN
    /\ checked' = IF verified' THEN server ELSE checked
    /\ writers' = writers \ {"main"}
    /\ phase' = IF kind # "page" THEN "refresh"
                ELSE IF result = "conflict" /\ verified' /\ Len(sends) = 1 THEN "ready" ELSE "done"
    /\ own' = IF kind = "page" /\ (result = "committed" \/
                 (result = "uncertain" /\ verified' /\ checked'[2] = 1)) THEN 0 ELSE own
    /\ peerDraft' = peerDraft
    /\ allCleared' = IF own' = 0 THEN allCleared \cup {"main"} ELSE allCleared
    /\ UNCHANGED <<kind, server, generation, baseline, peer, typed, continued,
                   policy, late, dialog, sends, result, proof>>

\* Drawer, restore and backup await another view refresh outside the fence.
\* Bound the second submission to the unchanged proposal. Later typing stays live.
FinishView ==
    /\ phase = "refresh"
    /\ \E bv \in (IF kind = "backup" THEN BOOLEAN ELSE {TRUE}) :
         /\ backupVerified' = bv
         /\ phase' = IF result = "conflict" /\ verified /\ (kind # "backup" \/ bv)
                        /\ Len(sends) = 1 /\ ~continued THEN "ready"
                     ELSE IF result = "partial" /\ own = 0 THEN "retry" ELSE "done"
         /\ own' = IF ~continued /\ (result \in Accepted \/
                      (result = "uncertain" /\ kind \notin Restore /\
                       (IF kind = "backup" THEN bv /\ server[2] = 1
                        ELSE verified /\ checked[2] = 1)))
                   THEN 0 ELSE own
         /\ baseline' = IF kind = "drawer" /\ result = "committed" THEN WithChanges(Expected) ELSE baseline
         /\ allCleared' = IF own' = 0 THEN allCleared \cup {"main"} ELSE allCleared
    /\ UNCHANGED <<kind, world, peer, peerDraft, typed, continued, policy, late,
                   dialog, sends, result, verified, readStarted, uncertainAt, retryTime>>

RetryPolicy ==
    /\ phase = "retry" /\ policy
    /\ retryTime' = (own # 0)
    /\ phase' = "policy"
    /\ UNCHANGED <<kind, world, baseline, peer, drafts, late, dialog, sends,
                   result, verified, readStarted, uncertainAt, backupVerified>>

PolicyReply ==
    /\ phase = "policy"
    /\ phase' = "done" /\ policy' \in BOOLEAN
    /\ UNCHANGED <<kind, world, baseline, peer, peerDraft, typed, own, continued,
                   allCleared, late, dialog, sends, result, verified, proof>>

Done == phase = "done" /\ writers = {} /\ UNCHANGED vars
Next ==
    \/ PeerStart \/ PeerReply \/ PeerRead \/ PeerEdit \/ ChangeMinute
    \/ SessionChanged \/ DelayedRead \/ OpenReview \/ Retire \/ CancelStale \/ Submit
    \/ ContinueBackup \/ Reply \/ Readback \/ FinishView \/ RetryPolicy \/ PolicyReply \/ Done
Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ kind \in Kinds /\ phase \in Stages /\ server \in Triples
    /\ checked \in Triples /\ baseline \in Triples /\ proposal \in Triples
    /\ writers \subseteq {"main","peer"} /\ generation \in 0..6
    /\ peer \in {"ready","post","read","done"} /\ peerDraft \in 0..2
    /\ own \in 0..2 /\ stamp \in 0..6 /\ version \in 0..1
    /\ {typed, continued, policy, late, reviewed, verified, readStarted, retryTime, backupVerified} \subseteq BOOLEAN
    /\ result \in Results /\ uncertainAt \in 0..2
    /\ Len(sends) <= 2
    /\ sends \in Seq([base : Triples, expected : Triples, approved : BOOLEAN, valid : BOOLEAN])
    /\ allCleared \subseteq {"peer","main","retired"}

OriginalTriplePreserved ==
    /\ \A i \in DOMAIN sends : sends[i].base = Initial
    /\ IF result \in Accepted /\ (kind = "page" \/ (kind = "backup" /\ continued)
                                    \/ (kind = "drawer" /\ phase = "done"))
       THEN baseline = WithChanges(Expected) ELSE baseline = Initial
OneTimingWriter ==
    /\ writers # {"main","peer"}
    /\ ("main" \in writers) = (phase \in {"post","read"})
    /\ ("peer" \in writers) = (peer \in {"post","read"})
ExplicitConflictReview ==
    /\ \A i \in DOMAIN sends :
         /\ (sends[i].expected # Initial \/ i > 1 \/ kind \in Restore) => sends[i].approved
         /\ sends[i].approved => sends[i].valid
    /\ (phase = "post" => ((Expected # Initial \/ Len(sends) > 1) => reviewed))
UncertainWriteReadback ==
    /\ (result = "uncertain" => uncertainAt > 0)
    /\ (uncertainAt > 0 => readStarted /\ Len(sends) = uncertainAt /\ phase \in {"read","refresh","done"})
IndependentDraftPreserved ==
    /\ (typed => peerDraft = 2)
    /\ ("main" \in allCleared => own = 0 /\ (result \in Accepted \/ (result = "uncertain" /\ verified /\ (kind # "backup" \/ backupVerified))))
    /\ (continued => own = 2 /\ "main" \notin allCleared)
    /\ ("peer" \in allCleared => peer = "done" /\ server[1] = 1)
    /\ ("retired" \in allCleared => own = 0 /\ version = 1)
NoRepeatedCommittedTime ==
    /\ ~retryTime
    /\ (result = "partial" /\ ~continued => own = 0 /\ "main" \in allCleared)
    /\ (phase \in {"retry","policy"} => own = 0 /\ policy)
=============================================================================
