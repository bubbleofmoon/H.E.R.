----------------------- MODULE MemoryMigrationAffinity -----------------------
(* HER memory schema, detached embedding publication, scope fencing and
 * read-only recall publication. Sync commit: 458fa401.
 * The strict return-time and reader properties are questions for TLC.
 * Do not turn them into guards. See SKILL.md for the bounded schedules.
 *)
EXTENDS Naturals

VARIABLES
  phase, version, tables, legacyTag, metadata, incarnation,
  batch, cached, cursor,
  scope, generation, rotated, policy, repair, score, eligible, projection,
  preview, change, clipped, plan, planChecked, lease, checked

schema == <<phase, version, tables, legacyTag, metadata>>
embedding == <<batch, cached, cursor>>
access == <<scope, generation, rotated, policy, repair>>
affinity == <<score, eligible, projection>>
source == <<change, clipped, plan>>
checks == <<planChecked, lease, checked>>
vars == <<schema, incarnation, embedding, access, affinity, preview, source, checks>>

Init ==
  /\ phase = "pre_v7"
  /\ version = 6
  /\ tables = FALSE
  /\ legacyTag \in BOOLEAN
  /\ metadata = IF legacyTag THEN "inc1" ELSE "none"
  /\ incarnation = "inc1"
  /\ batch = "idle"
  /\ cached = FALSE
  /\ cursor = 0
  /\ scope = "none"
  /\ generation = 0
  /\ rotated = FALSE
  /\ policy = "mimic"
  /\ repair = "clear"
  /\ score = "untried"
  /\ eligible = FALSE
  /\ projection = "unread"
  /\ preview = "none"
  /\ change = "unchanged"
  /\ clipped = FALSE
  /\ plan = "original"
  /\ planChecked = FALSE
  /\ lease = FALSE
  /\ checked = FALSE

OpenPreview == preview \in {"selected", "confirmed"}
Finished == preview \in {"published", "invalidated_409", "denied_403", "busy_503"}
Fencing == scope = "revoking_g1" /\ change = "unchanged"
Restoring == repair \in {"preparing", "rollback_match", "rollback_mismatch"}
RestoreBlocked == Restoring \/ repair = "restore_pending"
Active == scope \in {"active_g1", "active_g2"}

\* Selected, normalized policy classes. Chat allows an empty-list fallback,
\* Mimic requires an explicit entry, and ClosedAgent admits only its owner.
Participates == policy \in {"mimic", "chat_fallback", "chat", "closed_owner"}
PreviewAllowed == Participates /\ policy # "closed_owner"
ViewFailure ==
  IF policy = "unavailable" \/ repair = "restore_pending" THEN "busy_503"
  ELSE IF ~PreviewAllowed THEN "denied_403"
  ELSE "none"

\* One interfering event or access cycle per selection. Stop changing the
\* row after settling the one batch so its two durable effects stay observable.
CanChange ==
  /\ OpenPreview
  /\ phase = "migrated"
  /\ incarnation = "inc1"
  /\ policy \in {"mimic", "chat_fallback"}
  /\ repair = "clear"
  /\ change = "unchanged"
  /\ plan = "original"
  /\ scope \in {"none", "active_g1"}
  /\ batch \notin {"settled", "refused"}

\* --- precheck_readonly, checked_reader and prepare_in_place ---
\* Only committed tables, version and metadata are visible outside the writer.
Preflight ==
  /\ phase = "pre_v7"
  /\ phase' = "previewed"
  /\ UNCHANGED <<version, tables, legacyTag, metadata, incarnation, embedding,
                 access, affinity, preview, source, checks>>

BeginUpgrade ==
  /\ ~Finished
  /\ phase = "previewed"
  /\ (IF legacyTag THEN metadata = "inc1" ELSE metadata = "none")
  /\ phase' = "migrating"
  /\ UNCHANGED <<version, tables, legacyTag, metadata, incarnation, embedding,
                 access, affinity, preview, source, checks>>

CommitUpgrade ==
  /\ ~Finished
  /\ phase = "migrating"
  /\ phase' = "migrated"
  /\ version' = 7
  /\ tables' = TRUE
  /\ metadata' = incarnation
  /\ UNCHANGED <<legacyTag, incarnation, embedding, access, affinity, preview, source, checks>>

RollbackUpgrade ==
  /\ ~Finished
  /\ phase = "migrating"
  /\ phase' = "rolled_back"
  /\ UNCHANGED <<version, tables, legacyTag, metadata, incarnation, embedding,
                 access, affinity, preview, source, checks>>

