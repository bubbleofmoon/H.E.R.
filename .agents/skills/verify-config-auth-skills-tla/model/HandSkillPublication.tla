---------------- MODULE HandSkillPublication ----------------
(*
 * Sync commit: 623923d6
 * hand_skills.rs 907-1013, 1101-1182. evolution_store.rs 1022-1033.
 *)
EXTENDS Naturals

VARIABLES phase, base, pending, selected, passed, doc, experience, oldScript, added, row, ledger, reader
vars == <<phase, base, pending, selected, passed, doc, experience, oldScript, added, row, ledger, reader>>

\* 1 is the old bundle. 2 is the reviewed proposal, 3 a competing draft.
\* Starting with 2 active instead exercises owner rollback to 1.
Init ==
    /\ base \in {1, 2}
    /\ phase = "start"
    /\ pending = IF base = 1 THEN 2 ELSE 0
    /\ selected = 0 /\ passed = FALSE
    /\ doc = base /\ experience = base
    /\ oldScript = (base = 1) /\ added = IF base = 1 THEN 0 ELSE base
    /\ row = base /\ ledger = base /\ reader = 0

ReplaceDraft ==
    /\ phase \in {"start", "gate", "lock"} /\ pending = 2
    /\ pending' = 3
    /\ UNCHANGED <<phase, base, selected, passed, doc, experience, oldScript, added, row, ledger, reader>>

Lookup ==
    /\ phase = "start" /\ base = 1
    /\ selected' = pending /\ phase' = "gate"
    /\ UNCHANGED <<base, pending, passed, doc, experience, oldScript, added, row, ledger, reader>>

Evaluate ==
    /\ phase = "gate"
    /\ passed' \in BOOLEAN
    /\ phase' = IF passed' THEN "lock" ELSE "denied"
    /\ UNCHANGED <<base, pending, selected, doc, experience, oldScript, added, row, ledger, reader>>

CheckPending ==
    /\ phase = "lock"
    /\ phase' = IF pending = selected THEN "skill" ELSE "denied"
    /\ UNCHANGED <<base, pending, selected, passed, doc, experience, oldScript, added, row, ledger, reader>>

BeginRollback ==
    /\ phase = "start" /\ base = 2
    /\ selected' = 1 /\ phase' = "skill"
    /\ UNCHANGED <<base, pending, passed, doc, experience, oldScript, added, row, ledger, reader>>

Writes == {"skill", "experience", "script", "retire"}
Repairs == {"repairSkill", "repairExperience", "repairScript", "repairRetire"}
Sql == {"save", "insert", "commit"}
Target == IF phase \in Repairs THEN base ELSE selected

WriteSkill ==
    /\ phase \in {"skill", "repairSkill"}
    /\ doc' = Target
    /\ phase' = IF phase = "skill" THEN "experience" ELSE "repairExperience"
    /\ UNCHANGED <<base, pending, selected, passed, experience, oldScript, added, row, ledger, reader>>

WriteExperience ==
    /\ phase \in {"experience", "repairExperience"}
    /\ experience' = Target
    /\ phase' = IF phase = "experience" THEN "script" ELSE "repairScript"
    /\ UNCHANGED <<base, pending, selected, passed, doc, oldScript, added, row, ledger, reader>>

WriteScript ==
    /\ phase \in {"script", "repairScript"}
    /\ oldScript' = IF Target = 1 THEN TRUE ELSE oldScript
    /\ added' = IF Target = 1 THEN added ELSE Target
    /\ phase' = IF phase = "script" THEN "retire" ELSE "repairRetire"
    /\ UNCHANGED <<base, pending, selected, passed, doc, experience, row, ledger, reader>>

\* A failed remove_file is discarded at 316. Either result continues.
Retire ==
    /\ phase \in {"retire", "repairRetire"}
    /\ oldScript' \in (IF Target = 1 THEN {oldScript} ELSE {FALSE, oldScript})
    /\ added' \in (IF Target = 1 THEN {0, added} ELSE {added})
    /\ phase' = IF phase = "retire" THEN "save" ELSE "compensated"
    /\ UNCHANGED <<base, pending, selected, passed, doc, experience, row, ledger, reader>>

