--------------------- MODULE RestoreRetainedEvidence ---------------------
(*
 * Sync commit: 623923d6
 * her/src/restore.rs 1124-1329. The stopped writer gate hides intermediate
 * database files. Ledger repair and Boundary::merge commit separately.
 *)
EXTENDS Naturals, FiniteSets

VARIABLES pc, input, undo, stash, db, auth, ambiguity
vars == <<pc, input, undo, stash, db, auth, ambiguity>>

Keys == {1, 2}
Kinds == {"included", "excluded", "newClear", "memory", "noHistory"}
Cases == {"empty", "overlap", "conflict", "separate"}
Credentials == {"clean", "reset", "foreign"}
MemoryOnly == input.kind = "memory"
NoHistory == input.kind = "noHistory"
\* Receipt = <<attempt id, observed charge>>. Repeated identities can
\* disagree about measurement. Session 2 can have no Verbatim entry.
LiveRows ==
    CASE input.rows = "empty" -> {}
      [] input.rows = "separate" -> {<<2, 1>>}
      [] OTHER -> {<<1, 2>>, <<2, 1>>}
ArchiveRows ==
    IF NoHistory THEN {} ELSE
    CASE input.rows = "overlap" -> {<<1, 2>>}
      [] OTHER -> {<<1, 1>>}
ChargeIds(rows) == {r[1] : r \in rows}
LiveLedger == [turns |-> input.sessions, held |-> {1}, reports |-> {2}, nextSeq |-> 2]
EmptyLedger == [turns |-> {}, held |-> {}, reports |-> {}, nextSeq |-> 0]
Original ==
    [ledger |-> LiveLedger, rows |-> LiveRows, pending |-> {2}, candidate |-> {1},
     excluded |-> input.sessions, replies |-> {1}, through |-> 2, high |-> 2]
Archive ==
    [ledger |-> [EmptyLedger EXCEPT !.turns = {2}], rows |-> ArchiveRows,
     pending |-> Keys, candidate |-> Keys, excluded |-> {2}, replies |-> {2},
     through |-> 1, high |-> input.high]
Blank ==
    [ledger |-> EmptyLedger, rows |-> {}, pending |-> {}, candidate |-> {},
     excluded |-> {}, replies |-> {}, through |-> 0, high |-> 0]
MaxOf(a,b) == IF a > b THEN a ELSE b

Init ==
    /\ input \in [kind : Kinds, rows : Cases, sessions : SUBSET Keys,
                  high : {1, 3}, credential : Credentials]
    /\ (NoHistory => input.high = 1)
    /\ (MemoryOnly => input.rows = "empty" /\ input.high = 1 /\ input.credential = "clean")
    /\ pc = IF MemoryOnly THEN "fingerprints" ELSE "scrub"
    /\ undo = FALSE
    /\ stash = [ledger |-> EmptyLedger, rows |-> {}, high |-> 0, marks |-> {}]
    /\ db = Original
    /\ auth = [browser |-> TRUE, state |-> TRUE, endpoint |-> TRUE,
               installed |-> FALSE, retired |-> FALSE, session |-> FALSE, leak |-> FALSE]
    /\ ambiguity = {1}

Go(a,b) ==
    /\ pc = a /\ pc' = b
    /\ UNCHANGED <<input, undo, stash, db, auth, ambiguity>>

\* The archive predates destination password reset in the reset case.
\* scrub_auth_snapshot strips operational rows, not the password setting.
ScrubSnapshot ==
    /\ pc = "scrub" /\ input.credential # "foreign" /\ pc' = "inspect"
    /\ auth' = [auth EXCEPT !.browser = FALSE, !.state = FALSE]
    /\ UNCHANGED <<input, undo, stash, db, ambiguity>>
ForeignArchive ==
    /\ pc = "scrub" /\ input.credential = "foreign"
    /\ pc' = "inspect"
    /\ UNCHANGED <<input, undo, stash, db, auth, ambiguity>>
