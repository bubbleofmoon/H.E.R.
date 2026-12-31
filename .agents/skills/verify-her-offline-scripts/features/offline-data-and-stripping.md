# SQLite export and history stripping

## Sub-features

Online snapshot, seal verification, conversation filter, key creation, pseudonyms, field removal, residual and secret scans, report publication.

## How to get to it (user POV)

Use disposable data only. Run these subcommands in order in the fixture directory with the corresponding Python script.

```text
snowluma_export.py snapshot --live live/messages.db --copy copy.db
snowluma_export.py export --db copy.db --out raw.jsonl --conv group:23
strip_history.py init-key --key-file scratch.key
strip_history.py strip --key-file scratch.key --input raw.jsonl --out-dir out --name sample --gitleaks <scanner>
```

## Driving it with Node and offline CLI fixtures

```powershell
node $helper drive --state $state --feature offline-data-and-stripping
```

A short-lived writer commits one row and leaves the WAL and shared-memory files. Check `copy.db.snapshot.json` against the copy hash, then compare input hashes before and after stripping. The driver parses `out/sample.jsonl` and `out/sample.report.json`, verifies pseudonym formats and checks that the names, card and conversation label disappeared while harmless text remained. It also runs `test_snowluma_export.py` and `test_strip_history.py`.

## Gotchas

The copy must be outside the source directory. Export requires a sealed unchanged copy. Repeat `--conv` or `--input` as needed. `--name` is a stem. Existing outputs and keys are refused. Keep the key private. Source checks compare the file set, database and WAL hashes. SQLite may update transient shared-memory locks.
