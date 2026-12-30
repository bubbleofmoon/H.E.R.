---
name: verify-private-export-tla
description: "Model-check HER offline private evidence export, stripping, public-scan gating, and retry safety with TLA+."
---

# Private evidence export

Sync commit: 799517c8

Use `model/PrivateEvidenceExport.tla` with `model/PrivateEvidenceExport.cfg` to review changes to offline evidence handling. Measured baseline at `799517c8` (WSL TLC 2.19, `CHECK_DEADLOCK TRUE`, deadlock-free with 0 unfired `Next` actions; 3/3 isolated holding-invariant mutations caught, 0 missed). All **7 failures and 3 holds** (including `TypeOK`) reflect the checked-in strict model. No real files or publication services are needed by the model.

| Model | Strict gen / dist / depth | Full `TypeOK` gen / dist / depth | `NoDeadlock` | `Next` coverage (excl. `Init`) | Holding | Broken (shortest steps) | Mutations |
| --- | --- | --- | --- | --- | --- | --- | --- |
| `PrivateEvidenceExport` | 149 / 118 / 4 | 17,210 / 6,744 / 29 | pass | 53/53 TLC counters (53 named `Next` disjuncts; 51 distinct-producing; `CollectWhole` 164; `Done` 2,018) | `TypeOK`, `PublicScanGate`, `RetryPreservesCommit`, `NoDeadlock` | `CompleteSanitizationBeforeRelease` (3), `NoUnapprovedAudienceChange` (3), `ExactReviewedContent` (5), `PrivateKeyHandling` (6), `StripGate` (9), `VerifiedSnapshotOnly` (10), `FailedRunPreservesSources` (10) | 3/3 caught |

## Verification workflow

1. Run the strict configuration first. Check each predicted failure independently in scratch so an earlier witness cannot mask a later one. Compare the first bad transition with the corresponding call below.
2. Explore all three holding checks together in scratch with deadlock checking enabled. Record distinct states, depth, deadlocks and action coverage including `Done`. Aim for 1,500 to 8,000 distinct states and investigate any unfired action. Split above 25,000 while preserving coverage.
3. Inspect traces with /statechart and `model/PrivateEvidenceExport.view.mjs`. Compare the full records for snapshot and retry (`s`), key (`k`), strip (`t`) and public decision (`p`). Try the scratch mutations below. Keep all strict checks in the shipped configuration.

## Properties and harms

| Check | Prediction | Required behavior and harm if violated |
| --- | --- | --- |
| `TypeOK` | Hold | Each phase, generation, counter, history and result stays in its domain. An invalid sentinel could look like a completed check. |
| `VerifiedSnapshotOnly` | Fail | Every admitted read and every retained partial or final export must use the intended backup generation, with matching verifications on both sides. Substitution can attribute unrelated rows to the snapshot. |
| `PrivateKeyHandling` | Fail | The mapping key must stay in protected storage from its first write, with independent permission checks before writing and loading. Exposure can link identities across stripped records. |
| `CompleteSanitizationBeforeRelease` | Fail | Every public decision needs conclusive checks on the actual payload and all supplied fields. History evidence also needs transformation, per-record checks and a clean scan of the stripped body. Raw records or ambiguous results can disclose private data. |
| `ExactReviewedContent` | Fail | The released body must match the reviewed bytes, including the staged scan for stripped content. Rebuilt metadata must match the scanned field sequence. A path change can substitute unreviewed prose. |
| `FailedRunPreservesSources` | Fail | Interruption, output failure, retry and scanner refusal must preserve the source and admitted input records. A failed run can otherwise erase the only original. |
| `NoUnapprovedAudienceChange` | Fail | Only approved public prose may cross the public boundary. Even a clean aggregate report can disclose private evidence. |
| `StripGate` | Fail | Every moved body (in `t.allBodies` and retained `t.body`) must match the scanned staged file (`t.scanned`) and carry transformation, per-record self-check, scanner acceptance and report computation. Replacing the staged body between `ScanStage` and `MoveBody` (`scripts/strip_history.py:624–634`) can commit a raw body beside a clean report. |
| `PublicScanGate` | Hold | The scanner must return acceptance for the body or blob and each supplied field before authorization. Ignoring a refusal would let flagged material through. |
| `RetryPreservesCommit` | Hold | A retry must preserve the sole committed export from an admitted read and leave no new partial beside it. A lost acknowledgement could otherwise cause an overwrite. |

## Source map and bounds

Four entry points represent separate invocations. The strip path continues to a possible public decision. The direct public entry exercises a caller that never ran strip. Snapshot and key interleavings are checked separately to avoid multiplying unrelated schedules. The model has no cross-script transaction.

