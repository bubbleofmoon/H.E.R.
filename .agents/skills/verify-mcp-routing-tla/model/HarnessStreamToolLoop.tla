---------------- MODULE HarnessStreamToolLoop ----------------
(*
 * Sync commit: 6e2795e2
 * HER stream verification and durable tool ordering
 *)
EXTENDS Naturals, FiniteSets

VARIABLES phase, protocol, menu, attempt, fragments, frame, verified, receipt,
          assistant, slot, prepared, starts, effects, results, writes, outcome,
          uncertain, cancelled
context == <<protocol, menu>>
stream == <<attempt, fragments, frame, verified, receipt>>
batch == <<assistant, slot, prepared>>
ledger == <<starts, effects, results, writes, uncertain>>
vars == <<phase, context, stream, batch, ledger, outcome, cancelled>>

\* Each pair of slots has a distinct attempt owner, even for reused provider ids.
Identity(a,i) == 2 * a + i
Run == Identity(attempt,slot)
Batch == {Identity(attempt,1),Identity(attempt,2)}
Phases == {"job","reserve","read","finish","receipt","check","retry","commit",
           "prepare","start","worker","settle","resume","continue","end"}
Frames == {"partial","drop","mismatch","complete","duplicate","badJson"}

Init ==
    /\ protocol \in {"chat","responses"} /\ menu \in {"offered","empty","job"}
    /\ phase = (IF menu = "job" THEN "job" ELSE "reserve")
    /\ attempt = 0 /\ fragments = 0 /\ frame = "partial" /\ verified = FALSE
    /\ receipt = 0 /\ assistant = {} /\ slot = 1 /\ prepared = FALSE
    /\ starts = {} /\ effects = {} /\ results = {} /\ writes = 0
    /\ outcome = "none" /\ uncertain = FALSE /\ cancelled = FALSE

TypeOK ==
    /\ phase \in Phases /\ protocol \in {"chat","responses"}
    /\ menu \in {"offered","empty","job"} /\ attempt \in 0..2
    /\ fragments \in 0..3 /\ frame \in Frames /\ verified \in BOOLEAN
    /\ receipt \in 0..2 /\ assistant \subseteq 3..6 /\ slot \in 1..2
    /\ prepared \in BOOLEAN /\ starts \subseteq 3..6 /\ effects \subseteq 3..6
    /\ results \subseteq 3..6 /\ writes \in 0..2 /\ uncertain \in BOOLEAN
    /\ outcome \in {"none","ok","refused","unknown"} /\ cancelled \in BOOLEAN

