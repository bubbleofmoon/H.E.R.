# Memory benchmark and recall

## Sub-features

Intent, abstention, cost and reuse replay, checkpoint eviction, paired Wake scoring, exact retrieval and abstention.

## How to get to it (user POV)

Supply `--memory-bench <path>` during launch. The compiled binary reads a JSON array on stdin and emits one JSON line per question. `scripts/recall/README.md` describes the separate report CLIs. Cost and reuse accept `--replay FILE`. Paired scoring takes `--wake FILE` or `--replay FILE`.

## Driving it with Node and offline CLI fixtures

```powershell
node $helper drive --state $state --feature memory-bench-and-recall
```

The helper discovers `scripts/tests/test_recall_*.py` and records each result. For the binary it supplies synthetic orchard and unrelated histories, verifies both question IDs, the returned text, the empty abstention and both synthetic-exact labels. Compare corpus and result hashes.

## Gotchas

The binary rejects every flag, including `--help`. An unavailable binary leaves the suite results intact and blocks the feature. Synthetic replay does not execute the Rust Wake experiment or authorize Gate 2 calibration, dense asset downloads or real corpus measurements.
