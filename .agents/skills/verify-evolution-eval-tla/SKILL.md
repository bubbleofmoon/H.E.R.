---
name: verify-evolution-eval-tla
description: "Model-check HER automatic persona recovery, persona history/undo, playbook evolution, offline evaluation isolation, and disclosure boundaries with TLA+."
---

# Verify evolution, evaluation and disclosure

Sync commit: 99c66fd0

Use this skill when changing publication receipts, persona history, playbook decisions, evaluation admission or disclosure. Measured baseline at `99c66fd0` (WSL TLC 2.19, `CHECK_DEADLOCK TRUE`, all 5 models deadlock-free with 0 unfired `Next` actions; 24/24 isolated holding-invariant mutations caught, 0 missed). All **11 failing invariants and 24 holding invariants** (including five `TypeOK` checks) matched source predictions. Direct Rust representation tests for `DisclosureBoundary` remain separate from this TLC run.

| Model | Strict gen / dist / depth | Full `TypeOK` gen / dist / depth | `NoDeadlock` | `Next` coverage (excl. `Init`) | Holding | Broken (shortest steps) | Mutations |
| --- | --- | --- | --- | --- | --- | --- | --- |
| `AutomaticPersonaRecovery` | 4,745 / 1,589 / 11 | 41,537 / 11,410 / 23 | pass | 23/23 TLC counters (23 named `Next` disjuncts; 22 distinct-producing; `Done` 1,912) | `TypeOK`, `AutomaticPermissionCurrent`, `NoDuplicateRecovery`, `UnavailableReturnsToReview`, `PauseSurvivesFailure`, `ExactRecoveryIdentity`, `NoDeadlock` | `EvidenceAndBaseCurrent` (10) | 6/6 caught |
| `PersonaHistoryAndUndo` | 32 / 24 / 2 | 17,836 / 5,331 / 14 | pass | 21/21 TLC counters (21 named `Next` disjuncts; 20 distinct-producing; `Done` 312) | `TypeOK`, `UndoExactActivation`, `UndoOnce`, `AssignmentIntegrity`, `ProtectedVersionRetention`, `NoDeadlock` | `DamagedLibraryPreserved` (1), `WakeIdentityConsistency` (3) | 5/5 caught |
| `PlaybookEvolution` | 242 / 154 / 6 | 6,763 / 2,918 / 21 | pass | 21/21 TLC counters (21 named `Next` disjuncts; 19 distinct-producing; `SkipImport` 6; `Done` 612) | `TypeOK`, `EditableTierOnly`, `SingleActiveOverride`, `LegacyImportOnce`, `NoDeadlock` | `EvaluatedProposalOnly` (5), `OutcomeAndActivationAgree` (5), `RollbackExactVersion` (12) | 4/4 caught |
| `OfflineEvaluationIsolation` | 97 / 74 / 3 | 12,979 / 3,556 / 19 | pass | 29/29 TLC counters (29 named `Next` disjuncts; 28 distinct-producing; `Done` 120) | `TypeOK`, `SourceImmutable`, `OfflineDestinationsOnly`, `ComparableArms`, `OneUseRegressionReceipt`, `MissingEvidenceIsInconclusive`, `NoDeadlock` | `NoPrematureReveal` (2) | 6/6 caught |
| `DisclosureBoundary` | 49 / 37 / 4 | 18,805 / 7,080 / 19 | pass | 27/27 TLC counters (27 named `Next` disjuncts; 25 distinct-producing; `Release` 1,080; `Done` 218) | `TypeOK`, `RetiredSecretsRemainProtected`, `NoUnsafeReplacement`, `NoDeadlock` | `EndpointBoundCredential` (3), `MaskBeforeTruncation` (3), `NoCrossAudienceDisclosure` (4), `OneAuthorizedCapture` (7) | 3/3 caught |

## How to check a change

1. Compare the affected functions below with the current checkout. Check omitted request fields, writer lifetime, each durable commit and the point where another reader can see it. Revise the abstraction and its witnesses together.
2. For each module use its matching `.tla` and `.cfg` with TLC 2.19. Keep the strict configuration intact. Inspect the first counterexample, then check each predicted failure separately in scratch copies to avoid masking other failures.
3. Explore the holding subset in scratch with deadlock checking enabled. Record distinct states, depth, coverage of every `Next` action including `Done`, and unexpected witnesses. Aim for at most 15,000 distinct states per configuration. Split above 25,000 without dropping any action or property. Use the matching `.view.mjs` with /statechart to inspect transitions. Full valuations distinguish states that share a group.
4. Run the isolated mutations below and review the Rust representation tests before claiming coverage. Keep traces, measurements and scratch copies outside the checkout.

