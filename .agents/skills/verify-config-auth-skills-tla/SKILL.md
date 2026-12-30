---
name: verify-config-auth-skills-tla
description: "Model-check HER settings migration/transactions, configuration audit undo, console auth/token rotation, and Hand skill bundle publication with TLA+."
---

# Verify HER configuration, console authority and Hand publication

Sync commit: 623923d6

Use this skill when changing ownership of a setting, publication order, authentication gates, or the meaning of an approval. Each model asks which writes are already visible when another caller arrives or the current caller stops.

## Running and interpreting results

Use `/statechart` with each model under `model/` and its matching configuration and view. Use TLC 2.19. The six headings below are the file stems. Keep the strict configurations intact. If an early violation masks later traces, use scratch copies to check each property separately and explore the full graph with just `TypeOK` and deadlock checking. Record distinct states, depth, deadlocks, unfired actions, failing traces and mutation results for each run. Aim for at most 15,000 distinct states per model. Split initial profiles if a measurement exceeds 25,000.

Measured baseline at `623923d6` (WSL TLC 2.19, `CHECK_DEADLOCK TRUE`, all 6 models deadlock-free with 0 unfired `Next` actions; 31/31 isolated holding-invariant mutations caught, 0 missed):

| Model | Strict gen / dist / depth | Full `TypeOK` gen / dist / depth | `NoDeadlock` | `Next` coverage (excl. `Init`) | Holding | Broken (shortest steps) | Mutations |
| --- | --- | --- | --- | --- | --- | --- | --- |
| `SettingsBootstrapMigration` | 3,120 / 1,494 / 16 | 3,120 / 1,494 / 16 | pass | 16/16 non-`Done` + `Done` (138) | 7/7 hold | none | 7/7 caught |
| `SettingsTransactions` | 852 / 559 / 9 | 2,178 / 1,269 / 12 | pass | 12/12 `Next` (9 distinct-producing; `Reject` 40, `RefuseUndo` 192; `Done` 386) | `TypeOK`, `NoRevisionABA`, `AtomicTimingTriple`, `AuditMatchesValue`, `ScopedOverrideIntegrity`, `UndoRejectsSupersession`, `NoDeadlock` | `CompareInsideCommit` (8) | 6/6 caught |
| `ConfigurationAuditUndo` | 387 / 304 / 5 | 1,016 / 654 / 9 | pass | 15/15 non-`Done` + `Done` (258) | `TypeOK`, `RegistryOwnershipPreserved`, `NoPartialSuccessClaim`, `CompensationPreservesConcurrentWork`, `SensitiveHistoryExcluded`, `NoDeadlock` | `ExactUndoTarget` (4) | 5/5 caught |
| `ConsoleAuthentication` | 84 / 64 / 3 | 200 / 128 / 9 | pass | 19/19 non-`Done` + `Done` (55) | `TypeOK`, `SingleInitialAdministrator`, `CurrentChallengeOnly`, `RevocationDominates`, `PasswordAndSessionAtomicity`, `BrowserBoundary`, `NoDeadlock` | `ThrottlePersists` (2) | 6/6 caught |
| `ConsoleAuthorityRotation` | 619 / 443 / 9 | 793 / 517 / 10 | pass | 30/30 `Next` (28 distinct-producing; `RepairConfig` 12; `Done` 154) | `TypeOK`, `RotationRecoverable`, `GrantIssuerCurrent`, `RouteAuthoritySeparation`, `NoUnverifiedCredentialTransmission`, `NoDeadlock` | `RestoreInvalidatesPriorProofs` (8), `WriterRecheck` (8) | 5/5 caught |
| `HandSkillPublication` | 16 / 14 / 3 | 664 / 284 / 13 | pass | 16/16 non-`Done` + `Done` (73) | `TypeOK`, `CheckedUnderLock`, `NoDeadlock` | `CoherentPublishedBundle` (2), `LedgerMatchesFiles` (3), `RecoverableInterruption` (3), `RollbackRestoresWholeBundle` (3), `RetiredScriptsUnavailable` (8), `ExactReviewedBundle` (11) | 2/2 caught |

