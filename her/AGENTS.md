# HER

Binary-only Rust crate. Package all three executables together.

- `her` (Windows GUI) runs the resident app. With no arguments it opens the WebView2 console and tray. Launchers and health checks use `her-cli` (console) to capture output.
- Both share `src/entry.rs`. Service modes accept `--runtime-root` or `HER_RUNTIME_ROOT`. Runtime commands including `backup restore`, `console`, `conversation`, local-only `eval` and `supervise` require `--runtime-root`. `install-root layout` needs no runtime.
- Development launches require an explicit runtime. Installed launches use the install root's runtime and register desktop startup in the selected Run store.
- `herupdate` is a short-lived GUI helper with a separate entry point and fixed install-root path.

`src/live_bridge.rs` owns `src/reserved2.rs` and runs the `--live` gateway and the `mimic` wake drivers. `src/mode.rs` owns participation names and input aliases. Only `src/turn_engine.rs` executes turns beneath `chat.rs` and `reserved2.rs`.

The development-only [known-control and Stop fixture](examples/control_stop/README.md) is a standalone Cargo example. Its interactive grant is confined to its own disposable Win32 window, with private synthetic evidence and separately scoped diagnostic runs. The dialogue module tests literal dictation and interrupted two-document edits entirely in memory. The visual module tests offline single-window selection, fresh revisions, separate input permission and pixel revalidation without adding a capture or input adapter.

Read the topic doc before changing its implementation:

- Runtime selection, configuration, containment, ACLs and fixture sockets: `docs/agents/runtime-paths.md`.
- Console authorization, social state, quotas, send order and audit: `docs/agents/social-state.md`.
- Desktop, tray and Windows launchers: `docs/agents/windows-lifecycle.md`.
- Inbound journaling, sessions, delivery, crash recovery, cancellation and history: `docs/agents/sessions-recovery.md`.
- Tool execution, model routing, failover, usage, checkpoints and conversation storage: `docs/agents/harness.md`.
- Personas, participation, interactions, slang learning and Track 11 evaluations: `docs/agents/prompts-modes.md`.
- MCP, QQ send confirmation and shared memory: `docs/agents/mcp-memory.md`.
- Media, stickers, voice, transcription and shared HTTP/DNS guards (`guarded_fetch.rs`): `docs/agents/media-transport.md`.
- Cancellable RPC, retries, relay health and alerts: `docs/agents/dependency-recovery.md`.
- Installs, supervisor, scheduled tasks, digest and backups: `docs/agents/lifecycle-tasks.md`.
- Process group liveness and test child containment: `src/process_tree.rs`, `docs/agents/lifecycle-tasks.md`.
- Use these test targets, build slots and validation rules: `docs/agents/rust-validation.md`.
- Production rules and `her-cli report`: `docs/agents/production-ops.md`.
- Third-party dependency notices: `THIRD_PARTY_NOTICES.md`.