\* Tagged, otherwise identical replacement during a released lease. Before
\* preparation, checked_reader refuses it. No old job starts on that copy.
ReplaceStore ==
  /\ OpenPreview
  /\ ~lease
  /\ (phase = "previewed" \/ CanChange)
  /\ incarnation = "inc1"
  /\ scope = "none"
  /\ score = "untried"
  /\ incarnation' = "inc2"
  /\ metadata' = "inc2"
  /\ UNCHANGED <<phase, version, tables, legacyTag, embedding, access, affinity,
                 preview, source, checks>>

\* --- One pending row, ID 1. Provenance is complete, cursor initially 0. ---
SelectBatch ==
  /\ phase = "migrated"
  /\ preview = "none"
  /\ scope = "none"
  /\ batch = "idle"
  /\ policy = "mimic"
  /\ batch' = "pending"
  /\ UNCHANGED <<schema, incarnation, cached, cursor, access, affinity, preview, source, checks>>

EncodeBatch ==
  /\ ~Finished
  /\ batch = "pending"
  /\ batch' = "encoded"
  /\ UNCHANGED <<schema, incarnation, cached, cursor, access, affinity, preview, source, checks>>

\* run_migration_sql_unit and publish_embedding_batch both check identity.
\* publish_rows returns the first skipped ID on a changed or archived row.
SettleBatch ==
  /\ ~Finished
  /\ batch = "encoded"
  /\ IF metadata # "inc1"
        THEN /\ batch' = "refused"
             /\ UNCHANGED <<cached, cursor>>
        ELSE /\ batch' = "settled"
             /\ cached' = (change # "row_changed")
             /\ cursor' = IF change = "row_changed" THEN 0 ELSE 1
  /\ UNCHANGED <<schema, incarnation, access, affinity, preview, source, checks>>

\* current_policy_now under the config gate. The default is a served,
\* explicitly granted Mimic key. Other initial samples need no batch.
SamplePolicy ==
  /\ phase = "migrated"
  /\ preview = "none"
  /\ batch = "idle"
  /\ scope = "none"
  /\ policy = "mimic"
  /\ policy' \in {"chat_fallback", "mimic_unlisted", "unserved", "closed_owner", "closed_other", "unavailable"}
  /\ UNCHANGED <<schema, incarnation, embedding, scope, generation, rotated, repair,
                 affinity, preview, source, checks>>

RegisterScope ==
  /\ phase = "migrated"
  /\ preview = "none"
  /\ batch = "idle"
  /\ scope = "none"
  /\ Participates
  /\ scope' = "active_g1"
  /\ generation' = 1
  /\ UNCHANGED <<schema, incarnation, embedding, rotated, policy, repair, affinity, preview, source, checks>>

\* The old participant loses access. Fence before publishing the new list
\* or mode. The implicit row also starts revoking at generation 2.
FenceScope ==
  /\ CanChange
  /\ Participates
  /\ scope' = "revoking_g1"
  /\ generation' = IF scope = "none" THEN 2 ELSE generation + 1
  /\ UNCHANGED <<schema, incarnation, embedding, rotated, policy, repair, affinity, preview, source, checks>>

\* participation_lost also retires an independent grant when the same
\* companion mode had already lost service. No preview was admitted here.
FenceIndependent ==
  /\ preview = "none"
  /\ policy = "unserved"
  /\ scope = "none"
  /\ scope' = "revoking_g1"
  /\ generation' = 2
  /\ policy' = "denied"
  /\ change' = "scope_revoked"
  /\ UNCHANGED <<schema, incarnation, embedding, rotated, repair, affinity, preview, clipped, plan, checks>>

RemoveAccess ==
  /\ OpenPreview
  /\ Fencing
  /\ policy' \in (IF policy = "mimic" THEN {"mimic_unlisted", "unserved", "denied"}
                  ELSE {"unserved", "denied"})
  /\ change' = "scope_revoked"
  /\ UNCHANGED <<schema, incarnation, embedding, scope, generation, rotated, repair,
                 affinity, preview, clipped, plan, checks>>