Each model checks safety. `Done` permits terminal stuttering. There is no progress assumption. Failed calls without visible effects can stutter. A crash discards local control while preserving committed data. Identities and digests are opaque, distinct values. The models assume functioning transaction isolation, atomic file primitives and stable guarded directories. They do not model adversarial storage changes, clock skew or digest collisions. Independent workflows share a module through a bounded initial choice when their products would add unrelated interleavings.

`verify-persona-approval-tla` owns manual persona approval and consumption of its completed verdict. Shared publication machinery appears here for automatic edits and Undo only. `verify-config-auth-skills-tla` owns caller authorization and Hand skill bundles, including 57 HandSkillPublication. This skill has no Hand publication model. Authorization gates here describe exclusion and renewed permission. These checks use synthetic state only.

## AutomaticPersonaRecovery

Two submitters read one automatic base. One uses a fresh request key, the other omits it. A duplicate key cannot create another verifying row. A repeated unkeyed submission is a separate proposal. Both may evaluate, but this bound ends new publication after one candidate replacement. The second version may be inactive. `row` also records local preparation before insertion. `gate` holds the independent verdict. Relevant budget, part, group and fresh authority checks are represented by successful writer admission, review or a pause. The writer excludes library edits from admission through finalization. A crash can interrupt the guarded phase on either side of receipt seeding, the reservation, the visible replacement or recovery sync. A lost reply after finalization leaves the final row intact.

- **TypeOK** checks the two row identities, verdicts, writer phases, receipts, pause history and counters. An invalid state could hide a stranded claim.
- **AutomaticPermissionCurrent** checks permission at replacement. A later change must not authorize an edit after withdrawal.
- **EvidenceAndBaseCurrent** requires the evaluated row, its attributed evidence and unchanged selection at publication. Otherwise another conversation's speech could justify an edit.
- **NoDuplicateRecovery** counts every activation by proposal across retries. Reconciliation must never apply the same edit twice.
- **UnavailableReturnsToReview** keeps an error in recoverable verification or review with zero applications. A missing measurement cannot approve the proposal.
- **PauseSurvivesFailure** compares the durable pause with its raise and explicit resume history. A failed or unrelated rules write must not resume automation.
- **ExactRecoveryIdentity** matches the displayed proposal and phase to the current row. A stale recovery must not settle another evaluation.

**Expected failure** — `EvidenceAndBaseCurrent`. Verify an untagged own message from a second conversation for proposal 1. Pass the checker and gate. Reassign that conversation before `TakeWriter`. The submitting conversation and base still match. `Seed`, `Reserve` and `Publish` can succeed even though the evidence would now fail attribution. A stamped message on proposal 2 remains attributable. The strict property asks for current attribution in addition to the persisted proposal snapshot.

### Source anchors

- `her/src/persona_suggestions.rs` — `mutate_suggestion_queue` 33–46, `evidence_belongs_to_persona` 339–356, `verify_evidence_messages` 633–699 and `submit_from_tool_with_route` 947–959, 989–1059, 1199–1244, 1318–1371 and 1454–1528. Evidence and checker snapshots precede settlement. Gate errors hand back the exact verifying row. `update_auto_rules` 1762–1797 saves rules first and only clears the pause on `resume: true` in another transaction.
- `her/src/persona_suggestions/automatic.rs` — `settle` 25–222 checks effective assignment, selection, active record, edit rules, budget, rejection and limits. A veto stores an inactive version. `hand_to_review` 227–248, `recovery_id` 250–257, `recover_automatic` 262–291 and `resume` 295–323 distinguish the mandatory ID and digest from the optional request key.
- `her/src/persona_suggestions/manual.rs` — `display_pending` 41–51, `require_exact` 53–63, `finalize` 65–75, `recover` 79–96, `recover_tx` 98–198, `require_current` 280–297 and `publish_decision` 345–406. `ReadRecovery` saves the independently verified row identity. Directory sync precedes the recovery transaction, which compares the exact row again. A prior receipt returns an unpublished automatic claim to review. A matching new receipt finishes the ledger without another replacement.
- `her/src/evolution_store.rs` — `prune_suggestions_in_tx` 2038–2079, `ManualDecisions::commit` 2303–2315, `decision_digest` 2317, `require_new_application_tx` 2427–2437, `insert_new_suggestion_tx` 2439–2453 and `clear_persona_auto_paused_tx` 2550–2560. Both modeled rows fit below the pruning limit.
- `her/src/persona.rs` — `LibraryWriter::publish` 238–245, `with_library_writer` 250–288, `reassigned_floor` 1146–1160, `update_auto_rules` 1201–1249 and `append_candidate` 1253–1297. Authority, process mutex and file lock span the publication protocol.
- `her-ui/src/pages/persona/PersonaSuggestionsTab.tsx` — `handleRecovery` 324–347 checks view and session freshness and returns the displayed recovery ID.

