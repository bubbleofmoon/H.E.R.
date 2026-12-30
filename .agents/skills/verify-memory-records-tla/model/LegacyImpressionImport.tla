---- MODULE LegacyImpressionImport ----
(* Sync commit: 99c66fd0
 * Legacy trait receipts and conditional cleanup.
 *)
EXTENDS Naturals

\* Trait A has a canonical member. B has conflicting identity evidence.
\* A metadata edit keeps the same exact receipt key but changes the JSON.
Stages == {"idle", "sampled", "checked", "planned", "conflict", "sql", "cleanup", "between",
           "copied", "verified", "merged", "finished"}
Entries == {"original", "edited", "absent"}
VARIABLES phase, retry, entry, sample, sampledConflict, identityOK, plannedB, conflict, excluded,
          receipt, present, covered, allImports, allReceipted, allForgotten,
          allReturned, allLeaks, allWrongDeletes, unrelated, restored, stagedExclusion, sizeOK

vars == <<phase, retry, entry, sample, sampledConflict, identityOK, plannedB, conflict, excluded,
          receipt, present, covered, allImports, allReceipted, allForgotten,
          allReturned, allLeaks, allWrongDeletes, unrelated, restored, stagedExclusion, sizeOK>>
Social == <<entry, conflict, unrelated>>
Plan == <<sample, sampledConflict, identityOK, plannedB>>
Sql == <<receipt, present, covered, excluded>>
History == <<allImports, allReceipted, allForgotten, allReturned, allLeaks, allWrongDeletes>>
Restore == <<restored, stagedExclusion, sizeOK>>

Init ==
    /\ phase = "idle" /\ retry = FALSE
    /\ unrelated = TRUE /\ sampledConflict = FALSE
    /\ entry = "original" /\ sample = "absent" /\ identityOK = FALSE
    /\ plannedB = FALSE /\ conflict = TRUE /\ excluded = FALSE
    /\ receipt = FALSE /\ present = FALSE /\ covered \in BOOLEAN
    /\ allImports = 0 /\ allReceipted = 0 /\ allForgotten = FALSE
    /\ allReturned = FALSE /\ allLeaks = FALSE /\ allWrongDeletes = FALSE
    /\ restored = FALSE /\ stagedExclusion = FALSE /\ sizeOK = FALSE

TypeOK ==
    /\ phase \in Stages /\ retry \in BOOLEAN
    /\ unrelated \in BOOLEAN /\ sampledConflict \in BOOLEAN
    /\ entry \in Entries /\ sample \in Entries /\ identityOK \in BOOLEAN
    /\ plannedB \in BOOLEAN /\ conflict \in BOOLEAN /\ excluded \in BOOLEAN
    /\ receipt \in BOOLEAN /\ present \in BOOLEAN /\ covered \in BOOLEAN
    /\ allImports \in 0..2 /\ allReceipted \in 0..2 /\ allForgotten \in BOOLEAN
    /\ allReturned \in BOOLEAN /\ allLeaks \in BOOLEAN /\ allWrongDeletes \in BOOLEAN
    /\ restored \in BOOLEAN /\ stagedExclusion \in BOOLEAN /\ sizeOK \in BOOLEAN

ReceiptAndImportAtomic ==
    /\ (present => receipt) /\ allImports = allReceipted
    /\ (phase = "cleanup" => receipt /\ (present \/ covered \/ allForgotten))
NoDuplicateImport == allImports <= 1
ForgetSurvivesRetry == ~allReturned
ExactSourceCleanup == ~allWrongDeletes /\ unrelated
AmbiguityRemainsPrivate == ~allLeaks

SampleDocument ==
    /\ phase = "idle"
    /\ sample' = entry /\ sampledConflict' = conflict /\ phase' = "sampled"
    /\ UNCHANGED <<retry, Social, identityOK, plannedB, Sql, History, Restore>>

\* Shared restore protection starts before the second social read.
CheckDocument ==
    /\ phase = "sampled"
    /\ phase' = IF entry = sample /\ conflict = sampledConflict THEN "checked" ELSE IF retry THEN "finished" ELSE "between"
    /\ UNCHANGED <<retry, Social, Plan, Sql, History, Restore>>

CheckStore ==
    /\ phase = "checked"
    /\ identityOK' \in BOOLEAN
    /\ phase' = IF identityOK' THEN "planned" ELSE IF retry THEN "finished" ELSE "between"
    /\ UNCHANGED <<retry, Social, sample, sampledConflict, plannedB, Sql, History, Restore>>

\* B can look identified after its conflicting history ages out. Persist
\* conflicts in a separate immediate transaction before any trait writes.
CollectPlan ==
    /\ phase = "planned" /\ identityOK
    /\ plannedB' = (~sampledConflict /\ ~excluded)
    /\ phase' = IF sampledConflict /\ ~excluded THEN "conflict" ELSE "sql"
    /\ UNCHANGED <<retry, Social, sample, sampledConflict, identityOK, Sql, History, Restore>>