\* A mode switch retires tokens before publishing. A surviving participant
\* keeps its affinity generation, even when the new mode forbids previews.
SwitchMode ==
  /\ OpenPreview
  /\ (Fencing \/ CanChange)
  /\ policy' \in (IF Fencing THEN
                     IF policy = "chat_fallback" THEN {"mimic_unlisted", "closed_other"} ELSE {"closed_other"}
                  ELSE IF policy = "mimic" THEN {"chat", "closed_owner"} ELSE {"closed_owner"})
  /\ rotated' = TRUE
  /\ change' = "mode_changed"
  /\ UNCHANGED <<schema, incarnation, embedding, scope, generation, repair,
                 affinity, preview, clipped, plan, checks>>

\* A publication that cannot be verified leaves the old scope fenced.
UnverifiedMode ==
  /\ OpenPreview
  /\ Fencing
  /\ rotated' = TRUE
  /\ policy' = "unavailable"
  /\ change' = "mode_changed"
  /\ UNCHANGED <<schema, incarnation, embedding, scope, generation, repair,
                 affinity, preview, clipped, plan, checks>>

\* A failed inventory read retains a pending operation and its fence.
DeferRepair ==
  /\ OpenPreview
  /\ change = "scope_revoked"
  /\ ~rotated
  /\ repair = "clear"
  /\ repair' = "outage"
  /\ UNCHANGED <<schema, incarnation, embedding, scope, generation, rotated, policy,
                 affinity, preview, source, checks>>

RetryInventory ==
  /\ OpenPreview
  /\ repair = "outage"
  /\ repair' = "clear"
  /\ UNCHANGED <<schema, incarnation, embedding, scope, generation, rotated, policy,
                 affinity, preview, source, checks>>

\* One frozen operation in a memory-only restore. Assume the same revoking
\* row in each image. A full restore intent independently blocks readers.
PrepareMemory ==
  /\ OpenPreview
  /\ ~lease
  /\ repair = "outage"
  /\ batch = "idle"
  /\ score = "untried"
  /\ repair' = "preparing"
  /\ UNCHANGED <<schema, incarnation, embedding, scope, generation, rotated, policy,
                 affinity, preview, source, checks>>

CheckRollback ==
  /\ OpenPreview
  /\ repair = "preparing"
  /\ repair' \in {"rollback_match", "rollback_mismatch"}
  /\ UNCHANGED <<schema, incarnation, embedding, scope, generation, rotated, policy,
                 affinity, preview, source, checks>>

\* Validate rollback against the installed member BEFORE rotating its tag.
\* Forward uses the destination baseline. A mismatch keeps the prior binding.
FinishMemory ==
  /\ OpenPreview
  /\ Restoring
  /\ incarnation' = "inc2"
  /\ metadata' = "inc2"
  /\ repair' = CASE repair = "preparing" -> "rebound"
                 [] repair = "rollback_match" -> "verified_rollback"
                 [] OTHER -> "identity_conflict"
  /\ UNCHANGED <<phase, version, tables, legacyTag, embedding, scope, generation,
                 rotated, policy, affinity, preview, source, checks>>

RestorePending ==
  /\ CanChange
  /\ ~lease
  /\ batch = "idle"
  /\ score = "untried"
  /\ repair' = "restore_pending"
  /\ UNCHANGED <<schema, incarnation, embedding, scope, generation, rotated, policy,
                 affinity, preview, source, checks>>

RetireToken ==
  /\ OpenPreview
  /\ change = "scope_revoked"
  /\ ~rotated
  /\ repair \in {"clear", "rebound", "verified_rollback"}
  /\ rotated' = TRUE
  /\ UNCHANGED <<schema, incarnation, embedding, scope, generation, policy, repair,
                 affinity, preview, source, checks>>

\* Definite failure can roll back the fence. A mode write can fail after
\* retiring tokens. A later grant activates only after publication.
ActivateAgain ==
  /\ OpenPreview
  /\ scope = "revoking_g1"
  /\ (Fencing \/ rotated)
  /\ policy # "unavailable"
  /\ scope' = "active_g2"
  /\ generation' = generation + 1
  /\ rotated' \in (IF Fencing THEN BOOLEAN ELSE {TRUE})
  /\ policy' = IF Fencing THEN policy ELSE "mimic"
  /\ UNCHANGED <<schema, incarnation, embedding, repair, affinity, preview, source, checks>>

