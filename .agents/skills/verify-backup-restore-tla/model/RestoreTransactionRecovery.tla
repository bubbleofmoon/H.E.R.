-------------------- MODULE RestoreTransactionRecovery --------------------
(*
 * Sync commit: 623923d6
 * her/src/restore.rs. One execute_with and up to two coordinator losses.
 * d is persistent, run tracks the owners, audit holds specification history.
 * Only pc and the direction of the next write are reconstructed on recovery.
 *)
EXTENDS Naturals

VARIABLES pc, plan, d, run, audit, undo, crashes
vars == <<pc, plan, d, run, audit, undo, crashes>>

Terminal == {"Committed", "RolledBack"}
Phases == Terminal \cup {"none", "Forward", "Verifying", "Rollback"}
Scope == {"memory", "full"}
Full == plan.scope = "full"
Target == IF undo THEN 0 ELSE 1
Steps == {"queue", "open", "confirm", "stop", "owners", "gates", "writers",
          "snapshot", "verify", "endpoint", "stage", "check", "intent",
          "rollback", "generation", "grants", "sidecar", "inventory",
          "conversation", "memory", "remove", "token", "config", "ledger",
          "release", "verifying", "resume", "restart", "health", "pin",
          "commit", "rolled", "outcome", "unlink", "clean", "migrate",
          "recover", "retry", "only", "artifacts", "failed", "renew",
          "refuse", "end", "blocked", "migrateOnly"}

Init ==
    /\ plan \in [scope : Scope, change : {"same", "archive", "scope", "paths", "endpoint"}]
    /\ pc = IF plan.change = "scope" THEN "open" ELSE "queue"
    /\ (plan.scope = "full" \/ plan.change # "endpoint")
    /\ d = [phase |-> "none", outcome |-> "none", parts |-> 0,
            config |-> 0, token |-> 0, conversation |-> 0, memory |-> 0,
            extra |-> FALSE, saved |-> FALSE, desired |-> "running", generation |-> FALSE]
    /\ \E b \in BOOLEAN : run = [up |-> b, owed |-> FALSE]
    /\ audit = [accepted |-> FALSE, verified |-> FALSE, removed |-> FALSE,
                unsafe |-> FALSE, committed |-> FALSE, reversed |-> FALSE,
                failedHealth |-> FALSE, complete |-> TRUE]
    /\ undo = FALSE
    /\ crashes = 0

\* Scope mismatch uses direct CLI. The queue accepted at 2031-35. The worker opens anew
\* after the queue gate is dropped (2076). "change" is relative to that review.
Move(from, to) ==
    /\ pc = from /\ pc' = to
    /\ UNCHANGED <<plan, d, run, audit, undo, crashes>>

Queue == Move("queue", "open")
Reopen == Move("open", "confirm")
Confirm ==
    /\ pc = "confirm"
    /\ LET ok == plan.change \in {"same", "endpoint"}
       IN /\ pc' = IF ok THEN "stop" ELSE "end"
          /\ audit' = [audit EXCEPT !.accepted = ok]
    /\ UNCHANGED <<plan, d, run, undo, crashes>>

\* A first destination JSON publication after 1593, before quiescence.
\* The reviewed archive and the reviewed destination both lacked this path.
LateState ==
    /\ pc = "stop" /\ Full /\ ~undo /\ run.up /\ ~d.extra
    /\ d' = [d EXCEPT !.extra = TRUE]
    /\ UNCHANGED <<pc, plan, run, audit, undo, crashes>>

\* quiesce 741-766. The operation and restore locks surround the attempt.
StopDesired ==
    /\ pc = "stop" /\ pc' = "owners"
    /\ d' = [d EXCEPT !.desired = "stopped"]
    /\ UNCHANGED <<plan, run, audit, undo, crashes>>
StopOwners ==
    /\ pc = "owners" /\ pc' = "gates"
    /\ run' = [up |-> FALSE, owed |-> run.up \/ run.owed]
    /\ UNCHANGED <<plan, d, audit, undo, crashes>>
HoldOwners == Move("gates", "writers")
HoldWriters == Move("writers", IF undo THEN (IF Full THEN "rollback" ELSE "sidecar") ELSE "snapshot")

\* 1164,1169 and the endpoint reread under publication locks at 1222.
Snapshot == Move("snapshot", "verify")
VerifyRollback ==
    /\ pc = "verify" /\ pc' = IF Full THEN "endpoint" ELSE "sidecar"
    /\ audit' = [audit EXCEPT !.verified = TRUE]
    /\ UNCHANGED <<plan, d, run, undo, crashes>>
Refusal == Move("verify", "refuse")
Endpoint == Move("endpoint", IF plan.change = "endpoint" THEN "refuse" ELSE "stage")

\* One protected write per step, in the order 1002-1011. The fifth is the ZIP.
StagePart ==
    /\ pc = "stage" /\ d.parts < 5
    /\ d' = [d EXCEPT !.parts = @ + 1, !.saved = IF d.parts = 4 THEN d.extra ELSE @]
    /\ pc' = IF d.parts = 4 THEN "check" ELSE "stage"
    /\ UNCHANGED <<plan, run, audit, undo, crashes>>
CheckConfig == Move("check", "intent")
PhaseWrite(from, phase, to) ==
    /\ pc = from /\ pc' = to
    /\ d' = [d EXCEPT !.phase = phase]
    /\ audit' = [audit EXCEPT !.committed = @ \/ phase = "Committed",
                              !.reversed = @ \/ phase = "Rollback"]
    /\ UNCHANGED <<plan, run, undo, crashes>>