## PersonaHistoryAndUndo

Explore two related histories. The first can race a conversation switch to an already approved B. It starts after acceptance with version 2 active over 1, an optional draft 3, one rejection of a different pending item, one selection, one Undo and one restart. A filler represents the oldest expendable item at the real 50-version limit. `allVersions` and `allUndos` survive pruning and reconciliation. The second creates and approves B beside A, then changes the default or one override, including clearing it. Distinct primary names may share a wake alias. A logged exclusion starts present and another trigger keeps wake possible. The damage cases distinguish unreadable stores from a parseable object with a malformed prompt entry.

- **TypeOK** checks versions, assignments, receipt phases, wake observations and damage cases. Bad encodings could make a retry or refusal unreachable.
- **UndoExactActivation** requires the reviewed application and a live activation proof, including on same-version reselection. A stale Undo could reverse a later choice.
- **UndoOnce** counts every restoration and requires exactly one for a completed reversal. A lost response must not roll back again.
- **AssignmentIntegrity** requires each assigned default and override to have an eligible persona. A draft must not become the conversation identity.
- **ProtectedVersionRetention** retains the active version, its immediate predecessor when required and the newest draft. Pruning could otherwise destroy recovery.
- **WakeIdentityConsistency** forbids a view combining B's names with A's dropped alias. The wrong exclusion can silence a valid wake word.
- **DamagedLibraryPreserved** forbids ordinary edits from overwriting damaged persona or prompt storage. Silent loss can remove an unrelated conversation's prompt.

**Expected failures**

- `WakeIdentityConsistency` — `Create`, `Approve` and `Assign` switch to B. `ReadWords` and `ReadNames` can run before `ClearDrops`, or after `StopAfterSwitch`. The social view also permits a read straddling the assignment. Undoing a logged removal checks membership without checking the persona generation.
- `DamagedLibraryPreserved` — `EditDamaged` on `invalidEntry` saves another prompt. A non-string text in an otherwise valid object is dropped on load and absent from the rewritten object. Unreadable files and bad top-level shapes are refused. This strict preservation rule includes malformed entries that Rust intentionally ignores.

### Source anchors

- `her/src/persona.rs` — `has_valid_library_shape` 93–98, `active_wake_names` 100, `decode_library` 206–215, `mutate` 290–296, `settle` 473–487, `prune` 491–503, `create` 551–562, `update` 564–584 and `approve` 587–617. A core change creates a draft. Approval calls `select_version` 1300–1307 even on reselection. `activation_proof` 1319–1338, `record_activation` 1340–1346 and `undo_target` 1348–1362 bind both approved versions, application, identity and available predecessor name.
- `her/src/persona.rs` — `assign` 660–758 publishes before the social gate. `apply_assignment` 790–806, `clear_switched_drop_names` 848–878, `approved_identity` 889–893 and `wake_names` 1087 separate the effective selection, exclusions and rendered names.
- `her/src/persona_suggestions.rs` — `reject` 1739, `undo` 1749–1758 and `undo_from_body` 1811–1823. The command and body both require the application identity. `her/src/persona_suggestions/manual.rs` — `reject` 520–558 commits an exact pending row and outcome. `her/src/persona_suggestions/undo.rs` — `verify_claim` 122–144 and `apply` 157–240 reuse the writer, receipt and transaction sequence above. Completed retries read the recorded decision.
- `her/src/wake_words.rs` — `record` 110–116, `undo` 124–162 and `view` 166–177. `her/src/social_state.rs` — `undo_wake_words_locked` 3327–3348 guards the social write. `her/src/initial_prompts.rs` — `load` 96–130, `set` 143–173 and `write` 175–183 distinguish the writable flag from per-entry normalization.