A strict counterexample can expose a difference between the desired contract and intentional product behavior. Confirm the concrete witness before classifying the impact.

Each transition projects one call, gate acquisition or release, SQL transaction, individual filesystem operation, or environmental event. A phase carries the lock position and staged work. Only the specified writers contend. Successful atomic replacements are visible immediately, and an uncommitted transaction disappears on interruption. Digest equality represents exact identity. No raw credentials, real services, wall-clock waits, probability claims or fairness assumptions are needed. A terminal refusal or crash can stutter via `Done`. This checks safety over finite executions, including unresolved failures. It cannot establish eventual recovery.

For **each of the six models**, `TypeOK` must hold. It checks the declared phases, identities, counters, flags and bounded data shapes. An impossible valuation could hide a missing guard or create an artificial failure. Other properties are expected to hold unless marked **break**.

## SettingsBootstrapMigration

Two startup calls share the configuration gate. A waiting caller can arrive with a stale indication that work is needed. It rebuilds the plan under the gate. The authority gate spans publication, while the store gate covers open, seed and commit and is released before the final config replacement. `Prepare` stages the eligible keys before the private copy is published and verified. Only `CommitRows` makes them durable. A retry checks known keys and counts only fresh seed effects.

Use schema 0 (fresh or absent), 1 and 2. Opening creates version 1. A conversation write owns the upgrade to 2. The inputs cover an empty bootstrap, two accepted keys, a refused fallback and an existing unbound policy. Each key stands for one normalized value. The legacy path commits the requirement, registers a marker and publishes its separate binding. Unused marker rows are projected to presence. One live or archive observation may occur on either side of any replacement. Loss or substitution happens after a binding exists, between attempts or at the end. The read projection assumes a stable input pair for that call. Restore owns live replacement and migration deferral. Memory migration, sidecar repair, new schema versions and secret processing are outside this model.

- `OriginalPreserved` requires a verified private copy before stripping any key. Otherwise the original bytes may be lost.
- `CommitBeforeStrip` checks the rows present at file replacement. A missing row would silently drop a setting even if the database later recovered.
- `RequiredStoreBinding` refuses missing or foreign markers and incomplete required-policy archives. Accepting one could enable permissive defaults.
- `IdempotentStartup` bounds seed effects and preserves effective values across retries. Duplicate history or changed policy would make startup order observable.
- `ReadOnlyMeansReadOnly` compares schema, rows and markers across inspection. A reader that creates or repairs state could conceal an outage.

Source map

- `her/src/runtime.rs` — `load_config_document` 1621, `read_config_document` 1689, `migrate_settings_from_config_json` 1720–1732.
- `her/src/settings/store/migration.rs` — `require_binding` 43, `verify_archive_store` 67, `require_live_store` 95, `bind_policy_store` 119–133, `preserve_original` 160–179, `plan` 215, `migrate_settings_under_config_gate` 250. Authority and store gates start at 270 and 272. Seed at 294 precedes the private copy at 320, registration at 321, SQL commit at 324 and file write at 331.
- `her/src/settings/store.rs` — `overlay_checked_inner` 269, `inspect_attempt` 963, `read_snapshot_tx` 1046, `open_for_write` 2532–2584, `seed` 2634 (existing row or audit at 2682–2690), `write_config` 2873, `write_store` 2965, `migrate_store_v2` 3215, `migrate` 3223.

## SettingsTransactions

Two writers and one undo request serialize on the configuration gate. Writer two may snapshot before the first commit. A busy writer or an aborted SQL transaction publishes nothing. The configuration selects disjoint initial profiles. For separate scratch runs set `Profiles` to `{"global","switch","route"}` for ordinary edits and `{"timing"}` for the schedule. The shipped configuration covers their union.

Use one key per ordinary trace, initially absent, two editing revisions and a fresh audit identity on undo. The count of committed edits abstracts the scoped token including the latest audit ID and request ID. Global reset stores a default, switch reset removes a row and route reset stores JSON null. Assume a canonical admitted conversation and valid stored values. The schedule profile projects each changed batch to one history vector with a writer identity. Both valid batches change all three keys. The undo target is the digest row alone. Schedule saves compare effective timing and validate the complete candidate under the outer gate before opening the immediate transaction. Timing undo compares the triple again inside its transaction. The unrelated ordered-window checks in `validate_timing` do not enforce the daily-job gap. Excludes browser drafts, access repair, secrets and file cleanup on a global removal.