PublishIntent == PhaseWrite("intent", "Forward", "generation")
PublishRollback == PhaseWrite("rollback", "Rollback", "generation")

\* 1242 is already a destructive change. Check the evidence at the write,
\* not after terminal cleanup has legitimately discarded the files.
Ready == audit.verified /\ d.parts = 5 /\ d.phase = (IF undo THEN "Rollback" ELSE "Forward")
Generation ==
    /\ pc = "generation" /\ pc' = "grants"
    /\ d' = [d EXCEPT !.generation = TRUE]
    /\ audit' = [audit EXCEPT !.unsafe = @ \/ ~Ready, !.complete = FALSE]
    /\ UNCHANGED <<plan, run, undo, crashes>>
DropGrants == Move("grants", "sidecar")
RemoveSidecar == Move("sidecar", "inventory")
Inventory == Move("inventory", IF Full THEN "conversation" ELSE "memory")

\* 1364-1423. BTreeMap order, then current-only deletions, then 1249-50.
Conversation ==
    /\ pc = "conversation" /\ pc' = "memory"
    /\ d' = [d EXCEPT !.conversation = Target]
    /\ UNCHANGED <<plan, run, audit, undo, crashes>>
Memory ==
    /\ pc = "memory"
    /\ pc' = IF ~Full THEN "release" ELSE IF d.extra /\ ~undo THEN "remove" ELSE "token"
    /\ d' = [d EXCEPT !.memory = Target]
    /\ UNCHANGED <<plan, run, audit, undo, crashes>>
RemoveExtra ==
    /\ pc = "remove" /\ pc' = "token"
    /\ d' = [d EXCEPT !.extra = FALSE]
    /\ audit' = [audit EXCEPT !.removed = TRUE]
    /\ UNCHANGED <<plan, run, undo, crashes>>
RestoreExtra ==
    /\ pc = "token" /\ undo /\ d.saved /\ ~d.extra
    /\ d' = [d EXCEPT !.extra = TRUE]
    /\ UNCHANGED <<pc, plan, run, audit, undo, crashes>>
Token ==
    /\ pc = "token" /\ pc' = "config"
    /\ (~undo \/ ~d.saved \/ d.extra)
    /\ d' = [d EXCEPT !.token = Target]
    /\ UNCHANGED <<plan, run, audit, undo, crashes>>
Config ==
    /\ pc = "config" /\ pc' = "ledger"
    /\ d' = [d EXCEPT !.config = Target]
    /\ UNCHANGED <<plan, run, audit, undo, crashes>>
Ledger == Move("ledger", "release")
ReleaseStopped ==
    /\ pc = "release"
    /\ pc' = IF Full THEN (IF undo THEN "rolled" ELSE "verifying") ELSE "resume"
    /\ audit' = [audit EXCEPT !.complete = TRUE]
    /\ UNCHANGED <<plan, d, run, undo, crashes>>
