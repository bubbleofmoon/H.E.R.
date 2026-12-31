# Memory, people and slang

## Sub-features

Positive, negative/refusal checks

- `GET /api/memory/acl`
- `GET /api/memory/forget`
- `GET /api/memory/index`
- `GET /api/memory/migration`
- `GET /api/memory/people`
- `GET /api/memory/person`
- `GET /api/memory/preview`
- `GET /api/memory/search`
- `GET /api/memory/settings-get`
- `GET /api/memory/settings-set`
- `GET /api/memory/write`
- `GET /api/slang`
- `GET /api/socialV2/slang/query`

- `POST /api/memory/acl`
- `POST /api/memory/archive`
- `POST /api/memory/forget`
- `POST /api/memory/history`
- `POST /api/memory/index`
- `POST /api/memory/migration/run`
- `POST /api/memory/person/affinity`
- `POST /api/memory/person/approve`
- `POST /api/memory/person/correct`
- `POST /api/memory/preview`
- `POST /api/memory/search`
- `POST /api/memory/settings-get`
- `POST /api/memory/settings-set`
- `POST /api/memory/write`
- `POST /api/slang`
- `POST /api/slang/<id>/confirm`
- `POST /api/slang/<id>/reject`
- `POST /api/slang/batch-confirm`
- `POST /api/slang/batch-delete`
- `POST /api/slang/batch-reject`
- `POST /api/slang/clear`
- `POST /api/slang/config`
- `POST /api/slang/extract`
- `POST /api/slang/research`
- `POST /api/socialV2/slang/submit`

- `PATCH /api/slang/<id>`

- `DELETE /api/slang/<id>`

## How to get to it (user POV)

Search a synthetic note, inspect its author and review slang candidates.

## Driving it with HTTP and her-cli

`GET /api/slang?status=candidate`

Use `key`, `content` and the matching `x-agent-token` for a write. Search and preview against another chat to check isolation. Compare archive by `id` and `archived` with permanent forget. Correct a verified source via `messageId` and `supersedes`. Verify history and ACL grant then revoke. Check owner-only settings access. Compare person approval, correction and affinity against the person and scope view.

## Gotchas

Memory GET actions can mutate. Run migration only on a legacy fixture with local assets. Add `content` with `status` set to `candidate`, reject duplicates, edit by ID and compare batch dispositions before clearing. Use synthetic extraction, research and scoped submission. Never import a real corpus.
