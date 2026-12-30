---------------- MODULE McpToolAuthority ----------------
(*
 * Sync commit: 6e2795e2
 * HER MCP negotiation, menu authority and session binding
 *)
EXTENDS Naturals

VARIABLES phase, path, profile, tool, input, initial, edited, listed,
          captured, registered, target, checked, reply, invoked, liveAtCall
request == <<path, profile, tool, input, initial>>
decisions == <<captured, registered, target, checked>>
result == <<reply, invoked, liveAtCall>>
vars == <<phase, request, edited, listed, decisions, result>>

Wire == {"core","aux"}
Calls == {"valid","other","empty","missing","invalid"}
Silent == input \in {"notify","badId","badMeta"}
Controls == {"notify","badId","badMeta","nullCall","known","fallback","list"}
Learning == IF edited THEN ~initial ELSE initial
\* Chat and Reserved2, projected onto three registered names.
Eligible ==
    CASE tool = "memory_write" -> path # "aux"
      [] tool = "qq_send_message" -> path # "aux" /\ profile = "mimic"
      [] OTHER -> path # "core"
Enabled(learn) == Eligible /\ (tool # "memory_write" \/ learn)
SchemaOK == input \in {"valid","other","empty"}
Exit == IF path = "turn" THEN "end" ELSE "write"

Init ==
    /\ path \in Wire \cup {"turn"}
    /\ profile \in (IF path = "aux" THEN {"chat"} ELSE {"chat","mimic"})
    /\ tool \in {"memory_write","qq_send_message","web_fetch"}
    /\ input \in (IF path = "turn" THEN Calls ELSE Calls \cup Controls)
    /\ initial \in BOOLEAN
    /\ phase = (IF path = "turn" THEN "capture" ELSE "receive")
    /\ edited = FALSE /\ listed = 0
    /\ captured = FALSE /\ registered = FALSE /\ checked = FALSE
    /\ target = "none" /\ reply = "none" /\ invoked = FALSE /\ liveAtCall = FALSE

TypeOK ==
    /\ phase \in {"receive","handle","capture","lookup","schema","bind","verify","invoke","write","end"}
    /\ path \in Wire \cup {"turn"} /\ profile \in {"chat","mimic"}
    /\ tool \in {"memory_write","qq_send_message","web_fetch"} /\ input \in Calls \cup Controls
    /\ initial \in BOOLEAN /\ edited \in BOOLEAN /\ listed \in 0..2
    /\ captured \in BOOLEAN /\ registered \in BOOLEAN /\ checked \in BOOLEAN
    /\ target \in {"none","A","B"} /\ invoked \in BOOLEAN /\ liveAtCall \in BOOLEAN
    /\ reply \in {"none","error","preferred","requested","menu","outcome"}

NegotiatedProtocol ==
    phase = "end" /\ path \in Wire =>
        reply = CASE Silent -> "none"
                  [] input = "known" -> "requested"
                  [] input = "fallback" -> "preferred"
                  [] input = "list" -> "menu"
                  [] input = "nullCall" -> "error"
                  [] OTHER -> "outcome"
RegisteredToolsOnly == invoked => registered /\ checked /\ Eligible
CapturedMenuIsCeiling == invoked /\ path = "turn" => captured
LiveDenialWins == invoked => liveAtCall
TargetBinding == invoked /\ tool # "web_fetch" => target = "A"
NoInvalidRequestEffect == invoked => SchemaOK /\ ~Silent

\* Concurrent list worker reads a generation. No call inherits this authority.
ListSnapshot ==
    /\ path = "core" /\ input \in Calls /\ phase # "end" /\ listed = 0
    /\ listed' = IF edited THEN 2 ELSE 1
    /\ UNCHANGED <<phase, request, edited, decisions, result>>

EditLearning ==
    /\ path # "aux" /\ tool = "memory_write" /\ phase \notin {"capture","write","end"}
    /\ ~(phase = "invoke" /\ path = "core")
    /\ ~edited /\ edited' = TRUE
    /\ UNCHANGED <<phase, request, listed, decisions, result>>

Envelope ==
    /\ phase = "receive"
    /\ phase' = IF Silent THEN "end" ELSE "handle"
    /\ UNCHANGED <<request, edited, listed, decisions, result>>

Handle ==
    /\ phase = "handle"
    /\ phase' = IF input \in Calls THEN "lookup" ELSE "write"
    /\ reply' = CASE input = "known" -> "requested"
                  [] input = "list" -> "menu"
                  [] input = "nullCall" -> "error"
                  [] input \in Calls -> "outcome"
                  [] OTHER -> "preferred"
    /\ UNCHANGED <<request, edited, listed, decisions, invoked, liveAtCall>>

Capture ==
    /\ phase = "capture" /\ phase' = "lookup"
    /\ captured' = Enabled(initial)
    /\ UNCHANGED <<request, edited, listed, registered, target, checked, result>>

Lookup ==
    /\ phase = "lookup" /\ phase' = "schema"
    /\ registered' = IF path = "turn" THEN captured ELSE Enabled(Learning)
    /\ UNCHANGED <<request, edited, listed, captured, target, checked, result>>

PrepareCall ==
    /\ phase = "schema"
    /\ phase' = IF registered /\ SchemaOK THEN "bind" ELSE Exit
    /\ UNCHANGED <<request, edited, listed, decisions, result>>

\* A nonempty QQ key survives stdio defaulting. Empty strings pass the schema.
BindSession ==
    /\ phase = "bind"
    /\ LET mismatch == tool # "web_fetch" /\ input = "other"
           refuse == (path = "turn" /\ (mismatch \/ ~Enabled(Learning)))
                     \/ (tool = "memory_write" /\ path = "core" /\ input = "empty")
       IN /\ target' = IF tool = "web_fetch" THEN "none" ELSE IF mismatch THEN "B" ELSE "A"
          /\ phase' = IF refuse THEN Exit ELSE "verify"
    /\ UNCHANGED <<request, edited, listed, captured, registered, checked, result>>

\* Memory checks under the social gate. Only the turn releases it before execution.
\* For a static stdio tool the permission bit is the registration result.
Verify ==
    /\ phase = "verify"
    /\ checked' = IF path # "turn" /\ tool # "memory_write" THEN registered ELSE Enabled(Learning)
    /\ phase' = IF checked' THEN "invoke" ELSE Exit
    /\ UNCHANGED <<request, edited, listed, captured, registered, target, result>>

Invoke ==
    /\ phase = "invoke" /\ phase' = Exit
    /\ invoked' = TRUE /\ liveAtCall' = Enabled(Learning)
    /\ UNCHANGED <<request, edited, listed, decisions, reply>>

WriteResponse ==
    /\ phase = "write" /\ phase' = "end"
    /\ UNCHANGED <<request, edited, listed, decisions, result>>

Done == phase = "end" /\ UNCHANGED vars

Next ==
    \/ ListSnapshot
    \/ EditLearning
    \/ Envelope
    \/ Handle
    \/ Capture
    \/ Lookup
    \/ PrepareCall
    \/ BindSession
    \/ Verify
    \/ Invoke
    \/ WriteResponse
    \/ Done

Spec == Init /\ [][Next]_vars
======================================================