Verifying == PhaseWrite("verifying", "Verifying", "resume")

\* 1651-55, 1673, 1717-19, 1850-51 and 1866-67. A desired-state
\* write and a request to RealControl are separate observations.
Resume ==
    /\ pc \in {"resume", "refuse"}
    /\ pc' = IF pc = "refuse" THEN "renew" ELSE "restart"
    /\ d' = [d EXCEPT !.desired = "running"]
    /\ UNCHANGED <<plan, run, audit, undo, crashes>>
Restart ==
    /\ pc \in {"restart", "renew"}
    /\ pc' = IF pc = "renew" THEN "end" ELSE IF undo
             THEN (IF crashes = 0 THEN "pin" ELSE "end") ELSE "health"
    /\ run' = [up |-> TRUE, owed |-> FALSE]
    /\ UNCHANGED <<plan, d, audit, undo, crashes>>
Healthy == Move("health", "pin")
Unhealthy ==
    /\ pc = "health" /\ pc' = "failed"
    /\ audit' = [audit EXCEPT !.failedHealth = TRUE]
    /\ UNCHANGED <<plan, d, run, undo, crashes>>
Pin == Move("pin", IF undo \/ ~Full THEN "end" ELSE "commit")

\* finish_recovery 953-965. The configuration gate serializes this code,
\* but each protected file operation is a separate crash boundary.
Commit == PhaseWrite("commit", "Committed", "outcome")
RolledBack == PhaseWrite("rolled", "RolledBack", "outcome")
RetryTerminal == PhaseWrite("retry", d.phase, "outcome")
SaveOutcome ==
    /\ pc = "outcome" /\ pc' = "unlink"
    /\ d' = [d EXCEPT !.outcome = d.phase]
    /\ UNCHANGED <<plan, run, audit, undo, crashes>>
UnlinkIntent ==
    /\ pc = "unlink" /\ pc' = "clean"
    /\ d' = [d EXCEPT !.phase = "none"]
    /\ UNCHANGED <<plan, run, audit, undo, crashes>>
\* After unlink, parts counts remaining files in deletion order (940-948).
CleanPart ==
    /\ pc \in {"clean", "only"} /\ d.parts > 0
    /\ d' = [d EXCEPT !.parts = @ - 1, !.saved = IF d.parts = 3 THEN FALSE ELSE @]
    /\ UNCHANGED <<pc, plan, run, audit, undo, crashes>>
CleanOutcome ==
    /\ pc \in {"clean", "only"} /\ d.parts = 0
    /\ pc' = IF pc = "only" THEN "migrateOnly" ELSE "migrate"
    /\ d' = [d EXCEPT !.outcome = "none"]
    /\ UNCHANGED <<plan, run, audit, undo, crashes>>
CleanupError == Move("clean", "migrate")
Migrate == Move("migrate", IF undo THEN "resume" ELSE "end")
MigrateOnly == Move("migrateOnly", "end")

\* Step::Failed (1683-1715). Even a failed outcome write must consult
\* the terminal intent before trying rollback. A failed rollback stops.
WriteError ==
    /\ pc \in {"memory", "config", "outcome", "unlink"}
    /\ pc' = IF undo \/ crashes > 0 THEN "blocked" ELSE "failed"
    /\ UNCHANGED <<plan, d, run, audit, undo, crashes>>
InspectFailure ==
    /\ pc = "failed"
    /\ pc' = IF ~Full THEN "stop" ELSE IF d.phase \in Terminal \/ d.phase = "none"
             THEN "blocked" ELSE "artifacts"
    /\ undo' = ~Full
    /\ UNCHANGED <<plan, d, run, audit, crashes>>
ReadArtifacts ==
    /\ pc = "artifacts" /\ d.parts = 5
    /\ pc' = "stop" /\ undo' = TRUE
    /\ UNCHANGED <<plan, d, run, audit, crashes>>
InvalidArtifacts == Move("artifacts", "blocked")

