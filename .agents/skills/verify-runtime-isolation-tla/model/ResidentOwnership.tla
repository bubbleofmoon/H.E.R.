-------------------- MODULE ResidentOwnership --------------------
(*
 * Sync commit: 623923d6
 * HER resident gates and verified retirement
 *)
EXTENDS Naturals

\* Process indices are distinct start generations with matching release
\* images. Only process 2 can reuse process 1's numeric PID.
VARIABLES role, secondRoot, secondPid, life, marker, stop, expected, pin, hit, unknown
vars == <<role,secondRoot,secondPid,life,marker,stop,expected,pin,hit,unknown>>
P == 1..2
Root(i) == IF i = 1 THEN 1 ELSE secondRoot
Pid(i) == IF i = 1 THEN 1 ELSE secondPid
Holding(i) == life[i] \in {"locked","marked","shared","active"}
Owners(r) == {i \in P : Root(i) = r /\ Holding(i)}
End == {"refused","success"}
Running == stop \notin End
TypeOK ==
    /\ role \in {"live","console","supervisor"}
    /\ secondRoot \in P /\ secondPid \in P
    /\ life \in [P -> {"ready","locked","marked","shared","active","gone"}]
    /\ marker \in [P -> 0..2]
    /\ stop \in End \cup {"idle","probe","read","verify","pin","compare","signal","wait","return"}
    /\ expected \in 0..2 /\ pin \in 0..2 /\ hit \in 0..2 /\ unknown \in BOOLEAN

SingleResident == secondRoot # 1 \/ ~(Holding(1) /\ Holding(2))
SingleMessageSource == role # "live" \/ life # <<"active","active">>
IdentityBoundStop == hit = 0 \/ (expected # 0 /\ hit = expected /\ hit = pin)
UnknownIsNotAbsent == unknown => stop = "refused"
QuiescenceIsReal == stop = "success" => Owners(1) = {}

Init ==
    /\ role \in {"live","console","supervisor"}
    /\ secondRoot \in P /\ secondPid \in P
    /\ life = <<"ready","ready">> /\ marker = <<0,0>>
    /\ stop = "idle" /\ expected = 0 /\ pin = 0 /\ hit = 0 /\ unknown = FALSE

Change(i,l) ==
    /\ life' = [life EXCEPT ![i] = l]
    /\ UNCHANGED <<role,secondRoot,secondPid,marker,stop,expected,pin,hit,unknown>>
Advance(s) ==
    /\ stop' = s
    /\ UNCHANGED <<role,secondRoot,secondPid,life,marker,expected,pin,hit,unknown>>

\* Live and console startup serialize with the desired gate. Supervisor
\* run_cli takes the owner gate directly. A failed marker write drops it.
TakeOwner ==
    /\ Running
    /\ \E i \in P :
        /\ life[i] = "ready"
        /\ (i = 1 \/ secondPid = 2 \/ life[1] = "gone")
        /\ (stop = "idle" \/ Root(i) = 2 \/ role = "supervisor")
        /\ Owners(Root(i)) = {}
        /\ Change(i,"locked")
PublishMarker ==
    /\ Running
    /\ \E i \in P :
        /\ life[i] = "locked"
        /\ marker' = [marker EXCEPT ![Root(i)] = i]
        /\ life' = [life EXCEPT ![i] = IF role = "live" THEN "marked" ELSE "active"]
        /\ UNCHANGED <<role,secondRoot,secondPid,stop,expected,pin,hit,unknown>>
ShareEndpoint ==
    /\ Running /\ \E i \in P : life[i] = "marked" /\ Change(i,"shared")
TakeSource ==
    /\ Running
    /\ \E i \in P :
        /\ life[i] = "shared"
        /\ life[3-i] # "active"
        /\ Change(i,"active")
ExitProcess ==
    /\ Running /\ \E i \in P : Holding(i) /\ Change(i,"gone")

\* Begin at the revision recheck after task drain. Probe, read and
\* verify are separate observations. The sidecar can outlive its owner.
BeginStop ==
    /\ stop = "idle"
    /\ (role = "supervisor" \/ (\A i \in Owners(1) : life[i] = "active"))
    /\ Advance("probe")
ProbeOwner == stop = "probe" /\ Advance(IF Owners(1) = {} THEN "return" ELSE "read")
ReadMarker ==
    /\ stop = "read" /\ expected' = marker[1]
    /\ stop' = IF marker[1] = 0 THEN "refused" ELSE "verify"
    /\ UNCHANGED <<role,secondRoot,secondPid,life,marker,pin,hit,unknown>>
VerifyOwner ==
    /\ stop = "verify"
    /\ Advance(IF expected \in Owners(1) THEN "pin" ELSE "refused")
Unreadable ==
    /\ stop \in {"probe","read","verify","pin","compare","wait"}
    /\ unknown' = TRUE /\ stop' = "refused"
    /\ UNCHANGED <<role,secondRoot,secondPid,life,marker,expected,pin,hit>>

\* Pin the instance currently behind the verified PID. Gone is allowed
\* to proceed to gate verification. A different generation is refused.
PinProcess ==
    /\ stop = "pin"
    /\ LET current == {i \in P : Holding(i) /\ Pid(i) = Pid(expected)}
       IN /\ pin' = IF current = {} THEN 0 ELSE CHOOSE i \in current : TRUE
          /\ stop' = IF pin' = 0 THEN "wait" ELSE "compare"
    /\ UNCHANGED <<role,secondRoot,secondPid,life,marker,expected,hit,unknown>>
CompareIdentity ==
    /\ stop = "compare"
    /\ Advance(IF pin # expected THEN "refused" ELSE IF Holding(pin) THEN "signal" ELSE "wait")
Signal ==
    /\ stop = "signal" /\ hit' = IF Holding(pin) THEN pin ELSE 0
    /\ stop' = "wait"
    /\ UNCHANGED <<role,secondRoot,secondPid,life,marker,expected,pin,unknown>>
ObserveRelease ==
    /\ stop = "wait" /\ Advance(IF Owners(1) = {} THEN "return" ELSE "refused")
ReportStop == stop = "return" /\ Advance("success")
Done == stop \in End /\ UNCHANGED vars

Next == TakeOwner
     \/ PublishMarker
     \/ ShareEndpoint
     \/ TakeSource
     \/ ExitProcess
     \/ BeginStop
     \/ ProbeOwner
     \/ ReadMarker
     \/ VerifyOwner
     \/ Unreadable
     \/ PinProcess
     \/ CompareIdentity
     \/ Signal
     \/ ObserveRelease
     \/ ReportStop
     \/ Done

Spec == Init /\ [][Next]_vars
============================================================
