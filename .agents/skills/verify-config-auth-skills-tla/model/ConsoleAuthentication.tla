---------------- MODULE ConsoleAuthentication ----------------
(*
 * Sync commit: 623923d6
 * console_auth.rs 963-1242. console_auth/storage.rs 127-157, 597-707, 786-1060.
 *)
EXTENDS Naturals

VARIABLES phase, scenario, context, password, setups, sessions, challenge, failures, deadline, due, clock, restored, stale, used, withdrawn, restart, other
vars == <<phase, scenario, context, password, setups, sessions, challenge, failures, deadline, due, clock, restored, stale, used, withdrawn, restart, other>>

\* Session 1 is the old proof. Session 2 is always a fresh ID.
\* Clock values are minutes. 20 is the starting wall clock, 1 a large reversal.
Contexts == {"valid","host","origin","site","mime","agent"}
Init ==
    /\ scenario \in {"setup","login","delay","local"}
    /\ context \in (IF scenario = "local" THEN {"valid","site","peer","required"} ELSE Contexts)
    /\ phase = "start"
    /\ password = IF scenario = "setup" THEN 0 ELSE 1
    /\ setups = 0 /\ sessions = IF scenario \in {"login","delay"} THEN {1} ELSE {}
    /\ challenge = 0 /\ failures \in (CASE scenario = "login" -> {3,4}
                                      [] scenario = "local" -> {5}
                                      [] OTHER -> {0})
    /\ deadline = IF failures = 5 THEN 21 ELSE 0
    /\ due = (failures = 5) /\ clock = 20
    /\ restored = FALSE /\ stale = FALSE /\ used = FALSE
    /\ withdrawn = FALSE /\ restart = FALSE /\ other = FALSE

Boundary ==
    /\ phase = "start"
    /\ phase' = IF context = "valid" THEN scenario ELSE "denied"
    /\ UNCHANGED <<scenario, context, password, setups, sessions, challenge, failures, deadline, due, clock, restored, stale, used, withdrawn, restart, other>>

