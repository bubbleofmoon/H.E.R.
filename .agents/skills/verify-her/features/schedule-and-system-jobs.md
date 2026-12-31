# Reminders, timers and system jobs

## Sub-features

Positive, negative/refusal checks

- `task backup`
- `task console-restart`
- `task memory-backup`
- `task memory-digest`
- `task memory-digest-check`
- `task memory-restore-test`
- `task watchdog`

- `GET /api/schedule`
- `GET /api/schedule/history`
- `GET /api/schedule/runs`
- `GET /api/schedule/runs/<runId>`
- `GET /api/schedule/runs/<runId>/log`
- `GET /api/schedule/tasks`

- `POST /api/restart`
- `POST /api/schedule`
- `POST /api/schedule/approval:<id>/approve`
- `POST /api/schedule/approval:<id>/deny`
- `POST /api/schedule/item:<id>/cancel`
- `POST /api/schedule/item:<id>/edit`
- `POST /api/schedule/item:<id>/pause`
- `POST /api/schedule/item:<id>/resume`
- `POST /api/schedule/item:<id>/run`
- `POST /api/schedule/lifecycle`
- `POST /api/schedule/reachOut:<key>/cancel`
- `POST /api/schedule/reachOut:<key>/run`
- `POST /api/schedule/replyCheck:<key>/cancel`
- `POST /api/schedule/replyCheck:<key>/run`
- `POST /api/schedule/sleep:<key>/cancel`
- `POST /api/schedule/sleep:<key>/edit`
- `POST /api/schedule/sleep:<key>/run`
- `POST /api/schedule/system:<task>/pause`
- `POST /api/schedule/system:<task>/resume`
- `POST /api/schedule/system:<task>/run`

### Refusal-only checks (HTTP 409)

Use an existing timer key or registered task and an empty JSON object. Each request must return 409 and leave the schedule unchanged. System edit and cancel also refuse with `confirm:true`.

- `POST /api/schedule/replyCheck:<key>/pause`
- `POST /api/schedule/replyCheck:<key>/resume`
- `POST /api/schedule/reachOut:<key>/pause`
- `POST /api/schedule/reachOut:<key>/resume`
- `POST /api/schedule/sleep:<key>/pause`
- `POST /api/schedule/sleep:<key>/resume`
- `POST /api/schedule/system:<task>/edit`
- `POST /api/schedule/system:<task>/cancel`

## How to get to it (user POV)

Open Schedule, add a reminder and inspect system jobs and run history.

## Driving it with HTTP and her-cli

`GET /api/schedule`

Create a reminder with `conversation`, `text` and future `at` or `localAt`. Edit, pause, resume and cancel by item ID. Resolve synthetic approvals once each. Cancel reply and outreach timers using displayed `at`. Edit finite sleep only. For a job run send `confirm:true` and `requestId`, repeat to test deduplication and compare runs and paged log with `tasks runs`.

## Gotchas

Watchdog needs a resident owner. Console restart rejects direct run with 409. Without a supervisor, a valid restart request returns 503. With a verified supervisor, use confirmation and request ID and distinguish the queued 202 response from the eventual owner change. Only digest, digest check and the three backup jobs allow pause. Verify digest records, backlog decision, full archive, memory snapshot and restore-test receipt separately. Use fake delivery for run-now.