PersistConflict ==
    /\ phase = "conflict"
    /\ excluded' = TRUE
    /\ phase' = "sql"
    /\ UNCHANGED <<retry, Social, Plan, receipt, present, covered, History, Restore>>

\* Once the fingerprint is durable the contradictory message can disappear.
AgeEvidence ==
    /\ excluded /\ conflict /\ phase \notin {"copied", "verified", "merged", "finished"}
    /\ conflict' = FALSE
    /\ UNCHANGED <<phase, retry, entry, unrelated, Plan, Sql, History, Restore>>

EditSource ==
    /\ entry = "original" /\ phase \in {"sampled", "checked", "planned", "conflict", "sql", "cleanup", "between"}
    /\ entry' = "edited"
    /\ UNCHANGED <<phase, retry, conflict, unrelated, Plan, Sql, History, Restore>>

\* One member transaction. A pre-existing exact card line permits receipt alone.
\* B is excluded in the implementation. A faulty plan exposes B in its own call.
ImportTrait ==
    /\ phase = "sql"
    /\ IF plannedB
       THEN /\ allLeaks' = TRUE /\ plannedB' = FALSE
            /\ UNCHANGED <<phase, Sql, allImports, allReceipted, allReturned>>
       ELSE /\ receipt' = TRUE
            /\ LET insert == ~receipt /\ ~covered /\ ~present
               IN /\ present' = (present \/ insert)
                  /\ allImports' = allImports + (IF insert THEN 1 ELSE 0)
                  /\ allReceipted' = allReceipted + (IF insert /\ receipt' THEN 1 ELSE 0)
            /\ allReturned' = (allReturned \/ (allForgotten /\ present'))
            /\ phase' = "cleanup"
            /\ UNCHANGED <<plannedB, excluded, covered, allLeaks>>
    /\ UNCHANGED <<retry, Social, sample, sampledConflict, identityOK, allForgotten, allWrongDeletes, Restore>>

Forget ==
    /\ present /\ phase \in {"cleanup", "between", "idle", "sampled", "checked", "planned", "sql"}
    /\ present' = FALSE /\ allForgotten' = TRUE
    /\ UNCHANGED <<phase, retry, Social, Plan, receipt, covered, excluded, allImports,
                   allReceipted, allReturned, allLeaks, allWrongDeletes, Restore>>

\* Stop before member commit or fail after SQL before writing the social file.
Interrupt ==
    /\ phase \in {"sql", "cleanup"}
    /\ phase' = IF retry THEN "finished" ELSE "between"
    /\ UNCHANGED <<retry, Social, Plan, Sql, History, Restore>>

Cleanup ==
    /\ phase = "cleanup"
    /\ entry' = IF entry = sample THEN "absent" ELSE entry
    /\ unrelated' = unrelated
    /\ allWrongDeletes' = (allWrongDeletes \/ (entry' = "absent" /\ entry # sample))
    /\ phase' = IF retry \/ entry' = "absent" THEN "finished" ELSE "between"
    /\ UNCHANGED <<retry, conflict, Plan, Sql, allImports, allReceipted, allForgotten,
                   allReturned, allLeaks, Restore>>

\* Forward memory-only restore of a pre-import image under exclusive protection.
CopyArchive ==
    /\ phase = "between" /\ ~restored /\ excluded
    /\ phase' = "copied"
    /\ UNCHANGED <<retry, Social, Plan, Sql, History, Restore>>

VerifyCopy ==
    /\ phase = "copied"
    /\ sizeOK' \in BOOLEAN
    /\ phase' = IF sizeOK' THEN "verified" ELSE "finished"
    /\ UNCHANGED <<retry, Social, Plan, Sql, History, restored, stagedExclusion>>

MergeFingerprints ==
    /\ phase = "verified" /\ sizeOK
    /\ stagedExclusion' = excluded /\ phase' = "merged"
    /\ UNCHANGED <<retry, Social, Plan, Sql, History, restored, sizeOK>>

InstallArchive ==
    /\ phase = "merged" /\ sizeOK
    /\ excluded' = stagedExclusion /\ receipt' = FALSE /\ present' = FALSE
    /\ restored' = TRUE /\ phase' = "between"
    /\ UNCHANGED <<retry, Social, Plan, covered, History, stagedExclusion, sizeOK>>

Retry ==
    /\ phase = "between" /\ ~retry
    /\ retry' = TRUE /\ phase' = "idle"
    /\ identityOK' = FALSE /\ plannedB' = FALSE
    /\ UNCHANGED <<Social, sample, sampledConflict, Sql, History, Restore>>

Done == phase = "finished" /\ UNCHANGED vars

Next == SampleDocument
     \/ CheckDocument
     \/ CheckStore
     \/ CollectPlan
     \/ PersistConflict
     \/ AgeEvidence
     \/ EditSource
     \/ ImportTrait
     \/ Forget
     \/ Interrupt
     \/ Cleanup
     \/ CopyArchive
     \/ VerifyCopy
     \/ MergeFingerprints
     \/ InstallArchive
     \/ Retry
     \/ Done

Spec == Init /\ [][Next]_vars
====
