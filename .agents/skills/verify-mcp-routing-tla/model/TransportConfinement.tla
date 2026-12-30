---------------- MODULE TransportConfinement ----------------
(*
 * Sync commit: 6e2795e2
 * HER destination checks, transfer budgets and HTTP framing
 *)
EXTENDS Naturals

VARIABLES phase, kind, secret, now, hop, validated, pin, peer, connected, credentialHop,
          lateDns, wide, framing, chunks, bytes, overhead, accepted
options == <<kind, secret>>
destination == <<hop, validated, pin, peer, connected, credentialHop>>
body == <<wide, framing, chunks, bytes, overhead, accepted>>
vars == <<phase, options, now, destination, lateDns, body>>

Kinds == {"media","voice","timed","exact","post","local","split","console"}
Loop == kind \in {"local","split"}
Public == ~Loop /\ kind # "console"
Class == IF Public THEN "public" ELSE "loop"
Total == kind \notin {"media","exact","split"}
Expired == Total /\ now = 2
Follow == kind \in {"media","voice","timed"} /\ hop < 2
Peers == {"none","loop","public","alternate"}
PeerClass == IF peer = "alternate" THEN "public" ELSE peer
Formats == {"none","absent","conflict","fixed","chunked"}
Phases == {"syntax","resolve","connect","head","redirect","body","finish","end"}

Init ==
    /\ kind \in Kinds
    /\ secret \in (IF kind = "post" THEN {TRUE}
                   ELSE IF Loop THEN BOOLEAN ELSE {FALSE})
    /\ phase = (IF kind = "console" THEN "head" ELSE "syntax")
    /\ now = 0 /\ hop = 0 /\ validated = 3 /\ pin = "none"
    /\ peer = "none" /\ connected = 3 /\ credentialHop = 3 /\ lateDns = FALSE
    /\ wide = FALSE /\ framing = "none" /\ chunks = 0
    /\ bytes = 0 /\ overhead = 0 /\ accepted = FALSE

TypeOK ==
    /\ phase \in Phases /\ kind \in Kinds /\ secret \in BOOLEAN /\ now \in 0..2
    /\ hop \in 0..2 /\ validated \in 0..3 /\ pin \in Peers /\ peer \in Peers
    /\ connected \in 0..3 /\ credentialHop \in 0..3 /\ lateDns \in BOOLEAN
    /\ wide \in BOOLEAN /\ framing \in Formats /\ chunks \in 0..2
    /\ bytes \in 0..4 /\ overhead \in 0..6 /\ accepted \in BOOLEAN

DestinationClassPreserved == peer = "none" \/ PeerClass = Class
ValidatedConnectionBinding == peer # "none" => peer = pin /\ pin # "none"
RedirectRevalidation == connected # 3 => connected = validated
SingleDeadline == ~lateDns /\ (accepted => ~Expired)
BoundedFraming ==
    accepted => ~wide /\ bytes <= 3 /\ overhead <= 4 /\ chunks <= 2 /\ framing # "conflict"
NoCrossDestinationCredentials == credentialHop = 3 \/ (credentialHop = 0 /\ PeerClass = Class /\ connected = 0)

Tick ==
    /\ phase \notin {"end","syntax"} /\ now < 2 /\ now' = now + 1
    /\ UNCHANGED <<phase, options, destination, lateDns, body>>

Syntax ==
    /\ phase = "syntax"
    /\ phase' \in (IF Expired THEN {"end"} ELSE {"end","resolve"})
    /\ UNCHANGED <<options, now, destination, lateDns, body>>

\* Abstract two answer classes. Mixed public answers use the rejected class.
Resolve ==
    /\ phase = "resolve"
    /\ pin' \in {"public","loop"}
    /\ lateDns' = (kind = "voice" /\ Expired)
    /\ validated' = IF pin' = Class /\ ~Expired THEN hop ELSE 3
    /\ phase' = IF validated' = 3 THEN "end" ELSE "connect"
    /\ UNCHANGED <<options, now, hop, peer, connected, credentialHop, body>>

\* Curl receives a pin or the loopback transport receives its literal endpoint.
Connect ==
    /\ phase = "connect"
    /\ phase' = IF Expired THEN "end" ELSE "head"
    /\ peer' = IF Expired THEN "none" ELSE pin
    /\ connected' = IF Expired THEN 3 ELSE hop
    /\ credentialHop' = IF secret /\ ~Expired THEN hop ELSE 3
    /\ UNCHANGED <<options, now, hop, validated, pin, lateDns, body>>

Redirect ==
    /\ phase = "head" /\ kind # "console"
    /\ phase' = IF Follow /\ ~Expired THEN "redirect" ELSE "end"
    /\ UNCHANGED <<options, now, destination, lateDns, body>>

JoinLocation ==
    /\ phase = "redirect" /\ phase' = "syntax"
    /\ hop' = hop + 1 /\ peer' = "none" /\ connected' = 3
    /\ UNCHANGED <<options, now, validated, pin, credentialHop, lateDns, body>>

\* Last read completes the separator. Only read_head rechecks the final offset.
ReadHead ==
    /\ phase = "head" /\ wide' \in BOOLEAN
    /\ framing' \in (IF Public THEN {"fixed"} ELSE Formats \ {"none"})
    /\ phase' = IF (Expired /\ ~Public) \/ (Loop /\ wide') \/ framing' = "conflict" THEN "end"
                ELSE IF kind = "console" /\ framing' = "absent" THEN "finish" ELSE "body"
    /\ UNCHANGED <<options, now, destination, lateDns, chunks, bytes, overhead, accepted>>

\* Units classify cumulative decoded and framing bytes about their respective caps.
\* Count candidate bytes even for rejected input. Acceptance is a separate observation.
ReadChunk ==
    /\ phase = "body" /\ chunks < 2
    /\ bytes' \in {bytes + 1, bytes + 2}
    /\ overhead' \in (IF kind = "console" /\ framing = "chunked"
                      THEN {overhead + 1, overhead + 3} ELSE {overhead})
    /\ chunks' = chunks + 1
    /\ phase' = IF bytes' > 3 \/ overhead' > 4 \/ (Expired /\ kind \in {"timed","local","console"})
                THEN "end" ELSE IF chunks' = 2 THEN "finish" ELSE "body"
    /\ UNCHANGED <<options, now, destination, lateDns, wide, framing, accepted>>

\* Include the console's final chunk line and trailers in the framing budget.
FinishBody ==
    /\ phase = "finish" /\ phase' = "end"
    /\ overhead' = IF kind = "console" /\ framing = "chunked" THEN overhead + 1 ELSE overhead
    /\ accepted' = (overhead' <= 4 /\ ~(kind = "timed" /\ Expired))
    /\ UNCHANGED <<options, now, destination, lateDns, wide, framing, chunks, bytes>>

Done == phase = "end" /\ UNCHANGED vars

Next ==
    \/ Tick
    \/ Syntax
    \/ Resolve
    \/ Connect
    \/ Redirect
    \/ JoinLocation
    \/ ReadHead
    \/ ReadChunk
    \/ FinishBody
    \/ Done

Spec == Init /\ [][Next]_vars
======================================================
