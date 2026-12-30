# HER

Binary-only Rust crate. Package all three executables together.

- `her` (Windows GUI) runs the resident app. With no arguments it opens the WebView2 console and tray. Launchers and health checks use `her-cli` (console) to capture output.
- Both share `src/entry.rs`. Service modes accept `--runtime-root` or `HER_RUNTIME_ROOT`. Runtime commands including `backup restore`, `console`, `conversation`, local-only `eval` and `supervise` require `--runtime-root`. `install-root layout` needs no runtime.
- Development launches require an explicit runtime. Installed launches use the install root's runtime and register desktop startup in the selected Run store.
- `herupdate` is a short-lived GUI helper with a separate entry point and fixed install-root path.

`src/live_bridge.rs` owns `src/reserved2.rs` and runs the `--live` gateway and the `mimic` wake drivers. Only `src/turn_engine.rs` executes turns beneath `chat.rs` and `reserved2.rs`.

The development-only [known-control and Stop fixture](examples/control_stop/README.md) is a standalone Cargo example. Its interactive grant is confined to its own disposable Win32 window, with private synthetic evidence and separately scoped diagnostic runs. The dialogue module tests literal dictation and interrupted two-document edits entirely in memory. The visual module tests offline single-window selection, fresh revisions, separate input permission and pixel revalidation without adding a capture or input adapter.

Read the relevant topic doc from root `AGENTS.md` (Child DOX Index) before changing its implementation. Process group liveness and test child containment live in `src/process_tree.rs`; third-party dependency notices live in `THIRD_PARTY_NOTICES.md`.
