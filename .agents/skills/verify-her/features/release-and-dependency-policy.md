# Release and dependency policy

## Sub-features

Positive, negative/refusal checks

- `her-cli dependencies`
- `her-cli install`
- `her-cli release`
- `her-cli scheduled-task`

- `GET /api/dependencies`
- `GET /api/releases`
- `GET /api/releases/settings`

- `POST /api/dependencies/approve`
- `POST /api/dependencies/check`
- `POST /api/releases/approve`
- `POST /api/releases/settings`

## How to get to it (user POV)

Inspect System updates and review a displayed candidate.

## Driving it with HTTP and her-cli

`GET /api/releases/settings`

On a separate installed fixture configure `policy` and an owned `feedUrl`. Check release approval with `tag` and `confirm:true`. Check dependency discovery then approve displayed `name` and `version` with confirmation. Refuse stale selections. Compare status with persisted approval and offline feed records.

## Gotchas

Reserve `install`, `scheduled-task read`, `scheduled-task compare` and `scheduled-task remove` for a native scheduler fixture. Use an isolated offline installation for `release check`, `release install`, `release handover --tag TAG` and `dependencies upgrade snowluma --from-dir DIR` with explicit runtime and install roots. Never use public feeds.
