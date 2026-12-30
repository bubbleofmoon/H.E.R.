----------------------- MODULE MemoryMigrationAffinity -----------------------
(* HER memory schema, detached embedding publication, scope fencing and
 * read-only recall publication. Sync commit: 34a298c8.
 * The strict return-time and reader properties are questions for TLC.
 * Do not turn them into guards. See SKILL.md for the bounded schedules.
 *)
EXTENDS Naturals

VARIABLES
  phase, version, tables, legacyTag, metadata, incarnation,
  batch, cached, cursor,
  scope, generation, rotated, score, eligible, projection,
  preview, change, clipped, plan, planChecked, lease, checked

schema == <<phase, version, tables, legacyTag, metadata>>
embedding == <<batch, cached, cursor>>
access == <<scope, generation, rotated>>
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
Active == scope \in {"active_g1", "active_g2"}

\* One interfering event or access cycle per selection. Stop changing the
\* row after settling the one batch so its two durable effects stay observable.
CanChange ==
  /\ OpenPreview
  /\ phase = "migrated"
  /\ incarnation = "inc1"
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

\* --- One implicit registration and one access change ---
RegisterScope ==
  /\ phase = "migrated"
  /\ preview = "none"
  /\ batch = "idle"
  /\ scope = "none"
  /\ scope' = "active_g1"
  /\ generation' = 1
  /\ UNCHANGED <<schema, incarnation, embedding, rotated, affinity, preview, source, checks>>

FenceScope ==
  /\ CanChange
  /\ scope' = "revoking_g1"
  /\ generation' = IF scope = "none" THEN 2 ELSE generation + 1
  /\ UNCHANGED <<schema, incarnation, embedding, rotated, affinity, preview, source, checks>>

RemoveAccess ==
  /\ OpenPreview
  /\ Fencing
  /\ change' = "scope_revoked"
  /\ UNCHANGED <<schema, incarnation, embedding, access, affinity, preview, clipped, plan, checks>>

RetireToken ==
  /\ OpenPreview
  /\ change = "scope_revoked"
  /\ ~rotated
  /\ rotated' = TRUE
  /\ UNCHANGED <<schema, incarnation, embedding, scope, generation, affinity, preview, source, checks>>

\* Same SQL upsert after definite policy failure or a subsequent grant.
ActivateAgain ==
  /\ OpenPreview
  /\ scope = "revoking_g1"
  /\ (Fencing \/ rotated)
  /\ scope' = "active_g2"
  /\ generation' = generation + 1
  /\ UNCHANGED <<schema, incarnation, embedding, rotated, affinity, preview, source, checks>>

\* Direct store call with expected_generation = 1, expected_version = 0.
\* Save authorization at the instant of the attempt, not at the end of the run.
TryScore ==
  /\ OpenPreview
  /\ phase = "migrated"
  /\ batch = "idle"
  /\ score = "untried"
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
  /\ preview' = "selected"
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
  /\ preview' = IF change = "scope_revoked" THEN "denied_403"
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
  /\ preview' = IF Fencing THEN "busy_503" ELSE IF rotated THEN "denied_403" ELSE preview
  /\ lease' = (~Fencing /\ ~rotated)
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
  \/ RegisterScope
  \/ FenceScope
  \/ RemoveAccess
  \/ RetireToken
  \/ ActivateAgain
  \/ TryScore
  \/ ReadScore
  \/ SelectRecall
  \/ ArchiveRow
  \/ EditClippedTail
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
  /\ score \in {"untried", "applied", "rejected"}
  /\ eligible \in BOOLEAN
  /\ projection \in {"unread", "admitted", "fenced"}
  /\ preview \in {"none", "selected", "confirmed", "published", "invalidated_409",
                 "denied_403", "busy_503"}
  /\ change \in {"unchanged", "row_changed", "settings_changed", "scope_revoked"}
  /\ clipped \in BOOLEAN
  /\ plan \in {"original", "new_generation", "held"}
  /\ planChecked \in BOOLEAN
  /\ lease \in BOOLEAN
  /\ checked \in BOOLEAN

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
