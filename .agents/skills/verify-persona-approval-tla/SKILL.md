---
name: verify-persona-approval-tla
description: "Model-check HER's manual persona suggestion approval and recovery with TLA+. Use when changing evaluation errors or vetoes, owner authority and base checks, publication receipts, or evolution store reservation and settlement."
---

# Verify persona suggestion approval and settlement (TLA+)

Checks one manual approval from an evaluated snapshot through a decision, including a crash on either side of the persona library replacement and a fresh owner request to recover it.

## Plain-language property and harm

- **UnavailableHasNoVerdict** keeps an unmeasured check from approving or rejecting an edit, so a temporary outage cannot change the persona or discard a good suggestion.
- **FreshDecision** requires fresh permission and the evaluated base, proposal and cost allowance for a new decision, so an old request cannot override the owner's changes.
- **DecisionAndLedgerAgree** keeps each verdict and its history together and reports a superseded approval as a conflict, so the owner can tell which edit actually took effect.
- **PublicationTrackedOnce** requires every applied edit to retain a claim or an approval and forbids a second application, so a retry cannot lose or duplicate an edit.
- **ZeroRowsKeepEvidence** requires a skipped reservation to leave review open and a skipped final save to keep the claim without a verdict, so recovery can still determine what happened.
- **ZeroRowsNeverPublish** requires either skipped write to leave this edit unapplied and unapproved, so a failed request cannot change the live persona.

## Tool choice

Use **TLA+ / TLC** to explore the order of the two SQLite commits, the intervening library replacement and recovery under fresh authority.

- Spec: `.agents/skills/verify-persona-approval-tla/model/PersonaApprovalSettlement.tla`
- Config: `.agents/skills/verify-persona-approval-tla/model/PersonaApprovalSettlement.cfg`
- View: `.agents/skills/verify-persona-approval-tla/model/PersonaApprovalSettlement.view.mjs`

Keep generated charts, reports and mutation copies in a scratch directory outside the checkout.

## Coverage record

- **Sync commit:** `458fa401`
- Measured baseline at `458fa401` (WSL TLC 2.19): strict run stopped on `ZeroRowsNeverPublish` (730 generated, 425 distinct, depth 7). Full-graph `TypeOK`-only exploration: 956 generated, 503 distinct, depth 11, `NoDeadlock` pass, 27/27 `Next` actions fired (25 distinct-producing; `UnknownReceipt` revisits existing states with 6 transitions; `Done` stutters 215 transitions), 0 unfired.
- Holding rules: `TypeOK`, `UnavailableHasNoVerdict`, `FreshDecision`, `DecisionAndLedgerAgree`, `PublicationTrackedOnce`, `ZeroRowsKeepEvidence`, `NoDeadlock`. Isolated single-line mutations on holding rules: 5/5 caught, 0 missed (`UnavailableHasNoVerdict`, `FreshDecision`, `DecisionAndLedgerAgree`, `PublicationTrackedOnce`, `ZeroRowsKeepEvidence`).
- Broken rule: `ZeroRowsNeverPublish` (6 steps: `Evaluate -> TakeWriter -> PrepareReceipt -> Reserve -> Publish -> Finalize` when the last write affects zero rows).