\* Both requests passed preliminary proof. Recheck under the credential and config gates.
Install ==
    /\ phase = "setup" /\ password = 0
    /\ password' \in {1,2} /\ sessions' = {password'}
    /\ setups' = setups + 1 /\ phase' = "second"
    /\ UNCHANGED <<scenario, context, challenge, failures, deadline, due, clock, restored, stale, used, withdrawn, restart, other>>

SecondSetup ==
    /\ phase = "second"
    /\ setups' = IF password = 0 THEN setups + 1 ELSE setups
    /\ phase' = "denied"
    /\ UNCHANGED <<scenario, context, password, sessions, challenge, failures, deadline, due, clock, restored, stale, used, withdrawn, restart, other>>

LoadChallenge ==
    /\ phase = "login"
    /\ challenge' = IF clock >= deadline THEN password ELSE 0
    /\ phase' = IF challenge' = 0 THEN "denied" ELSE "verify"
    /\ UNCHANGED <<scenario, context, password, setups, sessions, failures, deadline, due, clock, restored, stale, used, withdrawn, restart, other>>

\* A second wrong proof was also prepared outside the gates.
OtherFailure ==
    /\ phase \in {"login","verify"} /\ ~other /\ password = 1
    /\ other' = TRUE /\ failures' = failures + 1
    /\ due' = (failures = 4)
    /\ deadline' = IF failures' = 5 THEN clock + 1 ELSE 0
    /\ UNCHANGED <<phase, scenario, context, password, setups, sessions, challenge, clock, restored, stale, used, withdrawn, restart>>

\* One representative successful browser password change, already verified.
Change ==
    /\ phase \in {"verify","held"} /\ password = 1 /\ 1 \in sessions
    /\ ~due /\ ~withdrawn /\ ~restored /\ clock = 20
    /\ password' = 2 /\ sessions' = {2}
    /\ withdrawn' = TRUE /\ failures' = 0 /\ deadline' = 0
    /\ UNCHANGED <<phase, scenario, context, setups, challenge, due, clock, restored, stale, used, restart, other>>

CompleteLogin ==
    /\ phase = "verify"
    /\ challenge = password /\ clock >= deadline
    /\ sessions' = sessions \cup {2}
    /\ stale' = (challenge # password)
    /\ failures' = 0 /\ deadline' = 0
    /\ phase' = "success"
    /\ UNCHANGED <<scenario, context, password, setups, challenge, due, clock, restored, used, withdrawn, restart, other>>

WrongPassword ==
    /\ phase = "verify" /\ ~due /\ password = 1
    /\ failures' = failures + 1 /\ due' = (failures = 4)
    /\ deadline' = IF failures' = 5 THEN clock + 1 ELSE 0
    /\ phase' = IF due' THEN "wait" ELSE "denied"
    /\ UNCHANGED <<scenario, context, password, setups, sessions, challenge, clock, restored, stale, used, withdrawn, restart, other>>

RefuseLogin ==
    /\ phase = "verify" /\ (challenge # password \/ clock < deadline)
    /\ phase' = IF due THEN "wait" ELSE "denied"
    /\ UNCHANGED <<scenario, context, password, setups, sessions, challenge, failures, deadline, due, clock, restored, stale, used, withdrawn, restart, other>>

\* Restart drops volatile work, retaining the SQL counter and deadline.
Restart ==
    /\ phase = "wait" /\ ~restart
    /\ restart' = TRUE /\ challenge' = 0
    /\ UNCHANGED <<phase, scenario, context, password, setups, sessions, failures, deadline, due, clock, restored, stale, used, withdrawn, other>>

Reverse ==
    /\ phase = "wait" /\ clock = 20
    /\ clock' = 1
    /\ UNCHANGED <<phase, scenario, context, password, setups, sessions, challenge, failures, deadline, due, restored, stale, used, withdrawn, restart, other>>

Clamp ==
    /\ phase = "wait" /\ deadline > clock + 15
    /\ deadline' = clock + 15
    /\ UNCHANGED <<phase, scenario, context, password, setups, sessions, challenge, failures, due, clock, restored, stale, used, withdrawn, restart, other>>

Retry ==
    /\ phase = "wait" /\ deadline <= clock + 15
    /\ phase' = IF clock < deadline THEN "denied" ELSE "login"
    /\ UNCHANGED <<scenario, context, password, setups, sessions, challenge, failures, deadline, due, clock, restored, stale, used, withdrawn, restart, other>>

\* issue_browser_session resets both throttle fields even without password work.
AutoSignIn ==
    /\ phase = "local"
    /\ failures' = 0 /\ deadline' = 0 /\ sessions' = {2}
    /\ phase' = "success"
    /\ UNCHANGED <<scenario, context, password, setups, challenge, due, clock, restored, stale, used, withdrawn, restart, other>>

Admit ==
    /\ phase = "delay" /\ 1 \in sessions
    /\ phase' = "held"
    /\ UNCHANGED <<scenario, context, password, setups, sessions, challenge, failures, deadline, due, clock, restored, stale, used, withdrawn, restart, other>>

Revoke ==
    /\ phase = "held" /\ 1 \in sessions /\ ~restored /\ clock = 20
    /\ sessions' = sessions \ {1} /\ withdrawn' = TRUE
    /\ UNCHANGED <<phase, scenario, context, password, setups, challenge, failures, deadline, due, clock, restored, stale, used, restart, other>>

Restore ==
    /\ phase = "held" /\ ~restored
    /\ restored' = TRUE /\ withdrawn' = TRUE
    /\ UNCHANGED <<phase, scenario, context, password, setups, sessions, challenge, failures, deadline, due, clock, stale, used, restart, other>>

ClockChange ==
    /\ phase = "held" /\ clock = 20
    /\ clock' \in {1,10100} /\ withdrawn' = TRUE
    /\ UNCHANGED <<phase, scenario, context, password, setups, sessions, challenge, failures, deadline, due, restored, stale, used, restart, other>>

Recheck ==
    /\ phase = "held"
    /\ used' = (1 \in sessions /\ clock = 20 /\ ~restored /\ password = 1)
    /\ sessions' = IF clock = 1 THEN {} ELSE
                   IF clock = 10100 /\ ~restored /\ password = 1 THEN sessions \ {1} ELSE sessions
    /\ phase' = IF used' THEN "success" ELSE "denied"
    /\ UNCHANGED <<scenario, context, password, setups, challenge, failures, deadline, due, clock, restored, stale, withdrawn, restart, other>>

Done == phase \in {"success","denied"} /\ UNCHANGED vars

TypeOK ==
    /\ scenario \in {"setup","login","delay","local"}
    /\ context \in Contexts \cup {"peer","required"}
    /\ phase \in {"start","setup","second","login","verify","wait","delay","local","held","success","denied"}
    /\ password \in 0..2 /\ setups \in 0..2 /\ challenge \in 0..2
    /\ sessions \subseteq {1,2} /\ clock \in {1,20,10100}
    /\ failures \in 0..5 /\ deadline \in {0,16,21}
    /\ due \in BOOLEAN /\ stale \in BOOLEAN /\ used \in BOOLEAN
    /\ withdrawn \in BOOLEAN /\ restored \in BOOLEAN /\ restart \in BOOLEAN /\ other \in BOOLEAN

SingleInitialAdministrator == setups <= 1
CurrentChallengeOnly == ~stale
ThrottlePersists == due => (failures >= 5 /\ deadline > clock)
RevocationDominates == used => ~withdrawn
PasswordAndSessionAtomicity ==
    (scenario # "setup" /\ password = 2) => (1 \notin sessions /\ (clock # 20 \/ 2 \in sessions))
BrowserBoundary == phase \notin {"start","denied"} => context = "valid"

Next ==
    \/ Boundary
    \/ Install
    \/ SecondSetup
    \/ LoadChallenge
    \/ OtherFailure
    \/ Change
    \/ CompleteLogin
    \/ WrongPassword
    \/ RefuseLogin
    \/ Restart
    \/ Reverse
    \/ Clamp
    \/ Retry
    \/ AutoSignIn
    \/ Admit
    \/ Revoke
    \/ Restore
    \/ ClockChange
    \/ Recheck
    \/ Done

Spec == Init /\ [][Next]_vars
====
