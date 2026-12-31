# Backup and confirmed restore

## Sub-features

Positive, negative/refusal checks

- `her-cli backup`

- `GET /api/backups`
- `GET /api/backups/settings`

- `POST /api/backups/restore`
- `POST /api/backups/restore/preview`
- `POST /api/backups/settings`
- `POST /api/memory/write`
- `POST /api/schedule/system:backup/run`

## How to get to it (user POV)

Run the backup job in Schedule. In Backups select the new archive and review the full replacement plan.

## Driving it with HTTP and her-cli

`node .agents/skills/verify-her/scripts/verify-her.mjs drive --state STATE --feature backup-and-restore`

The peer writes a synthetic memory and runs `POST /api/schedule/system:backup/run` with confirmation and a new request ID. Follow the 202 receipt to `succeeded`. Check ZIP size, directory and verified listing. Change timing, preview with `archive` and `memoryOnly:false` and check the missing-confirmation refusal. Stop the peer, run `her-cli backup restore ARCHIVE --runtime-root R --confirm VALUE` with the preview confirmation. Before restarting, require a new `preRestoreBackup` ZIP in the selected destination, distinct from the input and every pre-existing file. Check the required entries and manifest digests, then read `settings.db` from that ZIP and match the changed timing value. Restart the peer and check that SQLite and HTTP both show the original value.

## Gotchas

Requires a parity-clock CLI for confirmed execution. Standard HTTP apply adds `confirmation` and returns 202 with `queued` and `pid`. RealControl starts a supervisor and waits for health. Use an installed offline fixture for that path, `--recover`, `--preview`, `--memory-only` and interactive RESTORE. Manually check policy `dir`, `keepDays`, `time`, `includeState` and retention. Never retain ZIPs or confirmations as evidence.