InspectAuth == Go("inspect", IF auth.browser \/ auth.state THEN "refused" ELSE "stage")
ScrubEndpoint ==
    /\ pc = "stage" /\ pc' = "snapshot"
    /\ auth' = [auth EXCEPT !.endpoint = FALSE]
    /\ UNCHANGED <<input, undo, stash, db, ambiguity>>

\* 1126-35. Both validated snapshot calls collect the operational ledger
\* and preparation rows. A new clear invalidates the excluded-state plan.
Snapshot ==
    /\ pc = "snapshot" /\ pc' = IF input.kind \in {"excluded", "newClear"}
                                THEN "recheck" ELSE "backup"
    /\ stash' = [stash EXCEPT !.ledger = db.ledger, !.rows = db.rows]
    /\ UNCHANGED <<input, undo, db, auth, ambiguity>>
Projection == Go("recheck", IF input.kind = "newClear" THEN "refused" ELSE "backup")
Backup == Go("backup", "capture")
Capture ==
    /\ pc = "capture" /\ pc' = IF NoHistory THEN "settings" ELSE "history"
    /\ stash' = [stash EXCEPT !.high = MaxOf(db.high, 1)]
    /\ UNCHANGED <<input, undo, db, auth, ambiguity>>

\* One conversations.db replacement (or removal after settings when
\* absent). Rollback always uses the verified pre-restore image.
HistoryFile ==
    /\ pc = "history" /\ pc' = IF ~undo /\ NoHistory THEN "ledger" ELSE "settings"
    /\ db' = IF undo THEN Original ELSE IF NoHistory THEN Blank ELSE Archive
    /\ UNCHANGED <<input, undo, stash, auth, ambiguity>>
SettingsFile ==
    /\ pc = "settings" /\ pc' = IF ~undo /\ NoHistory THEN "history" ELSE "ledger"
    /\ auth' = [auth EXCEPT !.installed = TRUE,
                           !.retired = (~undo /\ input.credential = "reset"),
                           !.session = (~undo /\ (auth.browser \/ auth.state)),
                           !.leak = (~undo /\ auth.endpoint)]
    /\ UNCHANGED <<input, undo, stash, db, ambiguity>>

\* turn_ledger.rs 2355-2532. DELETE of extraction rows precedes the
\* empty-charge shortcut. The unique attempt id selects the replaced row.
KeepArchive == {r \in db.rows : r[1] \notin ChargeIds(stash.rows)}
LedgerCommit ==
    /\ pc = "ledger" /\ pc' = IF undo THEN "reconcile" ELSE "merge"
    /\ db' = [db EXCEPT !.ledger = stash.ledger,
                       !.rows = KeepArchive \cup stash.rows,
                       !.pending = {},
                       !.candidate = {}]
    /\ UNCHANGED <<input, undo, stash, auth, ambiguity>>

\* Boundary::merge 176-244 reads the attached prior_history database.
\* No copy of visible live transcript rows enters the restored history.
Merge ==
    /\ pc = "merge" /\ pc' = IF NoHistory THEN "health" ELSE "reconcile"
    /\ db' = [db EXCEPT !.excluded = @ \cup Original.excluded,
                       !.replies = @ \cup Original.replies,
                       !.through = MaxOf(@, Original.through),
                       !.high = MaxOf(@, stash.high),
                       !.candidate = {}, !.pending = {}]
    /\ UNCHANGED <<input, undo, stash, auth, ambiguity>>
Reconcile == Go("reconcile", IF undo THEN "end" ELSE "health")

\* 1142-47,1252-1297. Memory-only merges into a staged file. Rollback
\* installs the original file directly. Conversation state is untouched.
ReadMarks ==
    /\ pc = "fingerprints" /\ pc' = "memoryBackup"
    /\ stash' = [stash EXCEPT !.marks = ambiguity]
    /\ UNCHANGED <<input, undo, db, auth, ambiguity>>
MemoryBackup == Go("memoryBackup", "union")
UnionMarks ==
    /\ pc = "union" /\ pc' = "memory"
    /\ stash' = [stash EXCEPT !.marks = @ \cup {2}]
    /\ UNCHANGED <<input, undo, db, auth, ambiguity>>
