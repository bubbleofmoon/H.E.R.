---- MODULE TranscriptionPipeline ----
(* Sync commit: 799517c8
 * HER transcription deadlines, results and worker shutdown
 *)
EXTENDS Naturals, FiniteSets

VARIABLES mode, phase, listener, workers, running, handle, cancelled, now, due, attempt,
              download, helper, peer, cache, events, allStored, result, routed, patched, token,
              patchToken, dualWrite
vars == <<mode, phase, listener, workers, running, handle, cancelled, now, due, attempt,
              download, helper, peer, cache, events, allStored, result, routed, patched, token,
              patchToken, dualWrite>>

Jobs == 1..2
Peer == 2
\* Event, conversation and sanitized text/emotion/events are distinguishable.
Row(i) == [event |-> i, key |-> i, text |-> i, emotion |-> i, cues |-> {i}]
Rows == {Row(i) : i \in Jobs}
Modes == {"overlap","cached","shutdown"}
Phases == {"submit","queued","claimed","download","request","socket","accepted","reserved",
           "working","reply","store","release","notify","queuedResult","drained","mirror","patch","end"}

\* One unit each for grace and hold margin, two units of attempt time.
Init ==
    /\ mode \in Modes /\ phase = "submit"
    /\ listener = "open" /\ workers = {} /\ running = {}
    /\ handle = FALSE /\ cancelled = FALSE
    /\ now = 0 /\ due = 0 /\ attempt = 0 /\ download = 0 /\ helper = 0
    /\ peer = "pending"
    /\ cache = IF mode = "cached" THEN {Row(Peer)} ELSE {}
    /\ events = {} /\ allStored = IF mode = "cached" THEN {Row(Peer)} ELSE {}
    /\ dualWrite = FALSE
    /\ result = {} /\ routed = {} /\ patched = {} /\ token = 1 /\ patchToken = 0

\* First job missed preflight. The hub owns the handle table exclusively.
Submit ==
    /\ phase = "submit"
    /\ handle' = TRUE /\ due' = now + 4 /\ phase' = "queued"
    /\ UNCHANGED <<mode, listener, workers, running, cancelled, now, attempt, download, helper, peer,
              cache, events, allStored, result, routed, patched, token, patchToken,
              dualWrite>>

Delay ==
    /\ phase \in {"queued","claimed","download","request","working","queuedResult"}
    /\ now < 4 /\ mode = "overlap"
    /\ now' = now + 1
    /\ UNCHANGED <<mode, phase, listener, workers, running, handle, cancelled, due, attempt, download,
              helper, peer, cache, events, allStored, result, routed, patched, token, patchToken,
              dualWrite>>

Claim ==
    /\ phase = "queued" /\ handle
    /\ running' = running \cup {1} /\ phase' = "claimed"
    /\ UNCHANGED <<mode, listener, workers, handle, cancelled, now, due, attempt, download, helper, peer,
              cache, events, allStored, result, routed, patched, token, patchToken,
              dualWrite>>

\* Second miss competes at the actual compare_exchange.
Contend ==
    /\ mode = "overlap" /\ peer = "pending" /\ 1 \in running
    /\ running' = IF running = {} THEN {Peer} ELSE running
    /\ peer' = IF Peer \in running' THEN "claimed" ELSE "busy"
    /\ UNCHANGED <<mode, phase, listener, workers, handle, cancelled, now, due, attempt, download,
              helper, cache, events, allStored, result, routed, patched, token, patchToken,
              dualWrite>>

\* Cache lookup and optional mirror are different journal calls.
Lookup ==
    /\ mode = "cached" /\ peer = "pending"
    /\ peer' = IF Row(Peer) \in cache THEN "hit" ELSE "miss"
    /\ UNCHANGED <<mode, phase, listener, workers, running, handle, cancelled, now, due, attempt,
              download, helper, cache, events, allStored, result, routed, patched, token,
              patchToken, dualWrite>>