## PlaybookEvolution

One legacy proposal and one new candidate compete for the same target. Choose Digest or a settings-backed prompt. Each ID includes immutable target and text. The legacy input may be pending with a failed gate summary or an unsupported target. Import and its marker commit together. A restart before rename reads the marker. Each candidate has one approval and rollback attempt. Rejection can race the unlocked approval check. `previous` records the actual prior text. `aligned` tracks the text implied by recorded outcomes. `allImports` and `allWrites` survive interruption, rollback and compensation. The pair fits below proposal retention limits.

- **TypeOK** checks lifecycle states, candidate IDs, ownership, prior texts and ledger sets. Confusing a synthetic rollback owner with a proposal can hide stale writes.
- **EditableTierOnly** restricts every activation to an editable target. Unsupported edits could change protected behavior.
- **EvaluatedProposalOnly** requires a passing proposal evaluation and an independent approval recheck for the exact text. A failed proposal must not become active.
- **SingleActiveOverride** allows at most one Digest override. Competing approvals must not leave conflicting live prompts.
- **OutcomeAndActivationAgree** compares active text with recorded decisions and proposal statuses at each commit. The ledger must explain what users receive.
- **RollbackExactVersion** forbids rollback or compensation from replacing a superseding edit. A stale owner action could discard unrelated work.
- **LegacyImportOnce** permits at most one committed import and ties it to its marker. Retrying a failed rename must not duplicate history.

**Expected failures**

- `EvaluatedProposalOnly` — import a structurally valid pending proposal with a failed critic summary and otherwise safe text. `ReadApproval` and `Recheck` pass, then `ApproveDigest` activates it. The imported summary is copied without requiring a previous pass. This witness assumes inconsistent legacy data. A newly vetoed proposal is stored rejected.
- `OutcomeAndActivationAgree` — `WriteSetting` changes the live prompt before `RecordSetting`. A crash or concurrent rejection can leave the split visible. Digest also permits approving 1 then 2, rolling back superseded 1 and then restoring 1's text under a synthetic owner when rolling back 2.
- `RollbackExactVersion` — approve settings 1 then 2. `ReadRollback` and `RollbackSetting` for 1 overwrite 2. The recorded revision is not a write precondition. Error compensation can also overwrite a later write.

### Source anchors

- `her/src/console_playbook.rs` — `route` 24–53 dispatches the owner decisions. `her/src/playbook.rs` — `is_tier2_editable_target` 218, `check_real_eval_egress` 324–343, `record_refusal_and_ledger` 346, `propose` 521–603 and 725–807. Real evaluation is the default origin. `evaluateWithModel` defaults on and may be disabled with supplied text.
- `her/src/regression_gate/mod.rs` — `evaluate_playbook` 557–583. `her/src/regression_gate/scoring.rs` — `build_playbook_outcome` 1156–1239 includes change, critic, cost and safety results. `her/src/playbook.rs` — `approve` 865–1044 rechecks Layer 1 and leakage with no critic. `reject` 1047–1103 rechecks pending status. `rollback` 1107–1265 matches the Digest owner, while settings use a separate write and best-effort compensation.
- `her/src/evolution_store.rs` — `resolve_legacy_proposal` 537–593, `parse_legacy_bundle` 778 and 828–848, `ensure_imported_at_root` 883–1002 and `import_legacy_if_present` 1006. The import mutex spans database work and rename. `with_write_tx_at_root` 1022–1034, `create_playbook_proposal_with_ledger` 1888–1903, `mutate_playbook_with_ledger` 1920–1925 and `save_active_digest_tx` 1965–1977 define transaction boundaries.

## OfflineEvaluationIsolation

One branch admits paired replay with one possible external source replacement, one sampled buffer, two disposable arms and optional private output. A frozen image denotes the copied bundle. The individual source files need not have existed together at one instant. The arms intentionally differ in ranking and may use separate local resources. Path checks assume stable directories between final check and hard link. A second branch interleaves independent local endpoint admission, a blind session and two consumers of copies of one receipt on the same host. The evaluation session database and calibration directories are writable work products. Original evidence means the source inputs to replay. A scenario can be complete, missing, or incomplete with an independent veto in either branch.