InstallMemory ==
    /\ pc = "memory" /\ pc' = IF undo THEN "end" ELSE "health"
    /\ ambiguity' = IF undo THEN {1} ELSE stash.marks
    /\ UNCHANGED <<input, undo, stash, db, auth>>

Healthy == Go("health", "end")
HealthFailure ==
    /\ pc = "health" /\ pc' = IF MemoryOnly THEN "memory" ELSE "history"
    /\ undo' = TRUE
    /\ UNCHANGED <<input, stash, db, auth, ambiguity>>

Done == pc \in {"refused", "end"} /\ UNCHANGED vars
Next ==
    \/ ScrubSnapshot
    \/ ForeignArchive
    \/ InspectAuth
    \/ ScrubEndpoint
    \/ Snapshot
    \/ Projection
    \/ Backup
    \/ Capture
    \/ HistoryFile
    \/ SettingsFile
    \/ LedgerCommit
    \/ Merge
    \/ Reconcile
    \/ ReadMarks
    \/ MemoryBackup
    \/ UnionMarks
    \/ InstallMemory
    \/ Healthy
    \/ HealthFailure
    \/ Done
Spec == Init /\ [][Next]_vars

LedgerShape == [turns : SUBSET Keys, held : SUBSET Keys, reports : SUBSET Keys, nextSeq : 0..2]
Receipts == SUBSET (Keys \X Keys)
TypeOK ==
    /\ pc \in {"scrub", "inspect", "stage", "snapshot", "recheck", "backup", "capture",
               "history", "settings", "ledger", "merge", "reconcile", "fingerprints",
               "memoryBackup", "union", "memory", "health", "refused", "end"}
    /\ input \in [kind : Kinds, rows : Cases, sessions : SUBSET Keys,
                  high : {1, 3}, credential : Credentials]
    /\ undo \in BOOLEAN
    /\ stash \in [ledger : LedgerShape, rows : Receipts, high : 0..3, marks : SUBSET Keys]
    /\ db.ledger \in LedgerShape /\ db.rows \in Receipts
    /\ db.pending \subseteq Keys /\ db.candidate \subseteq Keys
    /\ db.excluded \subseteq Keys /\ db.replies \subseteq Keys
    /\ db.through \in 0..2 /\ db.high \in 0..3
    /\ auth \in [browser : BOOLEAN, state : BOOLEAN, endpoint : BOOLEAN,
                 installed : BOOLEAN, retired : BOOLEAN, session : BOOLEAN, leak : BOOLEAN]
    /\ ambiguity \subseteq Keys

Repaired == ~MemoryOnly /\ pc \in {"merge", "reconcile", "health", "end"}
LiveLedgerPreserved ==
    /\ Repaired => db.ledger = LiveLedger
    /\ MemoryOnly => db = Original
NoDoubleCharge ==
    Repaired =>
        /\ Cardinality(db.rows) = Cardinality(ChargeIds(db.rows))
        /\ LiveRows \subseteq db.rows
        /\ ChargeIds(db.rows) = ChargeIds(IF undo THEN LiveRows ELSE LiveRows \cup ArchiveRows)
NoStaleCandidate ==
    Repaired => db.pending = {} /\ db.candidate = {}
LearningDenialsSurvive ==
    /\ (Repaired /\ pc # "merge") =>
        /\ Original.excluded \subseteq db.excluded
        /\ Original.replies \subseteq db.replies
        /\ db.through >= Original.through /\ db.high >= Original.high
        /\ (undo \/ NoHistory \/ (Archive.excluded \subseteq db.excluded /\
            Archive.replies \subseteq db.replies /\ db.high >= Archive.high))
    /\ (MemoryOnly /\ pc \in {"health", "end"}) =>
        ambiguity = (IF undo THEN {1} ELSE Keys)
    /\ (input.kind = "newClear" => ~auth.installed)
NoCredentialRevival ==
    auth.installed => ~auth.retired /\ ~auth.session /\ ~auth.leak
=============================================================================