- **Break** — `CompareInsideCommit` requires a matching ordinary edit identity at commit. Because ordinary writes permit omitting the expected revision (`her/src/console_settings.rs:153–155,286–290`, `her/src/settings/store.rs:3003–3005,4078–4079`, `docs/agents/social-state.md:18–19`), a second writer can take an early snapshot, omit the precondition, and overwrite the first writer's commit in 8 steps (`Snapshot -> EarlyRead -> Acquire -> Edit -> Advance -> Snapshot -> Acquire -> Edit`).
- `NoRevisionABA` keeps edit identity advancing even when undo restores absence or the former value. Otherwise an obsolete draft could look current.
- `AtomicTimingTriple` requires the entire intended vector, a circular gap of at least 30 minutes and a distinct check minute modulo 30. A partial update could collide with another heavy job.
- `AuditMatchesValue` checks the previous value, committed value and writer of every change as it becomes visible. Incorrect history would misattribute edits or restore the wrong value.
- `ScopedOverrideIntegrity` preserves the selected override, including absent versus explicit null. Confusing them could reactivate an inherited route.
- `UndoRejectsSupersession` requires the last applicable audit entry. Reversing an older entry could discard another writer's work.

Source map

- `her/src/console_settings.rs` — `set` 171, `schedule` 233–261, `reset` 276, `undo` 310 (optional expected revision parsing at 153–155,286–290). `her/src/config_tx.rs` — `commit_setting_write` 843.
- `her/src/settings/store.rs` — `validate_timing` 460, `write_store` 2965 (immediate transaction 3000, revision 3004, seed 3010, commit 3028), `record_with_request` 3397, `apply_checked` 3544, `check_expected_timing` 3561, `check_expected_timing_in_transaction` 3599, `store` 4060, `reset_checked` 4264, `undo_with_timing` 4315, `apply_schedule` 4781, `store_batch` 4813–4879. `her/src/settings/registry/schedule.rs` — `check_schedule` 148–163.
- `her/src/settings/store/edit_revision.rs` — `token` 11, `snapshot` 36, `conversations` 50, `check` 92, `check_edit` 103.
- `her/src/settings/store/conversation.rs` — `revision_if_allowed` 267 concerns learning eligibility. Editing uses `record_change` 349 and `edit_conversation` 423. `apply_conversation` 460 and `reset_conversation` 472 are test wrappers. See `undo_entry` 490 and the separate access cleanup `clear_unadmitted` 567.

## ConfigurationAuditUndo

Use two documents (config and role map), one file spelling of a registry member, one SQL row, two cooperating editors and one version-two receipt. Page save commits settings before writing the file. Undo validates the backups first. The restore lease, interaction lock and social gate protect target selection. Transport authority spans the ordered file attempts, policy transaction and reverse compensation. A sync error may follow a replacement, so compensation includes the last attempted target. An uncertain store probe prevents rollback. Cleanup failure can return an error after a complete publication.

The receipt selects an existing prior policy value. The direct revision, request and predecessor checks stand for the one-entry case. The model excludes chained prior undos, legacy digest compatibility, registry deletions inside policy undo, unconstrained external editors, and access revocation repair. Redaction covers known protected config pointers and the fields in the undo success report. Role data is assumed free of credentials. Audit logging projects the config diff captured by the writer.

- `RegistryOwnershipPreserved` keeps the current file spelling or absence and defers SQL changes to the policy writer. Copying a stale member could override a managed setting.
- **Break** — `ExactUndoTarget` requires matching live targets and the original restoration payload. With `otherJson`, a changed but valid role backup passes `Validate` and `Snapshot`. `WriteConfig` then `WriteRole` can install unrelated contents. The role backup is stored verbatim with a before digest. Validation checks the path and parses JSON without comparing those bytes to that digest. This witness assumes backup corruption after recording.
- `NoPartialSuccessClaim` requires all planned resources at a successful reply. A false success would hide an incomplete repair. Payload authenticity is checked separately.
- `CompensationPreservesConcurrentWork` tracks the second editor's value through rollback. Losing it would erase a legitimate update.
- `SensitiveHistoryExcluded` excludes protected contents from the config backup and undo report. A leak would persist beyond credential rotation.