- **TypeOK** checks images, stages, destinations, audiences and consumer identities. Invalid sentinels could make absent evidence look measured.
- **SourceImmutable** keeps replay writes out of original inputs and requires a rechecked private sample destination. Changing original evidence would invalidate future comparisons.
- **OfflineDestinationsOnly** admits only isolated shadow or local destinations. An accidental live model or delivery path could transmit private data.
- **ComparableArms** requires matching ordered history, verified labels, frozen evidence and both floor checks before reporting. A comparison across different inputs could reward a regression.
- **NoPrematureReveal** requires a vote before exposing candidate identities. Early disclosure can bias the choice and close voting.
- **OneUseRegressionReceipt** requires an independently verified copy, a local claim and at most one shared consumption. Competing output directories must not permit repeat trials.
- **MissingEvidenceIsInconclusive** permits success only with complete observations. An unavailable scenario cannot inflate the score. Independent vetoes can still reject.

**Expected failure** — `NoPrematureReveal`. `CreateBlind` followed directly by `Reveal` exposes the mapping and labels with no vote. The stored winner can be unvoted. Subsequent voting is rejected.

### Source anchors

- `her/src/eval/mod.rs` — `validate_local_endpoint` 26–29, `validate_eval_root` 32–48, `load_effective_config_readonly` 68–98 and `validate_offline_rows` 121–141. Local endpoint admission is separate from shadow replay.
- `her/src/eval/shadow.rs` — `ensure_safe_output_path` 499–512, `write_spot_sample` 617–638, `validate_immutable_shadow_floors` 641–680, `prepare_disposable_config` 950–991, `freeze_source_data_snapshot` 1013–1075, `run_arm_in_root` 1519–1575 and `run_shadow` 2050–2135. The single run shares isolation and private output rules. The paired run always requires the stricter minimum turn floor.
- `her/src/eval/shadow_paired.rs` — `load_and_validate_gold_labels` 241–312 validates checksum and order. `check_arm_floors` 616 and calls 734–735 check both reports. `run_paired_shadow` 825–961 reuses the selected history and frozen source. An optional replay label does not replace the input digests.
- `her/src/eval/ab.rs` — `public_view` 115–147, `create_session` 222–273, `vote_session` 275–293 and `reveal_session` 295–313 separate hidden identity, decision and disclosure.
- `her-memory/src/calibration.rs` — `claim_phase_file` 538–564, `run_development_freeze` 1379–1406 and 1522–1525, `verify_development_receipt` 1544–1583, `claim_consumed_receipt` 1989–2017, `run_regression_from_receipt_with_ledger` 2019–2046 and `run_regression_from_receipt` 2108–2125. Receipt publication follows grid and timings. Independent verification precedes exclusive directory and digest claims. The ordinary wrapper selects the host ledger. Interrupted claims remain consumed.
- `her/src/faithfulness.rs` — `run_single_scenario` 1200 and 1584–1601, `CaseAssessment::unfinished` 1605 and `finish_assessment` 1830–1879 distinguish unavailable results from vetoes.

## DisclosureBoundary

A public diagnostic stream runs alongside one of three audiences, operator, model or private capture. There are two endpoints, one rotation between two secret generations and two competing capture processes for one arming. The operator reviews an endpoint before a competing update. A historical field can contain the future secret. The store scrubs it and remembers both generations. `allEvents` records every emitted line through repeat collapse and compaction. `allCaptures` survives file deletion. The model abstracts strings to span ordering and the outcome of the denied-edge comparison. It does not prove UTF-8 offsets, normalization, hash scanning, filesystem durability or every possible text transformation.

- **TypeOK** checks endpoints, generations, projection states, writers and capture progress. An invalid sentinel could confuse a missing proof with a successful check.
- **EndpointBoundCredential** requires the committed binding to equal the destination reviewed by the writer. A competing change could direct a key to an unintended service.
- **RetiredSecretsRemainProtected** requires the retired generation to remain covered and absent from protected history. Rotation must not uncover older values.
- **MaskBeforeTruncation** requires complete masking before splitting, formatting or clipping. Partial source fragments can disclose protected text.
- **OneAuthorizedCapture** permits one creation for the matching route while the claim remains live. A delayed writer must not capture after expiry or disarm.
- **NoCrossAudienceDisclosure** confines full requests to the private file, keeps sweep reports structural, and requires protected operator, diagnostic and model projections. A fragment on the wrong surface can disclose private content.
- **NoUnsafeReplacement** requires a risky match to survive unchanged. Introducing a new visible denied term can defeat the text policy.