\* Direct store call with expected_generation = 1, expected_version = 0.
\* Save authorization at the instant of the attempt, not at the end of the run.
TryScore ==
  /\ OpenPreview
  /\ phase = "migrated"
  /\ batch = "idle"
  /\ score = "untried"
  /\ ~RestoreBlocked
  /\ incarnation = "inc1"
  /\ eligible' = (scope = "active_g1" /\ generation = 1)
  /\ score' = IF Active /\ generation = 1 THEN "applied" ELSE "rejected"
  /\ UNCHANGED <<schema, incarnation, embedding, access, projection, preview, source, checks>>

\* Reader::affinity_for_person_at loads an existing exact-key score without
\* consulting the generation table. This is a store read, not the HTTP block.
ReadScore ==
  /\ OpenPreview
  /\ score = "applied"
  /\ projection = "unread"
  /\ projection' = IF Active THEN "admitted" ELSE "fenced"
  /\ UNCHANGED <<schema, incarnation, embedding, access, score, eligible, preview, source, checks>>

\* --- One nonempty selection. Keep its original tag, view and Wake plan fixed. ---
SelectRecall ==
  /\ preview = "none"
  /\ phase \in {"previewed", "migrated"}
  /\ metadata # "none"
  /\ preview' = IF ViewFailure = "none" THEN "selected" ELSE ViewFailure
  /\ UNCHANGED <<schema, incarnation, embedding, access, affinity, source, checks>>

ArchiveRow ==
  /\ CanChange
  /\ change' = "row_changed"
  /\ UNCHANGED <<schema, incarnation, embedding, access, affinity, preview, clipped, plan, checks>>

EditClippedTail ==
  /\ CanChange
  /\ change' = "row_changed"
  /\ clipped' = TRUE
  /\ UNCHANGED <<schema, incarnation, embedding, access, affinity, preview, plan, checks>>

LosePolicyRead ==
  /\ CanChange
  /\ preview = "selected"
  /\ policy' = "unavailable"
  /\ UNCHANGED <<schema, incarnation, embedding, scope, generation, rotated, repair,
                 affinity, preview, source, checks>>

ChangeSettings ==
  /\ CanChange
  /\ change' = "settings_changed"
  /\ UNCHANGED <<schema, incarnation, embedding, access, affinity, preview, clipped, plan, checks>>

AdvanceWake ==
  /\ CanChange
  /\ plan' \in {"new_generation", "held"}
  /\ UNCHANGED <<schema, incarnation, embedding, access, affinity, preview, change, clipped, checks>>

\* handle_preview: the earlier conversation read and probe have returned.
\* The fresh view checks access before comparing the entire settings value.
ConfirmView ==
  /\ preview = "selected"
  /\ preview' = IF ViewFailure # "none" THEN ViewFailure
                ELSE IF change = "mode_changed" THEN "denied_403"
                ELSE IF change = "settings_changed" THEN "invalidated_409"
                ELSE "confirmed"
  /\ UNCHANGED <<schema, incarnation, embedding, access, affinity, source, checks>>

CheckPlan ==
  /\ preview = "confirmed"
  /\ ~planChecked
  /\ planChecked' = TRUE
  /\ preview' = IF plan = "original" THEN preview ELSE "invalidated_409"
  /\ UNCHANGED <<schema, incarnation, embedding, access, affinity, source, lease, checked>>

\* read_preview returns the restore lease only. The social gate is released.
CheckConversation ==
  /\ preview = "confirmed"
  /\ planChecked
  /\ ~lease
  /\ preview' = IF Fencing \/ RestoreBlocked THEN "busy_503" ELSE IF rotated THEN "denied_403" ELSE preview
  /\ lease' = (~Fencing /\ ~RestoreBlocked /\ ~rotated)
  /\ UNCHANGED <<schema, incarnation, embedding, access, affinity, source, planChecked, checked>>

\* classify_preview_validity: one read transaction for tag, rows and hint.
\* An edit outside the excerpt leaves the rendered block identical.
CheckSources ==
  /\ preview = "confirmed"
  /\ lease
  /\ ~checked
  /\ LET visible == change # "row_changed" \/ clipped
         sameSource == ~clipped
     IN preview' = IF metadata = "inc1" /\ visible /\ sameSource
                   THEN preview ELSE "invalidated_409"
  /\ checked' = TRUE
  /\ UNCHANGED <<schema, incarnation, embedding, access, affinity, source, planChecked, lease>>

\* The successful return checks the clock, with no further database or policy read.
Publish ==
  /\ preview = "confirmed"
  /\ checked
  /\ preview' = "published"
  /\ UNCHANGED <<schema, incarnation, embedding, access, affinity, source, checks>>

