# HER

HER bridge and desktop app (binary-only crate). `her` uses the Windows GUI subsystem; `her-cli` uses the console subsystem. Both include `src/entry.rs` as the thin CLI/app router (service modes accept `--runtime-root` or `HER_RUNTIME_ROOT`, runtime subcommands such as `backup` (including `backup restore`), `console`, and `conversation` require `--runtime-root`, and `install-root layout` runs without selecting a runtime directory); `src/live_bridge.rs` (owning `src/reserved2.rs`) runs the `--live` gateway bridge and Second-generation simulation wake drivers; `src/turn_engine.rs` (`TurnEngine`/`TurnRequest`/`TurnControl`/`TurnOutcome`) is the sole turn-execution seam beneath `chat.rs` and `reserved2.rs`; no arguments select the WebView2 console window and tray, and `supervise` requires an explicit runtime root. `herupdate` is a short-lived GUI-subsystem helper with its own entry point, installed at the fixed install-root path. Development app launches require an explicit runtime; installed app launches select the install root's runtime and register desktop startup in the selected Run store. Package all three images together: launchers and desktop health checks require the console twin for CLI capture and the GUI image for resident startup. Use the test targets in `docs/agents/rust-validation.md`.

Read the topic doc before changing its implementation:

- Runtime selection, install-root and development guards, configuration, containment, ACLs, process boundaries and fixture sockets: `docs/agents/runtime-paths.md`.
- Console authorization, desktop sign-in, social state, quotas, send order, audit and feedback: `docs/agents/social-state.md`.
- Desktop window, tray and Windows launchers: `docs/agents/windows-lifecycle.md`.
- Inbound journaling, owner-private gap/interrupted-event notices, delivery confirmation, queued-crash recovery, unknown sends, opening/recovery notice claims, sessions, turn recovery, completion and cancellation arbitration, usage and the chat history log: `docs/agents/sessions-recovery.md`.
- Harness admission, streamed tool execution, handler settlement after cancellation, uncertain-effect pauses, model image content, model routes and failover, one-shot model jobs, usage facts, route health, history budget and checkpoints, engine selection, canonical conversation storage, reset and administrator resolution: `docs/agents/harness.md`.
- Personas, prompt delivery, participation modes, interactions, slang learning and readiness probes: `docs/agents/prompts-modes.md`.
- MCP protocol, QQ send confirmation, auxiliary servers and the shared memory library: `docs/agents/mcp-memory.md`.
- Media acquisition, normalization, stickers, required voice duration validation (SILK uses a 100 ms per-packet upper bound), delivery, inbound voice transcription and the shared `guarded_fetch.rs` HTTP/DNS guard (`safe_fetch.rs`/`aux_fetch.rs`/`release.rs` share `DnsResolver`/`HttpTransfer` and hardened `curl`): `docs/agents/media-transport.md`.
- Cancellable RPC, retry/failover, relay/gateway health and alerts: `docs/agents/dependency-recovery.md`.
- Releases and installs, dependency startup, ownership, recovery and stop; supervisor lifecycle, health checks, scheduled tasks, digest, backups, the Schedule store and page and task storage: `docs/agents/lifecycle-tasks.md`.
- Process group liveness for `task_runs.rs` (`process_group_alive`) and `#[cfg(test)]` child-tree containment (`ProcessTree` with Windows jobs and Unix process groups): `src/process_tree.rs`, `docs/agents/lifecycle-tasks.md`.
- Build slots, isolated targets, fixture clocks, independent QQ login retry-spacing assertions, pending-interaction publication waits and verification evidence: `docs/agents/rust-validation.md`.
- Public production rules and the `her-cli report` contract (procedures live in the vault): `docs/agents/production-ops.md`.
- Third-party dependency notices: `THIRD_PARTY_NOTICES.md`.
