-------------------- MODULE ConversationStoreMigration --------------------
(*
* Sync commit: 6e2795e2
* her/src/harness/store.rs:459,651,809. Preflight and WAL precede BEGIN IMMEDIATE.
* her/src/turn_ledger.rs:591,689. One reader, two writers, one transaction abort.
* Cases 0..2 are fresh, missing required evidence, and absent DB with good evidence.
* 3..4 are malformed and good v2 imports. 5..6 are migrated v3 and v4 with remnants.
* 7 is a restored v3 schema with no migration marker. One turn and one report per import.
*)
EXTENDS Naturals

VARIABLES sample, version, file, wal, legacy, marked, turns, reports, writer, verified, aborted, upgrades, reader, snapshot, mixed, stale
vars == <<sample, version, file, wal, legacy, marked, turns, reports, writer, verified, aborted, upgrades, reader, snapshot, mixed, stale>>

W == 1..2
Versions == {0,2,3,4}
Phases == {"inspect","cold","open","wal","import","retire","done"}
InitialVersion(s) == CASE s <= 2 -> 0 [] s \in {3,4} -> 2 [] s = 6 -> 4 [] OTHER -> 3
Required == sample # 0
ValidSource == sample # 3 /\ (~Required \/ legacy)
Move(w,p) == [writer EXCEPT ![w] = p]
CanCommit(w) == w \in verified /\ wal /\ (marked \/ ValidSource)

Init ==
    /\ sample \in 0..7
    /\ version = InitialVersion(sample)
    /\ file = (version # 0)
    /\ wal = (sample \in {5,6})
    /\ legacy = (sample >= 2)
    /\ marked = (sample \in {5,6})
    /\ turns = marked
    /\ reports = marked
    /\ writer = <<"inspect","inspect">>
    /\ verified = {}
    /\ aborted = FALSE
    /\ upgrades = 0
    /\ reader = "inspect"
    /\ snapshot = 0
    /\ mixed = FALSE
    /\ stale = FALSE

\* An existing migrated handle skips cold import checks.
Inspect(w) ==
    /\ writer[w] = "inspect"
    /\ writer' = Move(w, IF marked THEN "wal" ELSE "cold")
    /\ verified' = IF marked THEN verified \cup {w} ELSE verified
    /\ UNCHANGED <<sample, version, file, wal, legacy, marked, turns, reports, aborted, upgrades, reader, snapshot, mixed, stale>>

\* A stale preflight can fail after another opener retires the ledger.
Verify(w) ==
    /\ writer[w] = "cold"
    /\ verified' = IF ValidSource THEN verified \cup {w} ELSE verified
    /\ writer' = Move(w, IF ValidSource THEN "open" ELSE "done")
    /\ UNCHANGED <<sample, version, file, wal, legacy, marked, turns, reports, aborted, upgrades, reader, snapshot, mixed, stale>>

Open(w) ==
    /\ writer[w] = "open"
    /\ file' = TRUE
    /\ writer' = Move(w,"wal")
    /\ UNCHANGED <<sample, version, wal, legacy, marked, turns, reports, verified, aborted, upgrades, reader, snapshot, mixed, stale>>

EnableWal(w) ==
    /\ writer[w] = "wal"
    /\ wal' = TRUE
    /\ writer' = Move(w,"import")
    /\ UNCHANGED <<sample, version, file, legacy, marked, turns, reports, verified, aborted, upgrades, reader, snapshot, mixed, stale>>

Rollback(w) ==
    /\ writer[w] = "import"
    /\ ~aborted
    /\ aborted' = TRUE
    /\ writer' = Move(w,"done")
    /\ UNCHANGED <<sample, version, file, wal, legacy, marked, turns, reports, verified, upgrades, reader, snapshot, mixed, stale>>

\* Inside one immediate transaction the marker skips reimport.
Commit(w) ==
    /\ writer[w] = "import"
    /\ CanCommit(w)
    /\ version' = 4
    /\ upgrades' = IF version < 4 THEN upgrades + 1 ELSE upgrades
    /\ marked' = TRUE
    /\ turns' = IF marked THEN turns ELSE legacy
    /\ reports' = IF marked THEN reports ELSE legacy
    /\ writer' = Move(w,"retire")
    /\ UNCHANGED <<sample, file, wal, legacy, verified, aborted, reader, snapshot, mixed, stale>>

Retire(w) ==
    /\ writer[w] = "retire"
    /\ legacy' = FALSE
    /\ writer' = Move(w,"done")
    /\ UNCHANGED <<sample, version, file, wal, marked, turns, reports, verified, aborted, upgrades, reader, snapshot, mixed, stale>>

Snapshot ==
    /\ reader \in {"inspect","retry"}
    /\ snapshot' = version
    /\ reader' = IF file /\ version >= 3 THEN (IF reader = "retry" THEN "retryMarker" ELSE "marker") ELSE (IF reader = "retry" THEN "empty" ELSE "legacy")
    /\ UNCHANGED <<sample, version, file, wal, legacy, marked, turns, reports, writer, verified, aborted, upgrades, mixed, stale>>

Marker ==
    /\ reader \in {"marker","retryMarker"}
    /\ mixed' = (mixed \/ snapshot # version)
    /\ reader' = IF marked THEN "db" ELSE (IF reader = "retryMarker" THEN "empty" ELSE "legacy")
    /\ UNCHANGED <<sample, version, file, wal, legacy, marked, turns, reports, writer, verified, aborted, upgrades, snapshot, stale>>

ReadLegacy ==
    /\ reader = "legacy"
    /\ reader' = IF ~legacy THEN "retry" ELSE (IF sample = 3 THEN "error" ELSE "json")
    /\ stale' = (marked /\ legacy)
    /\ UNCHANGED <<sample, version, file, wal, legacy, marked, turns, reports, writer, verified, aborted, upgrades, snapshot, mixed>>

Done == writer = <<"done","done">> /\ reader \in {"db","json","empty","error"} /\ UNCHANGED vars

Next ==
    \/ \E w \in W : Inspect(w)
    \/ \E w \in W : Verify(w)
    \/ \E w \in W : Open(w)
    \/ \E w \in W : EnableWal(w)
    \/ \E w \in W : Rollback(w)
    \/ \E w \in W : Commit(w)
    \/ \E w \in W : Retire(w)
    \/ Snapshot
    \/ Marker
    \/ ReadLegacy
    \/ Done

Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ sample \in 0..7
    /\ version \in Versions
    /\ file \in BOOLEAN
    /\ wal \in BOOLEAN
    /\ legacy \in BOOLEAN
    /\ marked \in BOOLEAN
    /\ turns \in BOOLEAN
    /\ reports \in BOOLEAN
    /\ writer \in [W -> Phases]
    /\ verified \in SUBSET W
    /\ aborted \in BOOLEAN
    /\ upgrades \in 0..2
    /\ reader \in {"inspect","marker","legacy","retry","retryMarker","db","json","empty","error"}
    /\ snapshot \in Versions
    /\ mixed \in BOOLEAN
    /\ stale \in BOOLEAN

OneSchemaTransition == upgrades <= 1 /\ (upgrades = 1 => version = 4 /\ wal /\ file)

AtomicLegacyImport == turns = reports /\ (turns => marked) /\ (marked /\ sample >= 2 => turns)

AuthoritativeSourceSelection == ~stale

NoEmptyReplacement == sample \in {1,3} => ~marked /\ upgrades = 0 /\ ~wal /\ (sample # 1 \/ ~file)

ConsistentInspection == ~mixed

============================================================