Done ==
  /\ (Finished \/ (phase = "rolled_back" /\ preview = "none"))
  /\ UNCHANGED vars

Next ==
  \/ Preflight
  \/ BeginUpgrade
  \/ CommitUpgrade
  \/ RollbackUpgrade
  \/ ReplaceStore
  \/ SelectBatch
  \/ EncodeBatch
  \/ SettleBatch
  \/ SamplePolicy
  \/ RegisterScope
  \/ FenceScope
  \/ FenceIndependent
  \/ RemoveAccess
  \/ SwitchMode
  \/ UnverifiedMode
  \/ DeferRepair
  \/ RetryInventory
  \/ PrepareMemory
  \/ CheckRollback
  \/ FinishMemory
  \/ RestorePending
  \/ RetireToken
  \/ ActivateAgain
  \/ TryScore
  \/ ReadScore
  \/ SelectRecall
  \/ ArchiveRow
  \/ EditClippedTail
  \/ LosePolicyRead
  \/ ChangeSettings
  \/ AdvanceWake
  \/ ConfirmView
  \/ CheckPlan
  \/ CheckConversation
  \/ CheckSources
  \/ Publish
  \/ Done

Spec == Init /\ [][Next]_vars

\* --- Safety invariants ---
TypeOK ==
  /\ phase \in {"pre_v7", "previewed", "migrating", "migrated", "rolled_back"}
  /\ version \in {6, 7}
  /\ tables \in BOOLEAN
  /\ legacyTag \in BOOLEAN
  /\ metadata \in {"none", "inc1", "inc2"}
  /\ incarnation \in {"inc1", "inc2"}
  /\ batch \in {"idle", "pending", "encoded", "settled", "refused"}
  /\ cached \in BOOLEAN
  /\ cursor \in 0..1
  /\ scope \in {"none", "active_g1", "revoking_g1", "active_g2"}
  /\ generation \in 0..3
  /\ rotated \in BOOLEAN
  /\ policy \in {"mimic", "chat_fallback", "chat", "mimic_unlisted", "unserved",
                "denied", "closed_owner", "closed_other", "unavailable"}
  /\ repair \in {"clear", "outage", "preparing", "rollback_match", "rollback_mismatch",
                "rebound", "verified_rollback", "identity_conflict", "restore_pending"}
  /\ score \in {"untried", "applied", "rejected"}
  /\ eligible \in BOOLEAN
  /\ projection \in {"unread", "admitted", "fenced"}
  /\ preview \in {"none", "selected", "confirmed", "published", "invalidated_409",
                 "denied_403", "busy_503"}
  /\ change \in {"unchanged", "row_changed", "settings_changed", "scope_revoked", "mode_changed"}
  /\ clipped \in BOOLEAN
  /\ plan \in {"original", "new_generation", "held"}
  /\ planChecked \in BOOLEAN
  /\ lease \in BOOLEAN
  /\ checked \in BOOLEAN

VerifiedRepair ==
  /\ (rotated => repair \in {"clear", "rebound", "verified_rollback"})
  /\ (lease => ~RestoreBlocked)
  /\ (repair \in {"rebound", "verified_rollback", "identity_conflict"} => incarnation = "inc2")

WholeUpgrade ==
  /\ (phase = "migrating" => incarnation = "inc1")
  /\ IF phase = "migrated"
        THEN version = 7 /\ tables /\ metadata = incarnation
        ELSE version = 6 /\ ~tables /\ metadata = (IF legacyTag THEN incarnation ELSE "none")

BatchBoundToSource ==
  /\ cached = (cursor = 1)
  /\ cached = (batch = "settled" /\ incarnation = "inc1" /\ change # "row_changed")
  /\ (batch = "settled" => incarnation = "inc1")

FreshAdmission ==
  /\ (scope = "none" => generation = 0)
  /\ (scope = "active_g1" => generation = 1)
  /\ (scope = "revoking_g1" => generation = 2)
  /\ (scope = "active_g2" => generation > 2)

AffinityAccess ==
  /\ (score = "applied" => eligible)
  /\ projection # "fenced"

CurrentMaterial ==
  preview = "published" =>
    /\ checked
    /\ incarnation = "inc1"
    /\ change # "row_changed"
    /\ plan = "original"

CurrentAuthority ==
  preview = "published" =>
    /\ change \notin {"settings_changed", "scope_revoked"}
    /\ scope \in {"none", "active_g1"}
    /\ ~rotated

=============================================================================
