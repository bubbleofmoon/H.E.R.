---------------------- MODULE PersonaApprovalSettlement ----------------------
(* Manual approval of one pending persona suggestion.
 * her/src/persona_suggestions.rs (approve) and persona_suggestions/manual.rs
 * (check_pending, settle, publish_decision, recover_tx) span two stores.
 * Sync commit: 458fa401.
 *)
EXTENDS Naturals

VARIABLES
  phase,           \* Position in approve or an authorized retry
  suggestion,      \* Durable status, before display_pending masks a reservation
  version,         \* Active library version, including an unrelated owner's edit
  authority,       \* Result the console proof would give on recheck
  miss,            \* Matching checkpoint miss in a staged scenario
  history,         \* CompactionAuditRecovery aborted for missing history
  gate,            \* Final evaluate result, including Err
  sameProposal,    \* Full pending row still matches the evaluated snapshot
  budgetMatches,   \* require_current's recomputed cost budget agrees
  receipt,         \* lastManualApproval relative to the claim
  write,           \* Last approval write result, retained across interruption
  ledger,          \* Committed outcome for this suggestion
  applications     \* History count of library replacements applying this edit

evidence == <<miss, history>>
vars == << phase, suggestion, version, authority, evidence, gate, sameProposal,
           budgetMatches, receipt, write, ledger, applications >>

Ends == {"denied", "conflict", "error", "retry", "settled"}
Results == {"gate_pass", "gate_quality_veto", "gate_unavailable"}
Current == sameProposal /\ budgetMatches

\* manual::read, recover_previous and approve's initial base check succeeded.
Init ==
  /\ phase = "evaluating"
  /\ suggestion = "pending"
  /\ version = "v1"
  /\ authority = "valid"
  /\ miss = "none"
  /\ history = "none"
  /\ gate = "none"
  /\ sameProposal = TRUE
  /\ budgetMatches = TRUE
  /\ receipt \in {"missing", "previous"}
  /\ write = "none"
  /\ ledger = "none"
  /\ applications = 0

MoveTo(p) ==
  /\ phase' = p
  /\ UNCHANGED << suggestion, version, authority, evidence, gate, sameProposal,
                  budgetMatches, receipt, write, ledger, applications >>

\* --- Offline evaluation and races before with_library_writer ---

MissCheckpoint ==
  /\ phase = "evaluating"
  /\ miss = "none"
  /\ history = "none"
  /\ UNCHANGED history
  /\ miss' \in {"BudgetCompaction", "IdleRotation"}
  /\ UNCHANGED << phase, suggestion, version, authority, gate, sameProposal,
                  budgetMatches, receipt, write, ledger, applications >>

\* A failed turn with RelationshipMiss::History skips the alert poll.
\* Independent vetoes survive on a shared/candidate run. An incomplete
\* separately compared baseline cannot be used even with a veto.
AbortHistory ==
  /\ phase = "evaluating"
  /\ evidence = <<"none", "none">>
  /\ history' \in {"aborted", "baseline_veto", "independent_veto"}
  /\ UNCHANGED << phase, suggestion, version, authority, miss, gate, sameProposal,
                  budgetMatches, receipt, write, ledger, applications >>

EvaluationResults ==
  IF miss # "none" THEN {"gate_unavailable"}
  ELSE IF history \in {"aborted", "baseline_veto"} THEN {"gate_unavailable"}
  ELSE IF history = "independent_veto" THEN {"gate_quality_veto"}
  ELSE Results

Evaluate ==
  /\ phase = "evaluating"
  /\ gate' \in EvaluationResults
  /\ phase' = "evaluated"
  /\ UNCHANGED << suggestion, version, authority, evidence, sameProposal,
                  budgetMatches, receipt, write, ledger, applications >>

\* A change during scoring is first observed on return. A crash drops both locks.
Unlocked == phase \in {"evaluated", "opening", "interrupted"}

