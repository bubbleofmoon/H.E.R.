---------------- MODULE SettingsBootstrapMigration ----------------
(*
 * Sync commit: 623923d6
 * runtime.rs 1720-1732. settings/store/migration.rs 215-337.
 *)
EXTENDS Naturals, FiniteSets

VARIABLES phase, run, source, schema, rows, seeded, copy, verified, stripped, marker, policyFile, policyRow, loss, check, observed, durable, dirty, required, archive, staged
vars == <<phase, run, source, schema, rows, seeded, copy, verified, stripped, marker, policyFile, policyRow, loss, check, observed, durable, dirty, required, archive, staged>>

\* A key denotes its exact normalized value. Missing keys inherit the file.
Keys == {"a","b"}
Init ==
    /\ phase = "start" /\ run = 1
    /\ source \in {"empty","both","legacy","partial"}
    /\ schema \in (IF source = "legacy" THEN 1..2 ELSE 0..2)
    /\ rows = IF source = "legacy" THEN {"a"} ELSE {}
    /\ seeded = 0 /\ copy = FALSE /\ verified = FALSE /\ stripped = {}
    /\ marker = FALSE /\ policyFile = FALSE /\ policyRow = FALSE
    /\ loss = "none" /\ check = "none" /\ observed = FALSE
    /\ required = FALSE /\ archive \in BOOLEAN /\ staged = {}
    /\ durable = {} /\ dirty = FALSE

Original == IF source \in {"both","partial"} THEN Keys ELSE {}
Acceptable == IF source = "partial" THEN {"a"} ELSE Original
Remaining == Acceptable \ stripped
Bound == stripped # {} \/ policyFile
Matched == (stripped = {} \/ marker) /\ (~policyFile \/ policyRow)
Adopt == source = "legacy" /\ ~policyFile
Needed == (Original \ stripped) # {} \/ Adopt

\* Startup B may have done its optimistic plan before A finished.
\* Neither caller carries a candidate list through the configuration gate.
Probe ==
    /\ phase = "start"
    /\ phase' = IF Needed THEN "gate" ELSE "end"
    /\ UNCHANGED <<run, source, schema, rows, seeded, copy, verified, stripped, marker, policyFile, policyRow, loss, check, observed, durable, dirty, required, archive, staged>>

Replan ==
    /\ phase = "gate"
    /\ phase' = IF Needed /\ Matched THEN "open" ELSE "end"
    /\ UNCHANGED <<run, source, schema, rows, seeded, copy, verified, stripped, marker, policyFile, policyRow, loss, check, observed, durable, dirty, required, archive, staged>>

OpenWriter ==
    /\ phase = "open"
    /\ schema' = IF schema = 0 THEN 1 ELSE schema
    /\ phase' = IF Adopt THEN "adopt" ELSE "prepare"
    /\ UNCHANGED <<run, source, rows, seeded, copy, verified, stripped, marker, policyFile, policyRow, loss, check, observed, durable, dirty, required, archive, staged>>

\* Seed and select eligible removals inside the uncommitted transaction.
Prepare ==
    /\ phase = "prepare"
    /\ staged' = Remaining
    /\ phase' = IF Remaining = {} THEN "end" ELSE "copy"
    /\ UNCHANGED <<run, source, schema, rows, seeded, copy, verified, stripped, marker, policyFile, policyRow, loss, check, observed, durable, dirty, required, archive>>

Preserve ==
    /\ phase = "copy"
    /\ copy' = TRUE /\ phase' = "verify"
    /\ UNCHANGED <<run, source, schema, rows, seeded, verified, stripped, marker, policyFile, policyRow, loss, check, observed, durable, dirty, required, archive, staged>>

Verify ==
    /\ phase = "verify"
    /\ verified' = copy
    /\ phase' = IF copy THEN "seed" ELSE "crashed"
    /\ UNCHANGED <<run, source, schema, rows, seeded, copy, stripped, marker, policyFile, policyRow, loss, check, observed, durable, dirty, required, archive, staged>>

\* Immediate transaction. Existing values and audit identities suppress reseeding.
CommitRows ==
    /\ phase = "seed"
    /\ rows' = rows \cup staged
    /\ seeded' = seeded + Cardinality(Remaining \ rows)
    /\ marker' = TRUE /\ phase' = "strip"
    /\ UNCHANGED <<run, source, schema, copy, verified, stripped, policyFile, policyRow, loss, check, observed, durable, dirty, required, archive, staged>>

Strip ==
    /\ phase = "strip"
    /\ durable' = rows
    /\ stripped' = stripped \cup staged
    /\ phase' = "published"
    /\ UNCHANGED <<run, source, schema, rows, seeded, copy, verified, marker, policyFile, policyRow, loss, check, observed, dirty, required, archive, staged>>

MarkRequired ==
    /\ phase = "adopt" /\ required' = TRUE /\ phase' = "register"
    /\ UNCHANGED <<run, source, schema, rows, seeded, copy, verified, stripped, marker, policyFile, policyRow, loss, check, observed, durable, dirty, archive, staged>>

