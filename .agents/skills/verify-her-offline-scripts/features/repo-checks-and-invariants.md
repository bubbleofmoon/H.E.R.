# Repository checks and invariants

## Sub-features

Control characters, executable bits, EOL parity, UI wait rules, ADR numbering, architectural constraints and per-file Rust baselines.

## How to get to it (user POV)

From the checkout root use `python -I scripts/check-invariants.py` and `python -I scripts/check-repo.py --eol-base origin/main`. The pre-commit hook uses `--staged` instead. The checker reads `scripts/invariants-ratchet.json`.

## Driving it with Node and offline CLI fixtures

```powershell
node $helper drive --state $state --feature repo-checks-and-invariants
```

The helper records both exits and finding counts against the launch checkout, compares ratchet hashes and uses `python -I -B -X utf8 -m unittest discover -s scripts/tests -p test_check_repo.py` with an absolute suite directory. It repeats discovery for `test_check_invariants.py` and `test_scan_public.py`. The scanner suite covers text, tree and history cases.

## Gotchas

Use a local `origin/main`. Never fetch a missing baseline during a drive. Do not update the ratchet. Checker tests exercise writes in temporary fixtures. Tree checks can include untracked files, so the commit alone cannot identify every input.