**Expected failures**

- `EndpointBoundCredential` — `Inspect` endpoint 1, `Redirect` to 2, then `Rotate` with `expectedEndpoint` omitted. Even a current key revision does not bind the endpoint row. The store binds to its newly resolved endpoint. The strict rule compares with the earlier reviewed destination.
- `MaskBeforeTruncation` and `NoCrossAudienceDisclosure` — `CheckPolicy`, `Ranges` with `lateFirst` and a safe marker, then `Replace` and `Remask`. A later contiguous shape is visited before an earlier wrapped known token. The prefix undergoes blacklist replacement inside that token. The cursor has already passed the earlier range and final whole-token masking cannot recognize the split value. This is a source-derived helper witness, pending direct Rust confirmation.
- `OneAuthorizedCapture` — `Arm`, matching `Offer`, `Precheck`, `Claim`, `Judge`, `Expire`, `CreateFile`. The worker uses the offer timestamp. Alternatively remove the claim with `Disarm` after judgment. Creation precedes `CheckClaim` and possible removal. The strict property checks visibility at creation even if cleanup succeeds.

### Source anchors and representation checks

- `her/src/console_settings.rs` — `expected_revision` 153–169 and `set` 171–222 allow both expectations to be omitted. `her/src/settings/store/edit_revision.rs` — `token` 11–20 and `check` 92–100 cover the edited key. `her/src/settings/store.rs` — `resolve_model_binding` 2021–2055, `read_endpoint_write_guard` 2771–2810, `write_store` 2965–3045 and `store` 4060–4195 resolve and compare within the write protocol. `scrub_endpoint_in_tx` 3732, `record_known_secret_hashes` 3853 and `scrub_routes_for_secret` 3912 cover stored and audit values. Post-commit cleanup is separate. `her/src/settings/tests/secrets.rs` 1138–1167 exercises conflict and omitted binding.
- `her/src/upstream_capture.rs` — `offer` 124–126, `snapshot` 165–181, `start_writer` 183–205, `persist` 220–262, `write_claimed` 272–286 and `capture_record` 289–297 separate offer time, per-process exclusion, rename, claimed-file verification, exclusive creation and subsequent presence check. `sweep` 312, `check` 365, `arm` 394, `disarm` 459 and `sweep_capture` 475 limit the report and govern removal. Oversized requests yield size only.
- `her/src/activity.rs` — `session_token_ranges` 42–80 maps compact matches to original UTF-8 byte boundaries. `mask_ranges` 83–102 sorts and merges overlaps while preserving adjacent masks. `mask_json_session_tokens` 106, `mask_log_text` 122, `redacted_preview` 169 and `redact` 221 cover recursive keys and strings, decoded literals and full-source masking. `hotfix128_fix2_known_tokens_allow_debug_and_json_breaks` 309–325 includes multibyte text around an escaped break. `hotfix128_fix1_json_previews_mask_strings_without_reinterpreting_other_text` 330 and `hotfix128_fix1_all_diagnostic_prefix_limits_mask_complete_sources` 358–379 check numeric lexemes, unchanged input and limits 40, 80, 200, 300 and 400.
- `her/src/model_view.rs` — `with_blacklist_checked` 290, `with_blacklist_snapshot` 319, `redact_snapshot_with_instructions` 383, `redact_tokens_then_blacklist` 515–536 and `redact_occurrences` 571–613. `her/src/harness.rs` — `finalize_model_messages_with_expected` 4438–4497 checks an optional view and passes assistant text to the token-first helper. The helper consumes ranges directly. The separate `mask_ranges` sort does not order this loop. Tests `redaction_marks_original_spans_without_joining_former_neighbors` 1103, `redaction_preserves_denied_term_edges_without_refusing_other_matches` 1112, `redaction_preserves_denied_term_edges_across_homoglyphs_and_splits` 1128 and `snapshot_redaction_preserves_the_prompt_and_structural_fields` 1138 in `her/src/model_view.rs` check Han text, zero-width runs, confusables and packet boundaries.
- `her/src/model_text_policy.rs` — `denied_terms` 23, `StripRightContext::at` 93 and `replacement_adds_denied_term` 111–156 compare source spans around a marker with bounded context. `denied_term_policy_catches_homoglyphs_nfkc_zero_width_and_split_letters` 914, `replacement_adds_denied_term_keeps_context_across_split_separators` 974 and `t260_denied_term_policy_catches_zero_width_splits_next_to_compatibility_folded_chars` 996 cover split and folded forms.
- `her/src/harness/routes.rs` — `redact_credentials_and_hashes` 700–713 and `retired_credential_ranges` 723–761 scan byte lengths at character starts and check each slice. `her/src/harness/store/verbatim/tests.rs` — `verbatim_overlapping_current_and_retired_values_hide_the_entire_original_span` 449–483 checks both overlap directions and a second masking rule. `her/src/run_record.rs` — `sanitize_reason` 126–144, `record` 358–419, `flush_locked` 432 and `compact_if_needed` 477 reuse sanitized templates and retain parseable lines. `reasons_are_redacted_scrubbed_and_cut` 730 checks the reason path.