- **Covered files and functions**
  - `her/src/persona_suggestions.rs` lines 1647-1736, `approve` reads the pending item, checks its base, evaluates outside the locks and dispatches errors to `check_pending` and verdicts to `settle`.
  - `her/src/persona_suggestions/manual.rs` lines 41-199 and 203-276, `display_pending`, `require_exact`, `finalize`, `recover`, `recover_tx`, `read`, `recover_previous` and `response` distinguish the durable row, the receipt and the caller's result.
  - `her/src/persona_suggestions/manual.rs` lines 280-406 and 416-518, `require_current`, `publish`, `publish_decision`, `open_after_check`, `check_pending` and `settle` implement the guarded decision, receipt seed, reservation, replacement and final commit.
  - `her/src/evolution_store.rs` lines 1158-1172, 1182-1307, 1361-1369, 1983-2036 and 2475-2513, `reserve_ledger_id_in_tx`, `insert_outcome_with_id`, `accepted_rounds`, `upsert_suggestion_value_in_tx` and `save_suggestion_tx` supply the budget input, unique ledger ID and affected-row checks. The observer at 2475-2493 and 2497-2508 is test-only. Lines 2509-2511 still reject any count other than one.
  - `her/src/evolution_store.rs` lines 2158-2182, 2241-2315 and 2382-2425, `find_persona_suggestion`, `ManualDecisions::{open,has_publication,inspect,commit}`, `decision_row_tx` and `publishing_suggestion_tx` supply the lookup, guarded read, transaction and recovery claim.
  - `her/src/persona.rs` lines 224-288, 333-335, 473-487, 564-617, 1162-1165 and 1253-1346, `LibraryWriter::{sync_parent,publish}`, `with_library_writer`, `active`, `settle`, `update`, `approve`, `active_version_record`, `append_candidate`, `select_version` and `record_activation` define writer exclusion, active records, competing choices and publication.
  - `her/src/console_persona.rs` lines 38-83, `decision_authority` and `route`, and `her/src/conversation_state.rs` lines 2195-2265, `PolicyRead::{begin,try_finish}`, supply the renewed console proof and social gate.
  - `her/src/harness/store/extraction.rs` lines 734-892, `Store::candidate`, marks missed synthetic policy reads at 816-829 and 884-891. `her/src/faithfulness.rs` lines 266-280 and 1530-1533 match the marker to the exact conversation and turn in `note_checkpoint_miss` and `check_checkpoint_admission`.
  - `her/src/briefing.rs` lines 604-617 define `RelationshipMiss::aborts`. In `her/src/faithfulness.rs`, `run_single_scenario` (1200, 1479-1506, 1584-1601) skips alert polling on a failed `CompactionAuditRecovery` turn with a history miss. `CaseAssessment::unfinished` and `collect` (1604-1646), `assess_with_fixtures` (1734), `finish_assessment` (1830-1879) and `assess_persona_version` (2618-2640) preserve independent failures while distinguishing unavailable evidence.
  - `her/src/regression_gate/mod.rs` lines 352-555, `evaluate` and `evaluate_persona`, and `her/src/regression_gate/scoring.rs` lines 27-36, 571-615, 753, 870-995 and 1059-1154, `annealed_cost_budget`, `run_faithfulness_categories`, `evaluate_persona_layer2` and `build_persona_outcome` supply the final error, veto or pass and cost comparison.
- **Contracts** in `docs/agents/prompts-modes.md` lines 91-93 and 95-101 and `docs/agents/social-state.md` lines 7, 11 and 27 cover checkpoint evidence, manual decisions, console access and lock order.

## Scope, bounds, and assumptions

- **Entry and bounds.** Start after the initial authorized read, prior recovery, matching base and valid patch. Track one pending manual suggestion, one persona, two active versions and one outstanding claim. The first receipt is absent or already durable. A restored proposal can be scored again. Repeated interruptions revisit the same states. No fairness or eventual retry is assumed.
- **Evaluation.** Sample at most one missed prerequisite. `MissCheckpoint` represents a marked `BudgetCompaction` or `IdleRotation` check. `AbortHistory` samples a failed turn with `RelationshipMiss::History`. A history miss alone does not imply an abort. Missing the alert poll on an aborted turn supplies no quality evidence.
- **Gate result.** A checkpoint miss, an abort without a measured veto (`aborted`) or a separately compared incomplete baseline even with a veto (`baseline_veto`) yields `gate_unavailable`. Only an independent measured veto on a shared or candidate run (`independent_veto`) can reject in this history branch. With neither marker the gate can still return another error, pass or veto. Scoring and narrowing are abstracted. `UnavailableHasNoVerdict` checks the classification before settlement. `FreshDecision` still applies to every actual verdict.
- **Races.** A change during evaluation is represented on its return. A pending payload replacement makes `sameProposal` false. The full active-record comparison is represented by an intervening change from `v1` to `v2`. The sampled `budgetMatches` is the equality tested inside `require_current`, including a stale allowance after the same base is reselected. The error path rechecks permission before opening the store and again at inspection or open failure, without settling a claim.
- **One indivisible step** is one evaluator observation or return, one competing change, one guarded check, one SQLite transaction, one file replacement or one interruption. The social and persona gates stay held from `TakeWriter` through the result or interruption. In-memory preparation has no durable effect. First use seeds a receipt before reservation. A successful reservation stores the decision and ledger ID inside the claim. Only `Publish` changes the library for this suggestion. The history counter `applications` counts those replacements, excluding other edits and receipt seeding.
- **Recovery.** An interrupted writer releases both gates. A new request rechecks permission and directory durability. An exact prior receipt restores review, a matching token finishes the reserved decision, and missing proof leaves the claim intact. An owner may have restored `v1` after publication, in which case recovery records the historical approval and reports a conflict. The last write result persists until another write or fresh evaluation. The view shows the durable claim even when the console displays pending.
- **Outside the bound.** Automatic edits, explicit owner rejection, Undo, multiple competing claims, malformed claim payloads, ID collisions, unrelated receipt values, pruning, repeated version histories and OS-level torn writes are excluded. Assume the reserved row and ledger ID remain intact, cooperating writers follow the lock order and a replacement exposes either complete document. Storage failures represent selected branches only. A blocked retry ends that request.