- `scripts/snowluma_export.py` — `snapshot` 159–211 checks for a fresh copy outside the live directory, requires live sidecars and compares directory names at open and after close. Start on the successful read-only open path at `src.backup` 185. The no-checkpoint setting at 176–179 is optional. A failed final comparison takes `_remove_copy` 151–156. `seal` 135–138 reads the digest via `file_sha256` 127 and writes the marker separately. `sealed` 141–148 checks tool, digest and absent copy sidecars. It does not bind the message count or hold a lock through the read.
- `export` 214–280 in the same file checks output existence at 216, verifies at 220, reads one ordered SQLite result at 231–232, closes at 234 and verifies again at 238. Two valid rows survive `normalise` 100 and the omitted optional conversation filter at 256 and 292. The partial open at 263 truncates, each write at 267 advances one row and the rename at 268 commits. Cleanup at 269–273 can fail. One interruption or write failure permits a same-path retry, including a lost acknowledgement after rename. Another interruption ends the run. The source may itself have the chosen partial name. Assume a writable, closed source and one export writer. Copy generation one is intended, generation two is a different readable database. Both can be restored by a competing rename. Each seal check samples a stable digest and sidecar result for that call.
- `scripts/strip_history.py` — `init_key` 456–476 creates an empty file exclusively, closes it, calls `restrict_key_file` 425, calls `check_key_file_private` 415, opens and writes. Failure can leave an empty file if unlink fails. `load_key` 439–453 repeats the access check before reading the path. Model a valid key length and one mutable permission bit representing the POSIX mode check or Windows `acl_problem` 346. An authorized competing permission change can occur between calls. The private key file is the sole persistent mapping store in this bound.
- `strip` 585–645 starts here after key load and free output names. `read_records` 479–507 admits one or two schema records, allowing a skipped malformed line. `Stripper.record` 281 transforms each in order. The default `self_scan` 574 calls `field_findings` 546 and `residuals` 522. The loop at 603–612 remembers earlier findings through the last row. Optional callbacks at 585–586 default to real checks. The optional scanner location at 595–596 changes discovery. No CLI switch omits the checks. Model scan outcomes, without attempting to prove the text rules.
- Staging at 614–624 precedes the secret scan of the body only. A same-user writer can exchange the closed staged body before or after that scan. `report_for` 648–673 computes aggregates and day bounds. The report is written at 631, then body and report move separately at 632–634. An interruption between moves or failed rollback at 635–642 can leave the body alone. Retry sees it at 593 and refuses. An independent caller can still select it. Report contents and location are stable in this bound.
- `scripts/scan-public.py` — `secret_findings` 122–158 distinguishes missing tools, execution errors and findings. `clean` is conclusive success, `hit` a finding and `error` an inconclusive refusal. `empty` models exit one with a present empty report. Lines 144–158 reject a missing report on that exit but return no findings for an empty list. The procedural gates follow the returned result. The strict sanitization property requires conclusive success.
- `scan_lines` 161–185 and `scan_tree` 188–211 apply line checks, scoped exceptions and suffix-dependent chat rules. `main` 408–425 uses all chat rules and no exceptions on stdin. Outcomes summarize one scanner call, including line findings. Private content can lack a matching pattern. For added history, `collect_added_blobs` 249–287 falls back to `collect_blobs` 225 for roots or unreadable parents. `tree_snapshots` 290 and `scan_blobs` 356–380 materialize one immutable path and object in this bound. Collection errors refuse. The public decision is the scan result at `main` 454–474 and 498–513, before any actual push.
- `scripts/gh-public.py` — `parse_args` 88–214 requires the public repository and a resolved body path. A comment can omit fields. Standalone calls exercise zero fields, a title, or a title and label in canonical order. After strip use a fieldless comment. `_scan_body_and_fields` 306–324 scans the open body then each immutable field. `_build_gh_argv` 340–351 passes the path and parsed values. `main` 354–392 launches at 382. Model the child's path read as the point of possible disclosure. A failing child can already have posted. There is no automatic posting retry.

Only `public` has audience approval. The symbols `raw`, `stripped` and `report` each represent distinct private bytes. A caller explicitly selects the artifact. Neither public entry requires a provenance or audience receipt. The model ends at one public decision. It excludes network effects, arbitrary payload parsing, filesystem durability, cryptographic correctness and full push traversal. In-runtime projections belong to `DisclosureBoundary` in `verify-evolution-eval-tla`.

## Expected witnesses

- `VerifiedSnapshotOnly` — Seal generation one. After `VerifyBefore`, replace it with two, read, restore one and pass `VerifyAfter`. `OpenPartial` records the mismatch. A replacement before hashing can also seal the wrong generation.
- `PrivateKeyHandling` — After `CheckWrite`, widen access with `ChangeAccess` and proceed through `OpenKey` and `WriteKey`. A later restriction cannot undo exposure. The load check also precedes its separate read.
- `CompleteSanitizationBeforeRelease` — Choose public prose and return `empty` with no line findings. The public scan can authorize it with inconclusive evidence. A directly selected raw blob can also pass pattern checks without stripping.
- `ExactReviewedContent` — Scan public prose, build arguments, replace the file with raw content and dispatch. The argument still names the same path.
- `FailedRunPreservesSources` — Let `OpenPartial` truncate the live source by name, then interrupt before the first row. Retrying cannot restore it.
- `NoUnapprovedAudienceChange` — Select a private report after both moves. A clean scan can authorize the report without checking audience approval.
- `StripGate` — Scan the staged stripped body, swap it to raw before `MoveBody` (`scripts/strip_history.py:624–634`), compute and stage the report, and move the raw body into place (9 steps). `t.allBodies` and `t.body` record `"raw"` while `t.scanned` remains `"stripped"`.

`s.allUsed`, `s.commits`, `s.lost`, `k.exposed` and `t.allBodies` retain cumulative evidence through cleanup, permission repair and retry. Inspect the retained partial, final, input, key permissions, body and report too. A successful rollback leaves no live body to check, but its earlier move remains in the history.

## Scratch mutations

For `PrivateEvidenceExport`, reproduce the seven failures above on untouched source. Challenge the three predicted holds individually. Start each time with a fresh scratch copy of the module and configuration, check the named invariant alone and apply exactly one literal find -> replace pair.

- `TypeOK` — `commits |-> 0` -> `commits |-> 3`
- `StripGate` already has the 9-step baseline witness above.
- `PublicScanGate` — `IF ~Accepted(p'.result) THEN "done"` -> `IF FALSE THEN "done"`
- `RetryPreservesCommit` — `IF s.final = 0 THEN "before" ELSE "done"` -> `"before"`