FileError ==
    /\ phase \in (Writes \cup Repairs) \ {"retire", "repairRetire"}
    \* A directory sync can fail with the individual replacement already visible.
    /\ doc' \in (IF phase \in {"skill","repairSkill"} THEN {doc,Target} ELSE {doc})
    /\ experience' \in (IF phase \in {"experience","repairExperience"}
                        THEN {experience,Target} ELSE {experience})
    /\ oldScript' \in (IF phase \in {"script","repairScript"} /\ Target = 1
                       THEN {oldScript,TRUE} ELSE {oldScript})
    /\ added' \in (IF phase \in {"script","repairScript"} /\ Target # 1
                   THEN {added,Target} ELSE {added})
    /\ phase' = IF phase \in Writes THEN "repairSkill" ELSE "failed"
    /\ UNCHANGED <<base, pending, selected, passed, row, ledger, reader>>

SaveRow ==
    /\ phase = "save" /\ phase' = "insert"
    /\ UNCHANGED <<base, pending, selected, passed, doc, experience, oldScript, added, row, ledger, reader>>

InsertEntry ==
    /\ phase = "insert" /\ phase' = "commit"
    /\ UNCHANGED <<base, pending, selected, passed, doc, experience, oldScript, added, row, ledger, reader>>

Commit ==
    /\ phase = "commit" /\ phase' = "committed"
    /\ row' = selected /\ ledger' = selected /\ pending' = 0
    /\ UNCHANGED <<base, selected, passed, doc, experience, oldScript, added, reader>>

SqlError ==
    /\ phase \in Sql /\ phase' = "sqlError"
    /\ UNCHANGED <<base, pending, selected, passed, doc, experience, oldScript, added, row, ledger, reader>>

Crash ==
    /\ phase \in Writes \cup Repairs \cup Sql
    /\ phase' = "crashed"
    /\ UNCHANGED <<base, pending, selected, passed, doc, experience, oldScript, added, row, ledger, reader>>

\* The active index reads a committed record, never a staged SQL row.
ReadIndex ==
    /\ reader = 0 /\ reader' = row
    /\ UNCHANGED <<phase, base, pending, selected, passed, doc, experience, oldScript, added, row, ledger>>

Final == {"denied", "sqlError", "failed", "crashed", "committed", "compensated"}
Done == phase \in Final /\ reader # 0 /\ UNCHANGED vars

TypeOK ==
    /\ phase \in {"start","gate","lock"} \cup Writes \cup Repairs \cup Sql \cup Final
    /\ base \in 1..2 /\ pending \in {0,2,3} /\ selected \in 0..3
    /\ passed \in BOOLEAN /\ oldScript \in BOOLEAN /\ added \in {0,2,3}
    /\ doc \in 1..3 /\ experience \in 1..3 /\ row \in 1..3
    /\ ledger \in 1..3 /\ reader \in 0..3

Whole(g) ==
    /\ doc = g /\ experience = g /\ oldScript = (g = 1)
    /\ added = (IF g = 1 THEN 0 ELSE g)

CheckedUnderLock ==
    (base = 1 /\ phase \in (Writes \cup Sql)) => (passed /\ pending = selected)
ExactReviewedBundle ==
    (base = 1 /\ phase = "committed") => (passed /\ row = 2 /\ selected = row)
CoherentPublishedBundle == Whole(row)
LedgerMatchesFiles == phase \in Final => (row = ledger /\ Whole(ledger))
RollbackRestoresWholeBundle ==
    (phase \in {"compensated","failed"} => Whole(base))
    /\ ((base = 2 /\ phase = "committed") => Whole(1))
RetiredScriptsUnavailable ==
    phase = "committed" => (IF row = 1 THEN added = 0 ELSE ~oldScript)
\* No interrupted-publication journal or restart replay in this protocol.
RestartReady == Whole(row) /\ ledger = row
RecoverableInterruption == phase = "crashed" => RestartReady

Next ==
    \/ ReplaceDraft
    \/ Lookup
    \/ Evaluate
    \/ CheckPending
    \/ BeginRollback
    \/ WriteSkill
    \/ WriteExperience
    \/ WriteScript
    \/ Retire
    \/ FileError
    \/ SaveRow
    \/ InsertEntry
    \/ Commit
    \/ SqlError
    \/ Crash
    \/ ReadIndex
    \/ Done

Spec == Init /\ [][Next]_vars
====