Source map

- `her/src/config_tx.rs` — `write_selected_config_text` 190, `commit_config_edit` 257, `commit_page_config` 286–345, `commit_security` 600, `PreparedIsolatedUndo::write` 1323 and `rollback` 1341, `commit_audit_undo` 1363, `validate_isolated_audit_backups` 1416–1459, `snapshot_isolated_undo_targets` 1637, `keep_audit_members` 1677, `publish_audit_undo` 1748–1811, `commit_isolated_audit_undo` 1813–1941, `commit_chat_settings` 2220.
- `her/src/settings/store/policy.rs` — `undo_target` 118, `validated_undo` 188, `commit` 243. `her/src/settings/store.rs` — `keep_registry_values` 4679, `console_changes` 4723, `keep_file_members` 4890.
- `her/src/console_front.rs` — `record_config_diff` 1016. `her/src/console.rs` — `audit_snapshot` 9248, `audit_backup_allowed` 9305, `redact_audit_config` 9336, `audit_write` 9354–9449.

## ConsoleAuthentication

Two browser requests, two credential versions, two session IDs and one restore change cover four initial cases. Both setup callers have preliminary proof. The credential and configuration gates serialize the recheck and the immediate transaction. Login reads a challenge before expensive work, then rechecks the hash and throttle under the gates. Browser password change replaces the session in the same transaction. A delayed proof can meet deletion, clock invalidation, idle expiry or a new restore marker.

Clock units are minutes. Counts 3 and 4 are just below threshold 5. The first delay is one minute. A large reversal clamps remaining wait to 15 minutes. The session clock can also reverse past its tolerance or reach the seven-day idle boundary. Restart discards the challenge. The local page case assumes a usable token, an eligible page and no existing admission, with alternative peer, fetch-site and local-password denials. POST contexts distinguish canonical host, origin, fetch metadata, JSON and agent failures. Password derivation, session eviction, cookies, UI state and machine grant issuance are outside the model.

- `SingleInitialAdministrator` permits only one successful initialization. Two winners could leave the owner locked out.
- `CurrentChallengeOnly` checks that the verified credential is still current at issuance. A stale verification could issue access after a password change.
- **Break** — `ThrottlePersists` requires an outstanding password delay to survive unrelated activity. In the local case `Boundary` then `AutoSignIn` clears the saved failures and deadline during the wait. The eligible installing user can sign in without password verification when local password enforcement is off. A later password attempt can then start early. The strict property treats this separate sign-in as unrelated to password failure accounting.
- `RevocationDominates` denies a delayed proof after withdrawal or expiry. Otherwise a queued mutation could reuse a dead session.
- `PasswordAndSessionAtomicity` requires the old session to disappear with the password change and the fresh session to be present on rotation. Partial rotation could preserve unauthorized access.
- `BrowserBoundary` requires the relevant context checks before the request enters authentication. Cross-origin or agent requests could otherwise gain a browser session.

Source map

- `her/src/console_auth.rs` — `check_first_run_proof` 881, `first_run_with_password_work` 907, `auth_first_run_browser` 963, `load_throttled_password_hash` 1019, `auth_login` 1072, `auth_local_browser_auto_sign_in` 1141, `auth_change_password` 1177, `auth_logout` 1232, `revoke_browser_sessions_authorized` 1268.
- `her/src/console_auth/storage.rs` — `write_administrator_password` 127–157, `set_initial_administrator_password_with_session` 172, `reset_auth_state` 236, `throttle_delay_ms` 283, `observe_browser_clock` 437, `live_session` 518, `admit_browser_at` 597, `recheck_browser` 677, `active_throttle_tx` 745, `load_login_challenge` 786, `issue_browser_session` 890 (reset at 907), `record_login_failure` 919, `complete_login` 959, `change_administrator_password` 1005, `revoke_other_browser_sessions` 1180.
- `her/src/console_front.rs` — `browser_denial` 1318, `select_browser` 1372, `auth_first_run_route` 1673, `auth_login_route` 1712, `handle_auth_route` 1977, `eligible_for_local_auto_sign_in` 2275 and installing-user check at 2379.