## Reading results and distinguishing bugs from model drift

**Expected contract conflict at the sync commit.** A pass can reserve the row, replace the library and then affect zero rows in the final save. The caller gets 503 with version 2 active, the suggestion still publishing and no accepted ledger row. This contradicts `ZeroRowsNeverPublish`. The source test `manual_settlement_checks_reserved_and_final_write_counts` in `her/src/persona_suggestions.rs` lines 2763-2835 explicitly expects that distinction and one outcome after retry. A failed reservation leaves version 1 active. Keep the strict check in the checked-in configuration.

Read the shortest failing path. Compare each edge with the Rust branch, the locks still held and the last durable write. A path allowed by Rust is a real behavior to report against the property, even when a test expects it. An impossible edge indicates model drift. Correct its source mapping and rerun. A clean result covers only the stated bounds.

The first failure can stop graph exploration. For complete reachability and independent diagnostics, also run a scratch copy with the other properties and deadlock checking, then check each mutation against its own property. Keep those results separate from the unmodified baseline. Inspect every enum value, both crash boundaries, both zero-row outcomes and superseded recovery.

## Keeping the sync commit honest

Compare the covered branches and view with the revision before advancing the sync commit. Have the lead run the original configuration first, then check deadlocks and reachability with `TypeOK` alone if a failure stops exploration. Isolate each strict property with `TypeOK` in scratch. Compare its original trace with the mutated trace and record measurements separately.

Exercise both crash boundaries and both skipped writes. For the strict publication mutation, look for `reserved_zero_row` followed by `Publish`. Distinguish this from the existing final-save conflict.

### Single-line scratch mutations

Apply one `find -> replace` pair at a time to the spec. Match the entire line, including indentation. Keep the properties unchanged.

- `UnavailableHasNoVerdict` — `  ELSE IF history \in {"aborted", "baseline_veto"} THEN {"gate_unavailable"}` -> `  ELSE IF history \in {"aborted", "baseline_veto"} THEN {"gate_quality_veto"}`
- `FreshDecision` — `Unlocked == phase \in {"evaluated", "opening", "interrupted"}` -> `Unlocked == phase \in {"evaluated", "opening", "interrupted", "guarded"}`
- `DecisionAndLedgerAgree` — `  /\ ledger' = "rejected"` -> `  /\ ledger' = ledger`
- `PublicationTrackedOnce` — `  /\ applications' = applications + 1` -> `  /\ applications' = applications + 2`
- `ZeroRowsKeepEvidence` — `  /\ suggestion' = IF write' = "final_ok" THEN "approved" ELSE suggestion` -> `  /\ suggestion' = IF write' = "final_ok" THEN "approved" ELSE "pending"`
- `ZeroRowsNeverPublish` — `  /\ phase' = IF write' = "reserved_ok" THEN "reserved" ELSE "retry"` -> `  /\ phase' = "reserved"`
