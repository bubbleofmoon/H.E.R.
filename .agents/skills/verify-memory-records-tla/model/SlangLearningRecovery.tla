---- MODULE SlangLearningRecovery ----
(* Sync commit: 99c66fd0
 * Slang learning and interrupted publication.
 *)
EXTENDS Naturals, Sequences, FiniteSets

\* One auto job and one manual job in either FIFO order. First window A,
\* second window A or B. A separate saturation case has 15 live predecessors.
Jobs == {"auto", "manual"}
Windows == {"A", "B"}
Phases == {"reserve", "ready", "inspect", "snapshot", "signature", "backoff", "decide",
           "ask", "repair", "bad", "empty", "refusal", "preview", "stage",
           "publish", "mark", "release", "finished"}
Decisions == {"none", "confirmed", "rejected", "deleted", "unrelated"}
VARIABLES phase, ahead, queue, offered, running, abandoned, allRuns, bypass, refusalRead,
          window, remaining, signatures, blocked, pending, recovery, hashChanged,
          decision, status, allStaged, allPublished, allConsumed, malformedConsumed

vars == <<phase, ahead, queue, offered, running, abandoned, allRuns, bypass, refusalRead,
          window, remaining, signatures, blocked, pending, recovery, hashChanged,
          decision, status, allStaged, allPublished, allConsumed, malformedConsumed>>
Tickets == <<ahead, queue, offered, running, abandoned, allRuns>>
Library == <<hashChanged, decision, status, allPublished>>
Disk == <<remaining, signatures, pending, allStaged, allConsumed, malformedConsumed>>
Batch == <<window, blocked, bypass, recovery, refusalRead>>

Init ==
    /\ phase = "reserve" /\ ahead \in {0, 15}
    /\ queue = <<>> /\ offered = {} /\ running = "none"
    /\ abandoned = {} /\ allRuns = <<>> /\ bypass = FALSE
    /\ refusalRead = "none"
    /\ window = "A" /\ remaining = Windows /\ signatures = {} /\ blocked = FALSE
    /\ pending = "none" /\ recovery = "idle" /\ hashChanged = FALSE
    /\ decision = "none" /\ status = "candidate"
    /\ allStaged = {} /\ allPublished = <<>> /\ allConsumed = {}
    /\ malformedConsumed = FALSE

TypeOK ==
    /\ phase \in Phases /\ ahead \in {0, 15}
    /\ queue \in Seq(Jobs) /\ offered \subseteq Jobs /\ running \in Jobs \cup {"none"}
    /\ abandoned \subseteq Jobs /\ allRuns \in Seq(Jobs) /\ bypass \in BOOLEAN
    /\ refusalRead \in {"none", "clear", "blocked", "error"}
    /\ window \in Windows /\ remaining \subseteq Windows /\ signatures \subseteq Windows
    /\ blocked \in BOOLEAN /\ pending \in Windows \cup {"none"}
    /\ recovery \in {"idle", "loaded", "checked", "complete"}
    /\ hashChanged \in BOOLEAN /\ decision \in Decisions
    /\ status \in {"candidate", "confirmed", "rejected", "deleted"}
    /\ allStaged \subseteq Windows /\ allPublished \in Seq(Windows)
    /\ allConsumed \subseteq Windows /\ malformedConsumed \in BOOLEAN

Values(s) == {s[i] : i \in DOMAIN s}
ExclusiveWindowConsumption == Cardinality(Values(allPublished)) = Len(allPublished)
CompleteOutputRequired == ~malformedConsumed
PendingCommitRecoverable ==
    /\ allStaged \subseteq ({pending} \cup (Values(allPublished) \cap allConsumed))
    /\ Values(allPublished) \subseteq ({pending} \cup allConsumed)
ManualDecisionPreserved == decision \in {"confirmed", "rejected", "deleted"} => status = decision
QueueBounded == ahead + Len(queue) <= 16 /\ ~bypass
NoAbandonedJobReplay ==
    /\ Cardinality(Values(allRuns)) = Len(allRuns)
    /\ running \notin abandoned