## ConsoleAuthorityRotation

The rotation and restore profiles use machine and desktop callers. Two token identities, configured and file-only modes, two grants and two issuer generations suffice. Under the credential and social gates rotation revokes browsers, removes grants, publishes intent, replaces the token, replaces config under transport authority and clears intent. Failure with the old config can restore the prior file. Recovery can finish the new pair or recognize the old pair. A lost token with unresolved intent stays unavailable. A crash ends the original request. The delayed writer trace uses an uninterrupted rotation.

Full restore serializes publication with the config, transport and store gates. A holder can present the old bearer again after recovery. A prior in-process request need not survive quiescence. The Windows grant case abstracts verified PID, start time and generation as one issuer identity. The native call checks private file access and peer ownership. WebView URL construction checks the destination, scheme, port and lack of user information. It models attaching a grant, without assuming a native peer check in that helper. The separate route case tests an administrator-only POST against agent, unauthenticated, browser and machine requests. Excludes the full route catalogue, client navigation lifecycle, password mechanics and archive contents.

- `RotationRecoverable` requires a resolved old or new pair whenever the journal clears, or a retained block on ambiguous data. A split pair could expose conflicting credentials.
- `GrantIssuerCurrent` requires a verified current issuer, eligible peer and live grant at the relevant checks. A stale process could otherwise authorize a new desktop session.
- **Break** — `RestoreInvalidatesPriorProofs` demands withdrawal of prior machine and desktop bearers across the restore generation. Choose machine and proposed mode 0. After `RotateGeneration`, `PurgeGrants`, file and config publication and `FinishRestore`, `PresentAgain` can reuse the destination token. Machine proof is digest-only. This stronger requirement conflicts with destination-token retention and could leave an old machine client authorized.
- `RouteAuthoritySeparation` keeps unverified, agent, cross-site and fetch-marked raw credentials out of administrator dispatch. Misclassification could grant privileged writes.
- **Break** — `WriterRecheck` requires current authority when the protected mutation commits. Admit a machine request to reject a pending Hand draft with an existing approved version. Finish a distinct token rotation and run `Writer`. Rejection passes the already admitted context to the evolution transaction without renewing the proof. A withdrawn caller could reject the draft. The settings path checks the proof under the gate.
- `NoUnverifiedCredentialTransmission` requires the applicable native checks or a verified navigation destination. Failure could disclose a local credential to the wrong recipient.

Source map

- `her/src/console_auth.rs` — `rotate_restore_generation` 138, `recheck_desktop` 207, `selected_desktop_proof` 230, `Registry::verified` 325, `current_issuer` 362, `issue` 382, `desktop_sign_in` 443–516, `recheck` 529, `recheck_for_preflight` 539, `admit_explicit_authority` 580, `ensure_credentials_ready` 652, `reconcile_token_rotation` 681, `rotate_console_token` 714–790.
- `her/src/console_front.rs` — `route_policy` 757, `with_authority` 973, `host_denial` 1189, `cross_site_denial` 1245, `admit_selected_request` 1482, `enforce_agent_denials` 2198, `handle_http_request` 2310. `her/src/console.rs` — `handle_console_token_post_tx` 4865, `route_with_caller` 7922 (Hand dispatch 8181–8183).
- `her/src/config_tx.rs` — `rotate_console_token` 584. `her/src/conversation_state.rs` — `acquire_social_state_lock` 2166, `acquire_config_gate` 2279. `her/src/desktop.rs` — `read_private_token` 412, `request_method` 776, `session_url` 824.
- `her/src/runtime.rs` — `effective_console_token` 1606. `her/src/restore.rs` — `finish_recovery` 953, `stage_full_restore` 976 (token choice 1021–1024), `stop_and_replace` 1113 (quiesce 1124, gates 1209–1212, publication 1242–1250).