CompleteFrameBeforeDispatch ==
    /\ (effects # {} => verified /\ fragments = 3 /\ frame \in {"complete","badJson"})
    /\ (frame = "badJson" => Identity(attempt,1) \notin effects)
AssistantBeforeTools == (starts # {} \/ effects # {}) => receipt = attempt /\ assistant = Batch
DurableIntentBeforeEffect == effects \subseteq starts
ResultPairsExactlyOnce ==
    /\ results \subseteq (starts \cap assistant)
    /\ writes = Cardinality(results)
    /\ (writes = 1 => results = {Identity(attempt,1)})
    /\ (writes = 2 => results = Batch)
UnresolvedEffectsBlockContinuation ==
    phase = "continue" => ~uncertain /\ effects \subseteq results /\ results = Batch
ToolFreeJobsStayToolFree == menu # "offered" => effects = {}

\* One-shot jobs have a separate nonstreaming validator and no tool loop.
RejectJobCalls ==
    /\ phase = "job" /\ phase' = "end"
    /\ UNCHANGED <<context, stream, batch, ledger, outcome, cancelled>>

Reserve ==
    /\ phase = "reserve" /\ phase' = "read" /\ attempt' = attempt + 1
    /\ fragments' = 0 /\ frame' = "partial" /\ verified' = FALSE
    /\ UNCHANGED <<context, receipt, batch, ledger, outcome, cancelled>>

\* Two proposals followed by a terminal frame, or a drop before it.
Observe ==
    /\ phase = "read" /\ fragments < 2
    /\ fragments' = fragments + 1
    /\ UNCHANGED <<phase, context, attempt, frame, verified, receipt, batch, ledger, outcome, cancelled>>

TerminalFrame ==
    /\ phase = "read" /\ fragments = 2 /\ phase' = "finish" /\ fragments' = 3
    /\ frame' \in {"complete","mismatch","duplicate","badJson"}
    /\ UNCHANGED <<context, attempt, verified, receipt, batch, ledger, outcome, cancelled>>

DropStream ==
    /\ phase = "read" /\ phase' = "receipt" /\ frame' = "drop"
    /\ UNCHANGED <<context, attempt, fragments, verified, receipt, batch, ledger, outcome, cancelled>>

\* Finish compares the SDK calls and stop reason with the original observations.
FinishFrames ==
    /\ phase = "finish" /\ phase' = "receipt"
    /\ verified' = (frame \in {"complete","duplicate"} \/ (protocol = "chat" /\ frame = "badJson"))
    /\ UNCHANGED <<context, attempt, fragments, frame, receipt, batch, ledger, outcome, cancelled>>

Receipt ==
    /\ phase = "receipt" /\ phase' = "check" /\ receipt' = attempt
    /\ UNCHANGED <<context, attempt, fragments, frame, verified, batch, ledger, outcome, cancelled>>

CheckBatch ==
    /\ phase = "check"
    /\ phase' = IF cancelled THEN "end"
                ELSE IF frame = "drop" /\ attempt = 1 THEN "retry"
                ELSE IF verified /\ frame # "duplicate" THEN "commit" ELSE "end"
    /\ UNCHANGED <<context, stream, batch, ledger, outcome, cancelled>>

FailAttempt ==
    /\ phase = "retry" /\ phase' = "reserve"
    /\ UNCHANGED <<context, stream, batch, ledger, outcome, cancelled>>

CommitAssistant ==
    /\ phase = "commit" /\ phase' = "prepare" /\ assistant' = Batch
    /\ UNCHANGED <<context, stream, slot, prepared, ledger, outcome, cancelled>>

Prepare ==
    /\ phase = "prepare"
    /\ prepared' = (menu = "offered" /\ ~(frame = "badJson" /\ slot = 1))
    /\ phase' = IF cancelled THEN "end" ELSE "start"
    /\ UNCHANGED <<context, stream, assistant, slot, ledger, outcome, cancelled>>

StartRun ==
    /\ phase = "start" /\ starts' = starts \cup {Run}
    /\ phase' = IF prepared THEN "worker" ELSE "settle"
    /\ outcome' = IF prepared THEN "none" ELSE "refused"
    /\ UNCHANGED <<context, stream, batch, effects, results, writes, uncertain, cancelled>>

Dispatch ==
    /\ phase = "worker" /\ phase' = "settle"
    /\ effects' = IF cancelled THEN effects ELSE effects \cup {Run}
    /\ outcome' \in (IF cancelled THEN {"refused"} ELSE {"ok","refused","unknown"})
    /\ UNCHANGED <<context, stream, batch, starts, results, writes, uncertain, cancelled>>

\* SELECT running by turn and run, update and append the message in one transaction.
Settle ==
    /\ phase = "settle" /\ Run \in (starts \ results)
    /\ results' = results \cup {Run} /\ writes' = writes + 1
    /\ uncertain' = (uncertain \/ outcome = "unknown") /\ phase' = "resume"
    /\ UNCHANGED <<context, stream, batch, starts, effects, outcome, cancelled>>

Resume ==
    /\ phase = "resume"
    /\ phase' = IF uncertain \/ cancelled THEN "end"
                ELSE IF slot = 1 THEN "prepare" ELSE "continue"
    /\ slot' = IF phase' = "prepare" THEN 2 ELSE slot
    /\ UNCHANGED <<context, stream, assistant, prepared, ledger, outcome, cancelled>>

NextModel ==
    /\ phase = "continue" /\ phase' = "end"
    /\ UNCHANGED <<context, stream, batch, ledger, outcome, cancelled>>

Cancel ==
    /\ phase \in {"read","check","start","worker","settle","resume"} /\ ~cancelled
    /\ cancelled' = TRUE
    /\ UNCHANGED <<phase, context, stream, batch, ledger, outcome>>

Interrupt ==
    /\ phase \in {"read","receipt","commit","prepare","worker","settle","resume"}
    /\ phase' = "end"
    /\ UNCHANGED <<context, stream, batch, ledger, outcome, cancelled>>

Done == phase = "end" /\ UNCHANGED vars

Next ==
    \/ RejectJobCalls
    \/ Reserve
    \/ Observe
    \/ TerminalFrame
    \/ DropStream
    \/ FinishFrames
    \/ Receipt
    \/ CheckBatch
    \/ FailAttempt
    \/ CommitAssistant
    \/ Prepare
    \/ StartRun
    \/ Dispatch
    \/ Settle
    \/ Resume
    \/ NextModel
    \/ Cancel
    \/ Interrupt
    \/ Done

Spec == Init /\ [][Next]_vars
======================================================