RegisterPolicy ==
    /\ phase = "register"
    /\ policyRow' = TRUE /\ phase' = "bind"
    /\ UNCHANGED <<run, source, schema, rows, seeded, copy, verified, stripped, marker, policyFile, loss, check, observed, durable, dirty, required, archive, staged>>

BindPolicy ==
    /\ phase = "bind"
    /\ policyFile' = TRUE /\ phase' = "published"
    /\ UNCHANGED <<run, source, schema, rows, seeded, copy, verified, stripped, marker, policyRow, loss, check, observed, durable, dirty, required, archive, staged>>

InGate == {"open","prepare","copy","verify","seed","strip","adopt","register","bind","published"}
Interrupt ==
    /\ phase \in InGate /\ phase' = "crashed" /\ staged' = {}
    /\ UNCHANGED <<run, source, schema, rows, seeded, copy, verified, stripped, marker, policyFile, policyRow, loss, check, observed, durable, dirty, required, archive>>

Finish ==
    /\ phase = "published" /\ phase' = "end"
    /\ UNCHANGED <<run, source, schema, rows, seeded, copy, verified, stripped, marker, policyFile, policyRow, loss, check, observed, durable, dirty, required, archive, staged>>

NextStartup ==
    /\ phase \in {"end","crashed"} /\ run = 1
    /\ run' = 2 /\ staged' = {}
    /\ phase' \in (IF source = "empty" THEN {"start"} ELSE {"start","gate"})
    /\ UNCHANGED <<source, schema, rows, seeded, copy, verified, stripped, marker, policyFile, policyRow, loss, check, observed, durable, dirty, required, archive>>

\* External loss after a binding exists. Durable records what was true at strip.
LoseStore ==
    /\ phase \in {"end","crashed"} /\ Bound /\ loss = "none"
    /\ (run = 1 \/ check = "none")
    /\ loss' \in {"missing","foreign"}
    /\ schema' = IF loss' = "missing" THEN 0 ELSE 1
    /\ rows' = {} /\ required' = FALSE /\ marker' = FALSE /\ policyRow' = FALSE
    /\ UNCHANGED <<phase, run, source, seeded, copy, verified, stripped, policyFile, check, observed, durable, dirty, archive, staged>>

\* One read-only snapshot. Remember its verdict even across a later loss.
Inspect ==
    /\ check = "none"
    /\ check' = IF Matched /\ (~archive \/ Bound \/ ~required) THEN "accepted" ELSE "refused"
    /\ observed' = ((stripped = {} \/ marker) /\ (~policyFile \/ policyRow) /\ (archive /\ required => Bound))
    /\ schema' = schema
    /\ rows' = rows /\ marker' = marker /\ policyRow' = policyRow
    /\ dirty' = (<<schema',rows',marker',policyRow'>> # <<schema,rows,marker,policyRow>>)
    /\ UNCHANGED <<phase, run, source, seeded, copy, verified, stripped, policyFile, loss, durable, required, archive, staged>>

Done == phase \in {"end","crashed"} /\ run = 2 /\ check # "none" /\ UNCHANGED vars

TypeOK ==
    /\ phase \in InGate \cup {"start","gate","end","crashed"} /\ run \in 1..2
    /\ source \in {"empty","both","legacy","partial"} /\ schema \in 0..2
    /\ rows \subseteq Keys /\ stripped \subseteq Keys /\ durable \subseteq Keys
    /\ required \in BOOLEAN /\ archive \in BOOLEAN /\ staged \subseteq Keys
    /\ seeded \in 0..4 /\ copy \in BOOLEAN /\ verified \in BOOLEAN /\ marker \in BOOLEAN
    /\ policyFile \in BOOLEAN /\ policyRow \in BOOLEAN /\ observed \in BOOLEAN
    /\ loss \in {"none","missing","foreign"} /\ dirty \in BOOLEAN
    /\ check \in {"none","accepted","refused"}

OriginalPreserved == stripped # {} => (copy /\ verified)
CommitBeforeStrip == stripped \subseteq durable
RequiredStoreBinding == (check = "accepted" => observed) /\ (Bound /\ ~Matched => phase \notin InGate)
IdempotentStartup ==
    /\ seeded <= Cardinality(Acceptable)
    /\ (loss = "none" => rows \cup (Original \ stripped) =
        (IF source = "legacy" THEN {"a"} ELSE Original))
ReadOnlyMeansReadOnly == ~dirty

Next ==
    \/ Probe
    \/ Replan
    \/ OpenWriter
    \/ Prepare
    \/ Preserve
    \/ Verify
    \/ CommitRows
    \/ Strip
    \/ MarkRequired
    \/ RegisterPolicy
    \/ BindPolicy
    \/ Interrupt
    \/ Finish
    \/ NextStartup
    \/ LoseStore
    \/ Inspect
    \/ Done

Spec == Init /\ [][Next]_vars
====