Revoke ==
  /\ Unlocked
  /\ authority = "valid"
  /\ authority' = "revoked"
  /\ UNCHANGED << phase, suggestion, version, evidence, gate, sameProposal,
                  budgetMatches, receipt, write, ledger, applications >>

\* Another edit activates v2, or the owner switches back after our publication.
ChangeActive ==
  /\ Unlocked
  /\ version = (IF applications = 0 THEN "v1" ELSE "v2")
  /\ version' = IF applications = 0 THEN "v2" ELSE "v1"
  /\ UNCHANGED << phase, suggestion, authority, evidence, gate, sameProposal,
                  budgetMatches, receipt, write, ledger, applications >>

ReplacePending ==
  /\ phase \in {"evaluated", "opening"}
  /\ sameProposal
  /\ sameProposal' = FALSE
  /\ UNCHANGED << phase, suggestion, version, authority, evidence, gate,
                  budgetMatches, receipt, write, ledger, applications >>

Deny ==
  /\ Unlocked
  /\ authority = "revoked"
  /\ MoveTo("denied")

\* check_pending drops the first proof before opening the store.
OpenForError ==
  /\ phase = "evaluated"
  /\ gate = "gate_unavailable"
  /\ authority = "valid"
  /\ MoveTo("opening")

\* The second proof guards inspect(require_exact). No call to recover here.
InspectPending ==
  /\ phase = "opening"
  /\ authority = "valid"
  /\ MoveTo(IF version = "v1" /\ sameProposal THEN "error" ELSE "conflict")

\* An open error also requires a fresh proof before returning the storage error.
OpenFailed ==
  /\ phase = "opening"
  /\ authority = "valid"
  /\ MoveTo("retry")

\* settle compares the whole active record under fresh authority.
TakeWriter ==
  /\ phase = "evaluated"
  /\ gate # "gate_unavailable"
  /\ authority = "valid"
  /\ version = "v1"
  /\ phase' = "guarded"
  \* Sample the comparison used inside require_current, not a new budget policy.
  /\ budgetMatches' \in BOOLEAN
  /\ UNCHANGED << suggestion, version, authority, evidence, gate, sameProposal,
                  receipt, write, ledger, applications >>

StaleBase ==
  /\ phase = "evaluated"
  /\ gate # "gate_unavailable"
  /\ authority = "valid"
  /\ version # "v1"
  /\ MoveTo("conflict")

\* --- Decision under the social and persona writer gates ---

StaleDecision ==
  /\ phase \in {"guarded", "ready"}
  /\ ~Current
  /\ (phase = "ready" \/ gate = "gate_quality_veto" \/ receipt = "missing")
  /\ MoveTo("conflict")

RecordVeto ==
  /\ phase = "guarded"
  /\ gate = "gate_quality_veto"
  /\ Current
  /\ suggestion' = "rejected"
  /\ ledger' = "rejected"
  /\ phase' = "conflict"
  /\ UNCHANGED << version, authority, evidence, gate, sameProposal,
                  budgetMatches, receipt, write, applications >>

\* First use checks the row before seeding. An existing receipt needs sync only.
PrepareReceipt ==
  /\ phase = "guarded"
  /\ gate = "gate_pass"
  /\ version = "v1"  \* append_candidate also checks the numeric base
  /\ (receipt = "previous" \/ Current)
  /\ receipt' = "previous"
  /\ phase' = "ready"
  /\ UNCHANGED << suggestion, version, authority, evidence, gate, sameProposal,
                  budgetMatches, write, ledger, applications >>

\* Failed veto transaction or failed receipt sync before reservation.
PreparationFailed ==
  /\ phase = "guarded"
  /\ (Current \/ (gate = "gate_pass" /\ receipt = "previous"))
  /\ MoveTo("retry")

