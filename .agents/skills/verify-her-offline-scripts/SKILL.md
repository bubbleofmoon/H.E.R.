---
name: verify-her-offline-scripts
description: "Verify HER repository safeguards, offline export and stripping, recall, release packaging, hooks and CI utilities with disposable fixtures. Use for local script proofs without live publication, hosted runners or bot services."
---

# Verify HER offline scripts

## Launch

Use a trusted checkout and preinstalled offline tools. From the checkout root in PowerShell, set `$ticketDir` to your authorized orchestration directory outside the tree. Use short local paths without shell metacharacters.

```powershell
$helper = '.agents/skills/verify-her-offline-scripts/scripts/verify-her-offline-scripts.mjs'
$env:HER_VERIFY_RUN_ID = [guid]::NewGuid().ToString('N')
$base = Join-Path $ticketDir $env:HER_VERIFY_RUN_ID
$run = Join-Path $base 'run'
$evidence = Join-Path $base 'evidence'
$state = Join-Path $run 'state.json'
node $helper launch --repo-root . --run-dir $run --evidence-dir $evidence
```

Append `--python <python.exe>`, `--gitleaks <executable>` or `--memory-bench <binary>` to launch as needed. Use Python 3.11+ named `python` or `python3`, Node 18+, Git and Windows PowerShell or Bash. The scanner comes from the explicit option, `HER_GITLEAKS`, PATH or the repository's Windows tools location. Supply the pinned scanner for guard, checker and stripping proof. Use a prebuilt local benchmark only.

Both roots must be empty or absent, mutually separate and outside the checkout and runtime roots. Launch rejects redirected roots, overlap with protected or inherited runtime paths and evidence beneath another run's ownership marker. It creates `state.json`, `.verify-her-offline-owned.json`, a remote-free Git fixture, scratch home and temp folders, and a capture-only `gh` on the child PATH. It records the checkout HEAD, generates a run ID if omitted and runs doctor. No server starts.

## Doctor

```powershell
node $helper doctor --state $state
```

Check `doctor.json` before driving. Doctor reads checkout and fixture identity, verifies the ownership records, checks versions and optional binary availability, and checks the actual isolated Python child's environment and shim resolution. Tool links must resolve to regular executables outside protected paths. Child PATH starts with the capture shim and includes only validated launcher directories. Only allowlisted system settings and generated fixture settings reach children. Runtime selectors, provider credentials and proxies are excluded. `HER_TEST_BLOCK_PUBLIC_HOSTS=1` is set. Health checks leave fixture content and Git refs untouched. The helper records command ownership and child completion separately. Doctor reports missing prerequisites as `blocked` (exit 2) and integrity or isolation failures as `fail` (exit 1).

## Drive

Follow the [feature index](features/README.md). Run one command at a time. Each feature gets a new scratch folder and one evidence directory per run. Use fresh roots to repeat a feature.

```powershell
node $helper drive --state $state --feature public-guards-and-gh-wrapper
node $helper drive --state $state --feature repo-checks-and-invariants
node $helper drive --state $state --feature offline-data-and-stripping
node $helper drive --state $state --feature memory-bench-and-recall
node $helper drive --state $state --feature release-packaging-offline
node $helper drive --state $state --feature build-slots-and-hooks
```

A successful drive exits 0. A failed assertion exits 1. A missing prerequisite exits 2. Review individual suite counts, skip counts and the binary result even when another check succeeded.

## Evidence

Keep the persistent directory private and separate from scratch.

```text
<evidence-dir>/
  manifest.json
  doctor.json
  <feature>/
    proof.json
    actions.jsonl
    side-effects.json
  cleanup.json
```

`proof.json` binds the commit, helper SHA-256, platform, `offline-tools` profile, action, expectation, observation, independent checks, stand-in limits and status. Actions retain labels, exits and counts. Side effects include Git ref digests, capture counts and applicable artifact hashes. Never retain raw input, key bytes or unsanitized child output. Treat `blocked` and `not-run` as gaps. A negative case needs the intended refusal and an independent observation that the forbidden action did not happen.

A dry-run flag alone proves nothing about network, file or Git effects. Inspect captures and before/after receipts. Use an egress-denied runner with independent network observation for a zero-network attestation. The helper does not monitor sockets.

## Cleanup

```powershell
node $helper cleanup --state $state
```

Run cleanup even after a failed drive. It checks the state hash against both ownership records and the run ID, refuses conflicting `HER_VERIFY_RUN_ID` or an active command, checks synchronous child exit receipts and removes only `--run-dir`. Cleanup refuses removal if it finds a foreign ownership marker or `proof.json` anywhere in scratch. Compare `cleanup.json` with the retained proofs. Require zero outstanding children, run removal and identical proof hashes. Never clear an interrupted command's lock or kill processes by name.

## Helpers

[verify-her-offline-scripts.mjs](scripts/verify-her-offline-scripts.mjs) uses Node built-ins. The commands above use PowerShell variables. On POSIX set `helper` to the same path and use fresh absolute paths for `run` and `evidence`.

```sh
node "$helper" launch --run-dir "$run" --evidence-dir "$evidence"
node "$helper" doctor --state "$run/state.json"
node "$helper" drive --state "$run/state.json" --feature public-guards-and-gh-wrapper
node "$helper" cleanup --state "$run/state.json"
```

## Stand-in Gaps

- Never run unmodified `scripts/release.ps1 -DryRun` as an offline proof. Stage calls the attempt at line 240. With `-RunId`, lines 253-254 call `Get-RepositoryData`, which runs `gh api` at line 96. A qualifying run reaches `gh run download` at line 262 before the return at lines 316-318. The release lookup at line 215 calls `gh release view` at line 81 only inside the non-dry block at lines 211-232. Use static inspection and the mock boundary harness.
- Captured `gh` arguments prove normalization and blocking. Real GitHub API behavior and branch protections remain unverified.
- Synthetic CI records and fake tools do not establish hosted GitHub Actions behavior.
- `memory-bench.exe` or its POSIX equivalent needs a synthetic corpus. Missing binary means `blocked` with binary `not-run`, even if recall tests pass.
- Synthetic SQLite and JSONL checks of `snowluma_export.py` and `strip_history.py` cannot establish production data quality or cover every edge case.