Mirror ==
    /\ peer = "hit"
    /\ events' = events \cup {Row(Peer)}
    /\ peer' = "mirrored"
    /\ UNCHANGED <<mode, phase, listener, workers, running, handle, cancelled, now, due, attempt,
              download, helper, cache, allStored, result, routed, patched, token, patchToken,
              dualWrite>>

StartAttempt ==
    /\ phase = "claimed" /\ handle
    /\ attempt' = now + 2
    /\ phase' = "download"
    /\ UNCHANGED <<mode, listener, workers, running, handle, cancelled, now, due, download, helper, peer,
              cache, events, allStored, result, routed, patched, token, patchToken,
              dualWrite>>

Fetch ==
    /\ phase = "download" /\ now < attempt
    /\ download' = attempt - 1
    /\ phase' = IF now < download' THEN "request" ELSE "release"
    /\ UNCHANGED <<mode, listener, workers, running, handle, cancelled, now, due, attempt, helper, peer,
              cache, events, allStored, result, routed, patched, token, patchToken,
              dualWrite>>

Request ==
    /\ phase = "request" /\ now < attempt
    /\ helper' = attempt
    /\ phase' = "socket"
    /\ UNCHANGED <<mode, listener, workers, running, handle, cancelled, now, due, attempt, download,
              peer, cache, events, allStored, result, routed, patched, token, patchToken,
              dualWrite>>

Accept ==
    /\ phase = "socket"
    /\ phase' = IF listener = "open" THEN "accepted" ELSE "release"
    /\ UNCHANGED <<mode, listener, workers, running, handle, cancelled, now, due, attempt, download,
              helper, peer, cache, events, allStored, result, routed, patched, token, patchToken,
              dualWrite>>

\* The listener already read the stop flag. Admission precedes spawning.
Reserve ==
    /\ phase = "accepted"
    /\ phase' = IF workers = {} THEN "reserved" ELSE "release"
    /\ UNCHANGED <<mode, listener, workers, running, handle, cancelled, now, due, attempt, download,
              helper, peer, cache, events, allStored, result, routed, patched, token, patchToken,
              dualWrite>>

Spawn ==
    /\ phase = "reserved"
    /\ workers' = workers \cup {1}
    /\ phase' = "working"
    /\ UNCHANGED <<mode, listener, running, handle, cancelled, now, due, attempt, download, helper, peer,
              cache, events, allStored, result, routed, patched, token, patchToken,
              dualWrite>>

\* Last free helper slot can instead be held by an independent request.
OtherWorker ==
    /\ mode = "shutdown" /\ listener = "open"
    /\ phase \in {"queued","claimed","download","request","socket"}
    /\ workers = {}
    /\ peer = "pending" /\ peer' = "busy"
    /\ workers' = {Peer}
    /\ UNCHANGED <<mode, phase, listener, running, handle, cancelled, now, due, attempt, download,
              helper, cache, events, allStored, result, routed, patched, token, patchToken,
              dualWrite>>

Stop ==
    /\ mode = "shutdown" /\ listener = "open"
    /\ listener' = "stopping"
    /\ UNCHANGED <<mode, phase, workers, running, handle, cancelled, now, due, attempt, download, helper,
              peer, cache, events, allStored, result, routed, patched, token, patchToken,
              dualWrite>>

Join ==
    /\ listener = "stopping" /\ phase \notin {"accepted","reserved"}
    /\ listener' = "joined"
    /\ UNCHANGED <<mode, phase, workers, running, handle, cancelled, now, due, attempt, download, helper,
              peer, cache, events, allStored, result, routed, patched, token, patchToken,
              dualWrite>>

\* Writing the response and dropping ActiveWorkerGuard are independent.
Answer ==
    /\ phase = "working" /\ 1 \in workers
    /\ now < attempt
    /\ result' \in {{}, {Row(1)}}
    /\ phase' = "reply"
    /\ UNCHANGED <<mode, listener, workers, running, handle, cancelled, now, due, attempt, download,
              helper, peer, cache, events, allStored, routed, patched, token, patchToken,
              dualWrite>>