## HandSkillPublication

Start with approved generation 1 and reviewed proposal 2, or with 2 active for rollback to 1. Generation 3 represents replacement of the pending proposal, with the same script names and different contents. Assume a valid worker proposal that passed composition, pruning and the proposal gate. Approval repeats evaluation before the immediate transaction. `CheckPending` compares the bundle under that lock. Each document and script replacement is independently visible. After attempted retirement the skill row and ledger are staged in order and become durable together. A file error invokes the reverse writer once. A later SQL failure bypasses it. The reader samples the committed active index. Disk coherence is a separate property and does not imply that the index reads or executes loose files.

The cases cover one old and one added script, both documents, a single approval or rollback worker, one index read, an optional competing proposal, interruption after each replacement and rollback failure. Assume the selected row survives pruning. The first-ever approval's best-effort removal path, script execution, probe quality and Codex skill installation are outside this model.

- `CheckedUnderLock` requires a passing gate and an unchanged pending bundle at publication. A race after evaluation could substitute unchecked contents.
- **Break** — `ExactReviewedBundle` additionally requires the proposal the owner saw. `ReplaceDraft` before `Lookup` permits approval of 3 after reviewing 2. The route carries only the ID. The new draft can pass both the gate and the locked comparison.
- **Break** — `CoherentPublishedBundle` requires the visible tree to match a single active approval. `WriteSkill` alone exposes new instructions with old experience and scripts.
- **Break** — `LedgerMatchesFiles` requires agreement at terminal outcomes. Reach `SaveRow` then `SqlError`, or fail commit after `InsertEntry`. SQL rolls back and the new files can persist indefinitely.
- **Break** — `RollbackRestoresWholeBundle` requires complete restoration on compensation and successful owner rollback. Fail the experience write after replacing instructions, then fail the repair of instructions. The previous bundle is incomplete.
- **Break** — `RetiredScriptsUnavailable` requires obsolete scripts to be absent from the published tree. `Retire` may leave the old script in place and still reach `Commit`, leaving an unintended script available on disk.
- **Break** — `RecoverableInterruption` requires a coherent restart or a protocol-defined repair before exposure. Crash after `WriteExperience`. SQL retains the prior approval but no journal or startup reconciliation in this publication path repairs the tree. The old SQL payload can assist manual reconstruction. The strict check gives no credit for hypothetical operator action.

Source map

- `her/src/hand_skills.rs` — `write_skill_bundle_files` 281–322 (instructions 289, experience 296, script 305, ignored deletion 314–319), `run_loopback_probe` 326, `compose_bundle` 415, `prune_skill_bundle` 489, `evaluate_skill_through_gate` 520, `propose_probe_compose` 567 (pending publication 774–821).
- `her/src/hand_skills.rs` — `approve` 907 (lookup 914, gate 929, transaction 948, equality 955, files and compensation 963–975, row 988, ledger 989–1011, closure ends 1013), `remove_skill_bundle_files` 1018, `reject` 1031, `rollback` 1101, `render_active_skill_index` 1191 and `render_active_skill_index_from_records` 1206.
- `her/src/evolution_store.rs` — `with_write_tx_at_root` 1022 (immediate 1029, closure 1031, commit 1032), `mutate_hand_skills_with_ledger` 2845, `load_hand_skill_tx` 2852, `save_hand_skill_tx` 2862. `her/src/regression_gate/mod.rs` — `evaluate_skill` 585. `her/src/console_skills.rs` — `route` 226, approval 251–254 and rejection 255–265.

## Scratch mutations

Use one disposable copy per pair. Each left side occurs exactly once in the named module. Replace that literal substring on its line and check the named invariant in isolation with deadlock checking enabled. For a domain mutation retain `TypeOK`. Restore the original before the next pair. For a predicted break, use the unmodified witness above. Do not weaken the shipped configuration.

### SettingsBootstrapMigration.tla

