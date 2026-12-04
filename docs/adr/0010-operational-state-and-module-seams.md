# SQLite-first operational state and dedicated module seams

Status: accepted

New companion features store operational state in SQLite (WAL, `synchronous=FULL`) rather than introducing new JSON/JSONL files and cross-process lockfiles, and once DSH is retired (ADR 0006), durable turn lifecycle state consolidates into `data/conversations.db`. Track 11 evolution and eval stores (`ledger_entries`, `playbook_proposals`, `refusal_audit`, `persona_suggestions`, `hand_skills`, `eval_ab_sessions`) consolidate in `data/evolution.db` (`evolution_store.rs`) under atomic multi-table SQLite transactions, while `model_view` owns console/eval secret and blacklist redaction. Shared cross-cutting primitives (`guarded_fs`, `social_state`, `console_auth`, `config_transaction`, `safe_http`, `loopback_http`, `wake_snapshot`, `reply_timing`, `model_view`, `voice_delivery`) own their seams below the HTTP console and dependency supervision modules rather than routing non-HTTP runtime callers through `console` or upward into supervisor modules.

## Considered Options

- **Big-bang migration of every existing JSON store to SQLite upfront:** rejected. Keeping `social-v2.json` hidden behind a typed `social_state` module and `data/settings.db` v3 intact on disk delivers the caller decoupling and single-seam locality now with zero data or backup migration risk, leaving any future backing-store swap internal.
- **Keep adding per-feature JSON files and lockfiles:** rejected. Multi-file state splits require cross-file crash forensics, Windows sharing-violation retry matrices, and duplicated lock-ordering conventions across callers.

## Consequences

- `console`, `console_access`, and `console_voice` become thin HTTP adapters over `social_state`, `console_auth`, `config_transaction`, and `voice_delivery`; non-HTTP modules stop calling into `console::*` (`briefing`, `faithfulness`, and `eval::dream_rsi` consume `wake_snapshot`, `reply_timing`, and `PreviewWakeSnapshot` directly in-process; `runtime` and `settings` call `voice_delivery` directly; `Harness` invokes `voice_delivery::say_voice` directly in-process behind `Synthesizer` and `VoiceDeliveryAdapter` seams).
- Protected file and Windows DACL primitives live in `guarded_fs` with no upward dependency on relay/DSH supervision or `console_auth`.
- `loopback_http` owns the single synchronous loopback HTTP `Transport` seam (`TcpTransport` in production, `MemoryTransport` in unit tests) across `onebot`, `qq_tools`, `qq_login`, `aux_mcp`, `inbound`, `voice_stt`, `voice_tts`, `supervisor_voice`, and `supervisor_relay` (with no `reqwest::blocking` helper slab or raw `TcpStream` probe parsers), plus the shared loopback URL/origin validation policy core used by `local_egress`.
- Deepening tickets replace obsolete hook-coupled unit tests with interface-level tests and delete retired `#[cfg(test)]` hooks.