\* Both offers occur before either new worker acquires the active lock.
Reserve ==
    /\ phase = "reserve"
    /\ \E j \in Jobs \ offered :
        /\ offered' = offered \cup {j}
        /\ queue' = IF ahead + Len(queue) < 16 THEN Append(queue, j) ELSE queue
    /\ phase' = IF offered' # Jobs THEN "reserve" ELSE IF ahead = 15 THEN "finished" ELSE "ready"
    /\ UNCHANGED <<ahead, running, abandoned, allRuns, Batch, Disk, Library>>

\* job_gate prunes an unlocked head under the queue gate. At most one crash,
\* always with a surviving waiter. Marker loss does not erase run history.
StartJob ==
    /\ phase = "ready"
    /\ queue' = IF Head(queue) \in abandoned THEN Tail(queue) ELSE queue
    /\ running' = Head(queue')
    /\ allRuns' = Append(allRuns, running')
    /\ phase' = "inspect"
    /\ UNCHANGED <<ahead, offered, abandoned, Batch, Disk, Library>>

InspectPending ==
    /\ phase = "inspect"
    /\ recovery' = IF pending = "none" THEN "idle" ELSE "loaded"
    /\ phase' = "snapshot"
    /\ UNCHANGED <<Tickets, window, blocked, bypass, refusalRead, Disk, Library>>

Snapshot ==
    /\ phase = "snapshot" /\ pending = "none"
    /\ window' \in (IF Len(allRuns) = 1 THEN {"A"} ELSE Windows)
    /\ phase' = IF window' \in remaining THEN "signature" ELSE "release"
    /\ UNCHANGED <<Tickets, blocked, bypass, recovery, refusalRead, Disk, Library>>

CheckSignature ==
    /\ phase = "signature"
    /\ phase' = IF window \in signatures THEN "mark" ELSE "backoff"
    /\ UNCHANGED <<Tickets, Batch, Disk, Library>>

\* Only auto checks the refusal file. A failed read gives the empty map.
CheckBackoff ==
    /\ phase = "backoff"
    /\ refusalRead' \in (IF running = "manual" THEN {"none"}
                         ELSE IF blocked /\ window = "A" THEN {"blocked", "error"}
                         ELSE {"clear"})
    /\ phase' = "decide"
    /\ UNCHANGED <<Tickets, window, blocked, bypass, recovery, Disk, Library>>

DecideBackoff ==
    /\ phase = "decide"
    /\ phase' = IF refusalRead = "blocked" THEN "release" ELSE "ask"
    /\ bypass' = (bypass \/ (running = "auto" /\ blocked /\ window = "A" /\ phase' = "ask"))
    /\ UNCHANGED <<Tickets, window, blocked, recovery, refusalRead, Disk, Library>>

ModelReply ==
    /\ phase = "ask"
    /\ phase' \in (IF Len(allRuns) = 1 THEN {"preview", "repair", "empty", "refusal"}
                   ELSE {"preview", "empty"})
    /\ UNCHANGED <<Tickets, Batch, Disk, Library>>

RepairReply ==
    /\ phase = "repair"
    /\ phase' \in {"bad", "preview", "release", "refusal"}
    /\ UNCHANGED <<Tickets, Batch, Disk, Library>>

RecordRefusal ==
    /\ phase = "refusal" /\ blocked' = TRUE /\ phase' = "release"
    /\ UNCHANGED <<Tickets, window, bypass, recovery, refusalRead, Disk, Library>>

\* Two hash classes relative to the last preview. Assume every save changes bytes.
Preview ==
    /\ phase = "preview"
    /\ hashChanged' = FALSE /\ phase' = "stage"
    /\ UNCHANGED <<Tickets, Batch, Disk, decision, status, allPublished>>