- `TypeOK`  `run' = 2` -> `run' = 3`
- `OriginalPreserved`  `THEN "end" ELSE "copy"` -> `THEN "end" ELSE "seed"`
- `OriginalPreserved` (verification bypass)  `copy' = TRUE /\ phase' = "verify"` -> `copy' = TRUE /\ phase' = "seed"`
- `CommitBeforeStrip`  `rows' = rows \cup staged` -> `rows' = rows`
- `RequiredStoreBinding`  `check' = IF Matched` -> `check' = IF TRUE`
- `IdempotentStartup`  `Cardinality(Remaining \ rows)` -> `Cardinality(Remaining)`
- `ReadOnlyMeansReadOnly`  `schema' = schema` -> `schema' = 1`

### SettingsTransactions.tla

- `TypeOK`  `writer' = writer + 1` -> `writer' = 4`
- `NoRevisionABA`  `revision' = revision + 1` -> `revision' = 0`
- `AtomicTimingTriple`  `~Valid(draft)` -> `FALSE`
- `AuditMatchesValue`  `<<writer, value, draft>>` -> `<<writer, draft, draft>>`
- `ScopedOverrideIntegrity`  `value' = draft` -> `value' = IF kind = "route" THEN Empty ELSE draft`
- `UndoRejectsSupersession`  `phase = "undo" /\ CanUndo` -> `phase = "undo" /\ target <= Len(history)`

Exercise `CompareInsideCommit` unchanged using the omitted-precondition witness above (to test the supplied-precondition guard itself, restrict `supplied' \in ...` to `{TRUE}` in scratch and replace `Compare == ...` with `Compare == TRUE`).

### ConfigurationAuditUndo.tla

- `TypeOK`  `attempted' = 2` -> `attempted' = 3`
- `RegistryOwnershipPreserved`  `fileMember' = fileMember` -> `fileMember' = 0`
- `NoPartialSuccessClaim`  `phase = "finish"` -> `phase \in {"finish","rollbackRole"}`
- `CompensationPreservesConcurrentWork`  `phase \in Free /\ operation` -> `phase \in (Free \cup {"rollbackConfig"}) /\ operation`
- `SensitiveHistoryExcluded`  `ELSE Fields \ Hidden` -> `ELSE Fields`

Exercise `ExactUndoTarget` unchanged using the traces in the model section.

### ConsoleAuthentication.tla

- `TypeOK`  `clock' = 1` -> `clock' = 2`
- `SingleInitialAdministrator`  `setups' = IF password = 0` -> `setups' = IF TRUE`
- `CurrentChallengeOnly`  `challenge = password /\ clock >= deadline` -> `TRUE /\ clock >= deadline`
- `RevocationDominates`  `clock = 20 /\ ~restored /\ password = 1` -> `clock = 20 /\ password = 1`
- `PasswordAndSessionAtomicity`  `password' = 2 /\ sessions' = {2}` -> `password' = 2 /\ sessions' = {1,2}`
- `BrowserBoundary`  `IF context = "valid" THEN scenario` -> `IF TRUE THEN scenario`

Exercise `ThrottlePersists` unchanged using the traces in the model section.

### ConsoleAuthorityRotation.tla

- `TypeOK`  `generation' = 2` -> `generation' = 3`
- `RotationRecoverable`  `IF config = proposed THEN "clear"` -> `IF TRUE THEN "clear"`
- `GrantIssuerCurrent`  `grants' = IF issuer = 1` -> `grants' = IF TRUE`
- `RouteAuthoritySeparation`  `Admin == caller \in {"browser","machine"}` -> `Admin == TRUE`
- `NoUnverifiedCredentialTransmission`  `sent' = (fault \notin {"peer","destination"})` -> `sent' = TRUE`

Exercise `RestoreInvalidatesPriorProofs`, `WriterRecheck` unchanged using the traces in the model section.

### HandSkillPublication.tla

- `TypeOK`  `reader = 0 /\ reader' = row` -> `reader = 0 /\ reader' = 4`
- `CheckedUnderLock`  `IF pending = selected THEN "skill"` -> `IF TRUE THEN "skill"`

Exercise `ExactReviewedBundle`, `CoherentPublishedBundle`, `LedgerMatchesFiles`, `RollbackRestoresWholeBundle`, `RetiredScriptsUnavailable`, `RecoverableInterruption` unchanged using the traces in the model section.