\* save_suggestion_tx must affect one row in the same commit as ID reservation.
Reserve ==
  /\ phase = "ready"
  /\ Current
  /\ write' \in {"reserved_ok", "reserved_zero_row"}
  /\ suggestion' = IF write' = "reserved_ok" THEN "publishing" ELSE suggestion
  /\ phase' = IF write' = "reserved_ok" THEN "reserved" ELSE "retry"
  /\ UNCHANGED << version, authority, evidence, gate, sameProposal,
                  budgetMatches, receipt, ledger, applications >>

\* append_candidate only prepared memory. This is the actual file replacement.
Publish ==
  /\ phase = "reserved"
  /\ version' = "v2"
  /\ receipt' = "token"
  /\ applications' = applications + 1
  /\ phase' = "published"
  /\ UNCHANGED << suggestion, authority, evidence, gate, sameProposal,
                  budgetMatches, write, ledger >>

\* Either side of replacement, including an error after visibility but before sync.
Crash ==
  /\ phase \in {"reserved", "published"}
  /\ MoveTo("interrupted")

\* --- Fresh manual::read of publishing, with recover and recover_tx ---

StripReceipt ==
  /\ phase = "interrupted"
  /\ receipt # "missing"
  /\ receipt' = "missing"
  /\ UNCHANGED << phase, suggestion, version, authority, evidence, gate, sameProposal,
                  budgetMatches, write, ledger, applications >>

Reopen ==
  /\ phase = "interrupted"
  /\ authority = "valid"
  /\ MoveTo("recovering")

SyncFailed ==
  /\ phase = "interrupted"
  /\ authority = "valid"
  /\ MoveTo("retry")

UnknownReceipt ==
  /\ phase = "recovering"
  /\ receipt = "missing"
  /\ MoveTo("retry")

\* An exact prior receipt restores pending. approve must evaluate afresh.
RestorePending ==
  /\ phase = "recovering"
  /\ receipt = "previous"
  /\ suggestion' = "pending"
  /\ phase' = "restored"
  /\ UNCHANGED << version, authority, evidence, gate, sameProposal,
                  budgetMatches, receipt, write, ledger, applications >>

CheckRestoredBase ==
  /\ phase = "restored"
  /\ phase' = IF version = "v1" THEN "evaluating" ELSE "conflict"
  /\ gate' = "none"
  /\ write' = "none"
  /\ UNCHANGED << suggestion, version, authority, evidence, sameProposal,
                  budgetMatches, receipt, ledger, applications >>

\* Both paths use finalize in one immediate transaction. A zero-row save
\* rolls back SQLite only. A superseded publication still earns its ledger row.
Finalize ==
  /\ (phase = "published" \/ (phase = "recovering" /\ receipt = "token"))
  /\ write' \in {"final_ok", "final_zero_row"}
  /\ suggestion' = IF write' = "final_ok" THEN "approved" ELSE suggestion
  /\ ledger' = IF write' = "final_ok" THEN "accepted" ELSE ledger
  /\ phase' = IF write' = "final_zero_row" THEN "interrupted"
              ELSE IF version = "v2" THEN "settled" ELSE "conflict"
  /\ UNCHANGED << version, authority, evidence, gate, sameProposal,
                  budgetMatches, receipt, applications >>

Done ==
  /\ phase \in Ends
  /\ UNCHANGED vars

Next ==
  \/ MissCheckpoint
  \/ AbortHistory
  \/ Evaluate
  \/ Revoke
  \/ ChangeActive
  \/ ReplacePending
  \/ Deny
  \/ OpenForError
  \/ InspectPending
  \/ OpenFailed
  \/ TakeWriter
  \/ StaleBase
  \/ StaleDecision
  \/ RecordVeto
  \/ PrepareReceipt
  \/ PreparationFailed
  \/ Reserve
  \/ Publish
  \/ Crash
  \/ StripReceipt
  \/ Reopen
  \/ SyncFailed
  \/ UnknownReceipt
  \/ RestorePending
  \/ CheckRestoredBase
  \/ Finalize
  \/ Done

Spec == Init /\ [][Next]_vars

\* --- Safety invariants ---