\* Process loss drops all gates and the stack. No recovery action knows
\* the ghost obligation. recover_with reads intent first at 1836.
Crash ==
    /\ pc \notin {"queue", "open", "confirm", "recover", "end", "blocked"}
    /\ crashes < 2
    /\ crashes' = crashes + 1 /\ pc' = "recover" /\ undo' = FALSE
    /\ UNCHANGED <<plan, d, run, audit>>
Recover ==
    /\ pc = "recover"
    /\ pc' = IF d.phase = "none"
             THEN (IF d.outcome \in Terminal THEN "only" ELSE "blocked")
             ELSE IF d.phase \in Terminal THEN "retry" ELSE "artifacts"
    /\ undo' = (d.phase = "RolledBack")
    /\ UNCHANGED <<plan, d, run, audit, crashes>>

Done == pc \in {"end", "blocked"} /\ UNCHANGED vars
Next ==
    \/ Queue
    \/ Reopen
    \/ Confirm
    \/ LateState
    \/ StopDesired
    \/ StopOwners
    \/ HoldOwners
    \/ HoldWriters
    \/ Snapshot
    \/ VerifyRollback
    \/ Refusal
    \/ Endpoint
    \/ StagePart
    \/ CheckConfig
    \/ PublishIntent
    \/ PublishRollback
    \/ Generation
    \/ DropGrants
    \/ RemoveSidecar
    \/ Inventory
    \/ Conversation
    \/ Memory
    \/ RemoveExtra
    \/ RestoreExtra
    \/ Token
    \/ Config
    \/ Ledger
    \/ ReleaseStopped
    \/ Verifying
    \/ Resume
    \/ Restart
    \/ Healthy
    \/ Unhealthy
    \/ Pin
    \/ Commit
    \/ RolledBack
    \/ RetryTerminal
    \/ SaveOutcome
    \/ UnlinkIntent
    \/ CleanPart
    \/ CleanOutcome
    \/ CleanupError
    \/ Migrate
    \/ MigrateOnly
    \/ WriteError
    \/ InspectFailure
    \/ ReadArtifacts
    \/ InvalidArtifacts
    \/ Crash
    \/ Recover
    \/ Done
Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ pc \in Steps
    /\ plan \in [scope : Scope, change : {"same", "archive", "scope", "paths", "endpoint"}]
    /\ d \in [phase : Phases, outcome : Terminal \cup {"none"}, parts : 0..5,
              config : 0..1, token : 0..1, conversation : 0..1, memory : 0..1,
              extra : BOOLEAN, saved : BOOLEAN, desired : {"running", "stopped"}, generation : BOOLEAN]
    /\ run \in [up : BOOLEAN, owed : BOOLEAN]
    /\ audit \in [accepted : BOOLEAN, verified : BOOLEAN, removed : BOOLEAN,
                  unsafe : BOOLEAN, committed : BOOLEAN, reversed : BOOLEAN,
                  failedHealth : BOOLEAN, complete : BOOLEAN]
    /\ undo \in BOOLEAN /\ crashes \in 0..2

ConfirmationBindsPlan ==
    /\ audit.accepted => plan.change \notin {"archive", "scope", "paths"}
    /\ d.generation => audit.accepted /\ plan.change = "same"
    /\ ~audit.removed
RollbackBeforeMutation ==
    /\ ~audit.unsafe
    /\ (Full /\ ~audit.complete) =>
        (audit.verified /\ d.parts = 5 /\ d.phase \in {"Forward", "Verifying", "Rollback"})
NoMixedRuntime ==
    (run.up \/ (Full /\ d.phase = "none")) => audit.complete /\ (~Full \/
        (d.memory = d.conversation /\ d.config = d.token /\ d.token = d.memory))
TerminalOutcomeStable ==
    audit.committed => ~audit.reversed /\ d.phase \notin {"Rollback", "RolledBack"}
                        /\ pc # "artifacts" /\ d.outcome # "RolledBack"
RestartObligationPreserved ==
    run.owed => d.phase # "none" \/
        pc \notin {"recover", "blocked", "end", "only", "migrateOnly"}
ScopeIsolation ==
    ~Full => d.config = 0 /\ d.token = 0 /\ d.conversation = 0 /\ ~d.generation
             /\ d.phase = "none" /\ d.outcome = "none" /\ ~audit.removed
=============================================================================
