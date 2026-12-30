-------------------- MODULE RuntimeLockHierarchy --------------------
(*
 * Sync commit: 623923d6
 * HER gate acquisition and retry order
 *)
EXTENDS Naturals, Sequences

VARIABLES chain, pos, held, retry, failed
vars == <<chain,pos,held,retry,failed>>
P == 1..3
Chains == {"restore","settings","release","interaction","feedback"}
\* Suffix S denotes shared. Each row is one nested acquisition prefix.
Plans ==
    CASE chain = "restore" ->
         << <<"update","restore","credential","tasks","writers">>,
            <<"restoreS","writersS">>, <<"writersS">> >>
      [] chain = "settings" ->
         << <<"writers","social","authority","store">>,
            <<"writersS","social","authority","store">>, <<"store">> >>
      [] chain = "release" ->
         << <<"update","turn","check">>, <<"turnS","check","social","probe">>,
            <<"update","check","social">> >>
      [] chain = "interaction" ->
         << <<"restoreS","writersS","interaction","social">>,
            <<"credential","writersS","social">>, <<"interaction","social">> >>
      [] OTHER ->
         << <<"feedback","authority">>, <<"feedback","authority">>, <<"authority">> >>
Gates == {"update","restore","restoreS","credential","tasks","writers","writersS",
          "social","authority","store","turn","turnS","check","interaction","feedback"}
Shared == {"writersS","restoreS","turnS"}
Gate(g) == CASE g = "writersS" -> "writers"
             [] g = "restoreS" -> "restore"
             [] g = "turnS" -> "turn"
             [] g = "probe" -> "update"
             [] OTHER -> g
Want(p) == IF pos[p] = 0 THEN "done"
           ELSE IF pos[p] > Len(Plans[p]) THEN "return" ELSE Plans[p][pos[p]]
Busy(p,q) ==
    \E g \in held[q] :
        /\ Gate(g) = Gate(Want(p))
        /\ ~(g \in Shared /\ Want(p) \in Shared)
Free(p) == \A q \in P : ~Busy(p,q)
Preview(p) == chain = "interaction" /\ p = 2
Blocking(p) ==
    /\ Want(p) \notin {"restore","restoreS","credential","turn","probe"}
    /\ ~Preview(p)
    /\ ~(chain = "feedback" /\ Want(p) = "authority" /\ p # 3)
Edge(p,q) == Blocking(p) /\ Busy(p,q)
TypeOK ==
    /\ chain \in Chains /\ pos \in [P -> 0..6]
    /\ DOMAIN held = P /\ (\A p \in P : held[p] \subseteq Gates) /\ retry \in 0..3 /\ failed \in 0..3
AcyclicBlocking ==
    /\ \A p \in P : ~Edge(p,p)
    /\ \A p,q \in P : ~(Edge(p,q) /\ Edge(q,p))
    /\ \A p,q,r \in P : ~(Edge(p,q) /\ Edge(q,r) /\ Edge(r,p))
NoUpgradeDeadlock ==
    \A p \in P : Blocking(p) =>
        ~(\E g \in held[p] \cap Shared : Gate(g) = Want(p))
NoWaitUnderAuthority ==
    /\ \A p \in P : (chain = "feedback" /\ "feedback" \in held[p] /\ Want(p) = "authority")
                     => ~Blocking(p)
    /\ \A p \in P : (Preview(p) /\ Want(p) = "social") => ~Blocking(p)
    /\ \A p \in P : (retry = p /\ pos[p] = 1) => held[p] = {}
ExclusiveRestoreIsolation ==
    \A p,q \in P : "writers" \in held[p] => "writersS" \notin held[q]
ReleaseOnFailure ==
    /\ \A p \in P : failed = p => held[p] = {}
    /\ \A p \in P : pos[p] = 0 => held[p] = {}

Init ==
    /\ chain \in Chains /\ pos = <<1,1,1>>
    /\ held = <<{},{},{}>> /\ retry = 0 /\ failed = 0

Acquire ==
    \E p \in P :
        /\ Want(p) \in Gates
        /\ Free(p)  \* acquire
        /\ pos' = [pos EXCEPT ![p] = @ + 1]
        /\ held' = [held EXCEPT ![p] = @ \cup {Want(p)}]
        /\ UNCHANGED <<chain,retry,failed>>
\* Under a turn guard the reverse update check never retains the gate.
ProbeUpdate ==
    \E p \in P :
        /\ Want(p) = "probe" /\ Free(p)
        /\ pos' = [pos EXCEPT ![p] = @ + 1]
        /\ UNCHANGED <<chain,held,retry,failed>>
\* One injected failure, or a busy refusal/deadline. Scope exit drops
\* all locals. Further busy callers can also return after contention.
Fail ==
    \E p \in P :
        /\ pos[p] > 0 /\ (failed = 0 \/ ~Free(p))
        /\ ~(chain = "release" /\ Want(p) = "turnS" /\ ~Free(p))
        /\ pos' = [pos EXCEPT ![p] = 0]
        /\ held' = [held EXCEPT ![p] = {}]  \* unwind
        /\ failed' = p
        /\ UNCHANGED <<chain,retry>>
\* Preview drops prepare() before sleeping. Feedback retries outside the
\* append closure. retry records the last restart only at that boundary.
RetryOutside ==
    \E p \in P :
        /\ retry = 0
        /\ ((Preview(p) /\ Want(p) = "social" /\ ~Free(p))
            \/ (chain = "feedback" /\ p # 3 /\ Want(p) = "return"))
        /\ pos' = [pos EXCEPT ![p] = 1]
        /\ held' = [held EXCEPT ![p] = {}]  \* before sleep
        /\ retry' = p
        /\ UNCHANGED <<chain,failed>>
Return ==
    \E p \in P :
        /\ Want(p) = "return"
        /\ pos' = [pos EXCEPT ![p] = 0]
        /\ held' = [held EXCEPT ![p] = {}]
        /\ UNCHANGED <<chain,retry,failed>>
Done == pos = <<0,0,0>> /\ UNCHANGED vars

Next == Acquire
     \/ ProbeUpdate
     \/ Fail
     \/ RetryOutside
     \/ Return
     \/ Done

Spec == Init /\ [][Next]_vars
============================================================