Stage ==
    /\ phase = "stage"
    /\ pending' = window /\ allStaged' = allStaged \cup {window}
    /\ phase' = "publish"
    /\ UNCHANGED <<Tickets, Batch, Library, remaining, signatures, allConsumed, malformedConsumed>>

ConsoleEdit ==
    /\ Len(allRuns) = 1 /\ decision = "none" /\ phase \in {"stage", "publish", "mark"}
    /\ decision' \in Decisions \ {"none"}
    /\ status' = IF decision' = "unrelated" THEN status ELSE decision'
    /\ hashChanged' = TRUE
    /\ UNCHANGED <<phase, Tickets, Batch, Disk, allPublished>>

\* maybe_trigger_with_runtime can read the staged batch outside job_gate.
TriggerRead ==
    /\ Len(allRuns) = 1 /\ phase \in {"publish", "mark"} /\ recovery = "idle"
    /\ pending # "none" /\ recovery' = "loaded"
    /\ UNCHANGED <<phase, Tickets, window, blocked, bypass, refusalRead, Disk, Library>>

SaveEntry(w) ==
    /\ allPublished' = Append(allPublished, w)
    /\ hashChanged' = TRUE
    /\ status' = IF w = "A" /\ status = "deleted" THEN "candidate" ELSE status
    /\ UNCHANGED decision

\* Store lock only. A mismatch returns Ok(false), still followed by consumption.
ReconcileStore ==
    /\ recovery = "loaded"
    /\ recovery' = "checked"
    /\ IF hashChanged THEN UNCHANGED Library ELSE SaveEntry(pending)
    /\ UNCHANGED <<phase, Tickets, window, blocked, bypass, refusalRead, Disk>>

Publish ==
    /\ phase = "publish"
    /\ SaveEntry(window) /\ phase' = "mark"
    /\ UNCHANGED <<Tickets, Batch, Disk>>

\* One windows file replacement. A full history survives signature retention.
Consume(w) ==
    /\ remaining' = remaining \ {w}
    /\ signatures' = signatures \cup {w}
    /\ allConsumed' = allConsumed \cup {w}
    /\ pending' = IF pending = w THEN "none" ELSE pending
    /\ UNCHANGED allStaged

ReconcileWindows ==
    /\ recovery = "checked"
    /\ Consume(pending) /\ recovery' = "complete"
    /\ UNCHANGED <<phase, Tickets, window, blocked, bypass, refusalRead, Library, malformedConsumed>>

MarkConsumed ==
    /\ phase \in {"mark", "empty", "bad"} /\ recovery \in {"idle", "complete"}
    /\ Consume(window)
    /\ malformedConsumed' = (malformedConsumed \/ phase = "bad")
    /\ phase' = "release"
    /\ UNCHANGED <<Tickets, Batch, Library>>

Crash ==
    /\ Len(allRuns) = 1 /\ phase \in {"publish", "mark"} /\ recovery = "idle"
    /\ abandoned' = abandoned \cup {running} /\ running' = "none"
    /\ phase' = "ready"
    /\ UNCHANGED <<ahead, queue, offered, allRuns, Batch, Library, Disk>>

ReleaseJob ==
    /\ phase = "release"
    /\ queue' = Tail(queue) /\ running' = "none"
    /\ phase' = IF queue' = <<>> THEN "finished" ELSE "ready"
    /\ UNCHANGED <<ahead, offered, abandoned, allRuns, Batch, Library, Disk>>

Done == phase = "finished" /\ UNCHANGED vars

Next == Reserve
     \/ StartJob
     \/ InspectPending
     \/ Snapshot
     \/ CheckSignature
     \/ CheckBackoff
     \/ DecideBackoff
     \/ ModelReply
     \/ RepairReply
     \/ RecordRefusal
     \/ Preview
     \/ Stage
     \/ ConsoleEdit
     \/ TriggerRead
     \/ ReconcileStore
     \/ Publish
     \/ ReconcileWindows
     \/ MarkConsumed
     \/ Crash
     \/ ReleaseJob
     \/ Done

Spec == Init /\ [][Next]_vars
====
