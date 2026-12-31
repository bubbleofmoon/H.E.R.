# Public text and posting guards

## Sub-features

Text scanning, finding localization, non-disclosure, repository selection, argument normalization and refusal before posting.

## How to get to it (user POV)

Use `scripts/scan-public.py --stdin` to check a proposed body. The public launchers accept `issue create|comment` and `pr create|comment|edit` with a real body file. Use a numeric comment or edit target, an explicit `-R` or `--repo` for the public repository, and a title for creation.

## Driving it with Node and offline CLI fixtures

```powershell
node $helper drive --state $state --feature public-guards-and-gh-wrapper
```

The helper feeds a clean file and a runtime-generated digit run to the scanner. Expect exits 0 and 1 with a localized digit finding and no matched text. It passes the same files through `gh-public.ps1` on Windows or `gh-public.sh` on POSIX. Inspect the normalized mock arguments and the two cumulative deltas of one call each.

## Gotchas

The PowerShell launcher serializes arguments to `gh-public.py` on stdin. That pipe carries arguments only. `--body-file -` is refused. Exit 3 means missing Gitleaks. Exit 2 means invalid input and exit 4 means the final command failed. Neither proves a blocked finding. Never substitute the installed GitHub CLI.
