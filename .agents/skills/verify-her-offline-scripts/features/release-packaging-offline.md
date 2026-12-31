# Offline release packaging

## Sub-features

Source and workflow gates, manifest hashes, tampering, signer rotation, approval receipts, semantic tag selection and command boundaries.

## How to get to it (user POV)

Use `scripts/release_pipeline.py` for `build-sums`, `verify-manifest`, `check-rotation`, `rehearse-feed`, `verify-go-ahead` and `latest-published-tag`. The build verifier provides `validate-source`, `verify-checks` and `write-manifest`. Offline checks need synthetic run and job records for both API inputs.

## Driving it with Node and offline CLI fixtures

```powershell
node $helper drive --state $state --feature release-packaging-offline
```

The helper pins the Stage branches in `scripts/release.ps1`, checks the harness doubles and runs `test_release_pipeline.py`. On Windows that suite invokes `release-boundary.ps1 -Root <scratch>` with a restricted PATH and in-process `gh` and Python doubles. Review the exact source line list, source digest, test counts and unchanged capture count.

## Gotchas

`-DryRun` is Stage-only. With `-RunId`, lines 253-254 call line 96 and a valid run reaches line 262. The early return is at 316-318. The separate `-ArtifactDir` branch is at 269-274. The release view at 215 and 81 is guarded at 211. Never launch the unmodified operator command for offline proof. No real signing, feed installation or publication occurs.