WorkerExit ==
    /\ \E i \in workers :
          /\ i # 1 \/ phase # "working"
          /\ workers' = workers \ {i}
    /\ UNCHANGED <<mode, phase, listener, running, handle, cancelled, now, due, attempt, download,
              helper, peer, cache, events, allStored, result, routed, patched, token, patchToken,
              dualWrite>>

Timeout ==
    /\ phase \in {"download","request","working"} /\ now >= attempt
    /\ phase' = "release"
    /\ UNCHANGED <<mode, listener, workers, running, handle, cancelled, now, due, attempt, download,
              helper, peer, cache, events, allStored, result, routed, patched, token, patchToken,
              dualWrite>>

Receive ==
    /\ phase = "reply"
    /\ phase' = IF handle /\ result # {} /\ now < attempt THEN "store" ELSE "release"
    /\ UNCHANGED <<mode, listener, workers, running, handle, cancelled, now, due, attempt, download,
              helper, peer, cache, events, allStored, result, routed, patched, token, patchToken,
              dualWrite>>

\* A single immediate transaction inserts, prunes and updates the event.
Store ==
    /\ phase = "store"
    /\ dualWrite' = TRUE /\ cache' = result
    /\ events' = events \cup result
    /\ allStored' = allStored \cup result
    /\ phase' = "release"
    /\ UNCHANGED <<mode, listener, workers, running, handle, cancelled, now, due, attempt, download,
              helper, peer, result, routed, patched, token, patchToken>>

StoreFailed ==
    /\ phase = "store"
    /\ phase' = "release"
    /\ UNCHANGED <<mode, listener, workers, running, handle, cancelled, now, due, attempt, download,
              helper, peer, cache, events, allStored, result, routed, patched, token, patchToken,
              dualWrite>>

Release ==
    /\ phase = "release"
    /\ running' = running \ {1}
    /\ phase' = IF handle THEN "notify" ELSE "end"
    /\ UNCHANGED <<mode, listener, workers, handle, cancelled, now, due, attempt, download, helper, peer,
              cache, events, allStored, result, routed, patched, token, patchToken,
              dualWrite>>

Notify ==
    /\ phase = "notify"
    /\ phase' = "queuedResult"
    /\ UNCHANGED <<mode, listener, workers, running, handle, cancelled, now, due, attempt, download,
              helper, peer, cache, events, allStored, result, routed, patched, token, patchToken,
              dualWrite>>

\* A blocking operation may outlive cancellation. An already sent result
\* remains in the channel. No abort retracts a committed journal write.
Cancel ==
    /\ handle
    /\ handle' = FALSE /\ cancelled' = TRUE
    /\ phase' = CASE phase \in {"queued","notify"} -> "end"
                   [] phase = "claimed" -> "release"
                   [] OTHER -> phase
    /\ UNCHANGED <<mode, listener, workers, running, now, due, attempt, download, helper, peer, cache,
              events, allStored, result, routed, patched, token, patchToken, dualWrite>>

Expire ==
    /\ handle /\ now >= due /\ phase # "queuedResult"
    /\ handle' = FALSE
    /\ phase' = CASE phase \in {"queued","notify"} -> "end"
                   [] phase = "claimed" -> "release"
                   [] OTHER -> phase
    /\ UNCHANGED <<mode, listener, workers, running, cancelled, now, due, attempt, download, helper,
              peer, cache, events, allStored, result, routed, patched, token, patchToken,
              dualWrite>>

\* try_recv is drained before the expiry scan. Only removed handles settle.
Drain ==
    /\ phase = "queuedResult"
    /\ routed' = IF handle THEN result ELSE {}
    /\ handle' = FALSE /\ phase' = "drained"
    /\ UNCHANGED <<mode, listener, workers, running, cancelled, now, due, attempt, download, helper,
              peer, cache, events, allStored, result, patched, token, patchToken,
              dualWrite>>

Rotate ==
    /\ token = 1 /\ mode = "cached"
    /\ token' = 2
    /\ UNCHANGED <<mode, phase, listener, workers, running, handle, cancelled, now, due, attempt,
              download, helper, peer, cache, events, allStored, result, routed, patched, patchToken,
              dualWrite>>