TypeOK ==
  /\ phase \in ({"evaluating", "evaluated", "opening", "guarded", "ready",
                 "reserved", "published", "interrupted", "recovering", "restored"} \cup Ends)
  /\ suggestion \in {"pending", "publishing", "approved", "rejected"}
  /\ version \in {"v1", "v2"}
  /\ authority \in {"valid", "revoked"}
  /\ miss \in {"none", "BudgetCompaction", "IdleRotation"}
  /\ history \in {"none", "aborted", "baseline_veto", "independent_veto"}
  /\ (history # "none" => miss = "none")
  /\ gate \in ({"none"} \cup Results)
  /\ sameProposal \in BOOLEAN
  /\ budgetMatches \in BOOLEAN
  /\ receipt \in {"missing", "previous", "token"}
  /\ write \in {"none", "reserved_ok", "reserved_zero_row", "final_ok", "final_zero_row"}
  /\ ledger \in {"none", "accepted", "rejected"}
  /\ applications \in Nat

UnavailableHasNoVerdict ==
  /\ (history \in {"aborted", "baseline_veto"} => gate \in {"none", "gate_unavailable"})
  /\ (history = "independent_veto" => gate \in {"none", "gate_quality_veto"})
  /\ (miss # "none" => gate \in {"none", "gate_unavailable"})
  /\ (gate = "gate_unavailable" =>
       /\ suggestion = "pending"
       /\ write = "none"
       /\ ledger = "none"
       /\ applications = 0)
  /\ (phase = "error" =>
       (authority = "valid" /\ version = "v1" /\ sameProposal /\ gate = "gate_unavailable"))

FreshDecision ==
  /\ (phase \in {"guarded", "ready", "reserved"} =>
       (authority = "valid" /\ version = "v1"))
  /\ (phase \in {"published", "recovering"} => authority = "valid")
  /\ (suggestion = "rejected" => version = "v1")
  /\ (suggestion \in {"approved", "rejected"} => authority = "valid")
  /\ ((write # "none" \/ suggestion = "rejected") => Current)

DecisionAndLedgerAgree ==
  /\ ((suggestion = "rejected") <=> (ledger = "rejected"))
  /\ ((suggestion = "approved") <=> (ledger = "accepted"))
  /\ ((write = "final_ok") <=> (suggestion = "approved"))
  /\ (suggestion = "rejected" => gate = "gate_quality_veto")
  /\ (suggestion = "approved" =>
       (gate = "gate_pass" /\ receipt = "token" /\ applications = 1))
  /\ (phase = "settled" => (suggestion = "approved" /\ version = "v2"))
  /\ ((suggestion = "approved" /\ version # "v2") => phase = "conflict")

PublicationTrackedOnce ==
  /\ applications <= 1
  /\ (applications > 0 => suggestion \in {"publishing", "approved"})
  /\ (suggestion = "publishing" =>
       (gate = "gate_pass" /\ write \in {"reserved_ok", "final_zero_row"}))
  /\ (phase = "reserved" => (suggestion = "publishing" /\ receipt = "previous"))
  /\ (phase = "published" => (version = "v2" /\ receipt = "token" /\ applications = 1))
  /\ (receipt = "token" => applications = 1)
  /\ (phase = "restored" => (receipt = "previous" /\ suggestion = "pending"))

ZeroRowsKeepEvidence ==
  /\ (write = "reserved_zero_row" =>
       (suggestion = "pending" /\ applications = 0 /\ ledger = "none"))
  /\ (write = "final_zero_row" =>
       (suggestion = "publishing" /\ applications = 1 /\ ledger = "none"))

\* Strict requested contract. Expect a counterexample at final_zero_row:
\* manual_settlement_checks_reserved_and_final_write_counts expects active v2.
ZeroRowsNeverPublish ==
  write \in {"reserved_zero_row", "final_zero_row"} =>
    (applications = 0 /\ suggestion # "approved" /\ ledger # "accepted")

=============================================================================