For the direct Rust pass, exercise the named tests and compare both range orders, adjacent and overlapping spans, literal and escaped breaks, multibyte neighbors and cuts just inside and outside each span. Check output fragments as well as complete tokens. The listed tests cover individual cases. They do not establish the combined out-of-order witness or every byte boundary.

## Scratch mutations

There are 24 holding checks to challenge and 11 strict failures to reproduce using the witnesses above. For each holding check, start with a fresh scratch copy, apply the single literal substitution on its line and check the named invariant in isolation. Keep the original strict configuration for baseline runs. A missed mutation needs investigation.

### AutomaticPersonaRecovery

- `TypeOK` — `allApplied = [i \in P |-> 0]` -> `allApplied = [i \in P |-> 3]`
- `AutomaticPermissionCurrent` — `(base # "off")` -> `TRUE`
- `NoDuplicateRecovery` — `allApplied' = allApplied` -> `allApplied' = [allApplied EXCEPT ![i] = @ + (IF receipt = i THEN 1 ELSE 0)]`
- `UnavailableReturnsToReview` — `![i] = ("review")` -> `![i] = "applied"`
- `PauseSurvivesFailure` — `pause' = TRUE` -> `pause' = FALSE`
- `ExactRecoveryIdentity` — `(reviewed = <<i,row[i]>>)` -> `reviewed[2] = row[i]`

### PersonaHistoryAndUndo

- `TypeOK` — `allUndos = 0` -> `allUndos = 3`
- `UndoExactActivation` — `expected = "same" /\ proof` -> `proof`
- `UndoOnce` — `allUndos' = (allUndos)` -> `allUndos' = allUndos + 1`
- `AssignmentIntegrity` — `(Valid(p))` -> `TRUE`
- `ProtectedVersionRetention` — `\ {Victim}` -> `\ {1}`

### PlaybookEvolution

- `TypeOK` — `owner = 0` -> `owner = 4`
- `EditableTierOnly` — `(Allowed(i))` -> `TRUE`
- `SingleActiveOverride` — `active' = ({i})` -> `active' = active \cup {i}`
- `LegacyImportOnce` — `boot = "read" /\ ~marked` -> `boot = "read"`

### OfflineEvaluationIsolation

- `TypeOK` — `history = 0` -> `history = 3`
- `SourceImmutable` — `writes \cup {"candidate"}` -> `writes \cup {"input"}`
- `OfflineDestinationsOnly` — `destination' = "shadow"` -> `destination' = "live"`
- `ComparableArms` — `![2] = <<history,frozen>>` -> `![2] = <<history,source>>`
- `OneUseRegressionReceipt` — `i \in local /\ marker = 0` -> `i \in local /\ Len(allRuns) < 2`
- `MissingEvidenceIsInconclusive` — `"missing" -> "unavailable"` -> `"missing" -> "passed"`

### DisclosureBoundary

- `TypeOK` — `bound = 0` -> `bound = 3`
- `RetiredSecretsRemainProtected` — `hashes' = hashes \cup {1,2}` -> `hashes' = {2}`
- `NoUnsafeReplacement` — `replaced' = ~risk` -> `replaced' = TRUE`