ObserveToken ==
    /\ phase = "drained"
    /\ phase' = IF token = 1 /\ routed # {} THEN "mirror" ELSE "end"
    /\ UNCHANGED <<mode, listener, workers, running, handle, cancelled, now, due, attempt, download,
              helper, peer, cache, events, allStored, result, routed, patched, token, patchToken,
              dualWrite>>

\* The hub can write the event alone even if the prior dual write failed.
MirrorEvent ==
    /\ phase = "mirror"
    /\ events' = events \cup routed
    /\ allStored' = allStored \cup routed
    /\ phase' = "patch"
    /\ UNCHANGED <<mode, listener, workers, running, handle, cancelled, now, due, attempt, download,
              helper, peer, cache, result, routed, patched, token, patchToken, dualWrite>>

Patch ==
    /\ phase = "patch"
    /\ patchToken' = token
    /\ patched' = IF token = 1 THEN routed ELSE {}
    /\ phase' = "end"
    /\ UNCHANGED <<mode, listener, workers, running, handle, cancelled, now, due, attempt, download,
              helper, peer, cache, events, allStored, result, routed, token, dualWrite>>

Done ==
    /\ phase = "end" /\ workers = {}
    /\ (mode # "cached" \/ (token = 2 /\ peer \in {"mirrored","miss"}))
    /\ (mode # "shutdown" \/ listener = "joined")
    /\ UNCHANGED vars

TypeOK ==
    /\ mode \in Modes /\ phase \in Phases
    /\ listener \in {"open","stopping","joined"}
    /\ workers \subseteq Jobs /\ running \subseteq Jobs
    /\ {handle, cancelled, dualWrite} \subseteq BOOLEAN
    /\ {now,due,attempt,download,helper} \subseteq 0..6
    /\ peer \in {"pending","hit","miss","mirrored","claimed","busy"}
    /\ {cache, events, allStored, result, routed, patched} \subseteq SUBSET Rows
    /\ token \in Jobs /\ patchToken \in 0..2

BoundedAdmission ==
    Cardinality(running) <= 1 /\ Cardinality(workers) <= 1
    /\ (phase = "working" => 1 \in running /\ 1 \in workers)

DeadlinePreserved ==
    /\ (attempt # 0 => attempt + 1 <= due)
    /\ download <= attempt /\ helper <= attempt /\ helper <= due

CorrectTranscriptTarget ==
    /\ result \subseteq {Row(1)} /\ routed \subseteq result
    /\ patched \subseteq routed /\ (patched # {} => patchToken = 1)

CancellationDominatesLateResult ==
    cancelled => ~handle /\ routed = {} /\ patched = {}

CoherentTranscriptCache ==
    /\ allStored \subseteq Rows /\ cache \subseteq allStored /\ events \subseteq allStored
    /\ Cardinality(cache) <= 1
    /\ (dualWrite => cache = {Row(1)} /\ Row(1) \in allStored)
    /\ (~dualWrite /\ mode = "cached" => cache = {Row(Peer)})
    /\ (Row(1) \in allStored => Row(1) \in events)
    /\ (peer = "mirrored" => Row(Peer) \in events)
    /\ (mode = "cached" => Row(Peer) \in allStored)
    /\ \A a \in cache, b \in events : a.event = b.event => a = b

ShutdownContractExplicit ==
    listener = "joined" => workers = {}

Next ==
    \/ Submit
    \/ Delay
    \/ Claim
    \/ Contend
    \/ Lookup
    \/ Mirror
    \/ StartAttempt
    \/ Fetch
    \/ Request
    \/ Accept
    \/ Reserve
    \/ Spawn
    \/ OtherWorker
    \/ Stop
    \/ Join
    \/ Answer
    \/ WorkerExit
    \/ Timeout
    \/ Receive
    \/ Store
    \/ StoreFailed
    \/ Release
    \/ Notify
    \/ Cancel
    \/ Expire
    \/ Drain
    \/ ObserveToken
    \/ MirrorEvent
    \/ Rotate
    \/ Patch
    \/ Done

Spec == Init /\ [][Next]_vars
====
