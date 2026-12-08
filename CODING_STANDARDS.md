# Coding standards

Read by reviewers and merge gates; each rule is a judgement call no automated check covers. Report a violation as a required finding with file:line.

## Outbound chat text

- The bridge sends model text to a QQ conversation through the model's own send tools (`qq_send_*`) or as a backend answer classified as successful. An eligible turn that exhausts its backend routes may also attempt one literal failure line the owner configured on its active persona. The same outbound policy and durable send guards apply. Raw process output, backend or provider error text, refusals, exception messages and log lines go to the owner's private chat as an administrator alert, or to a log, never to a group or a non-owner private chat. A provider refusal printed with exit 0 is still an error, not a reply.
- A new or changed backend, provider or CLI route has seam tests for its failure modes as well as its answer: refusal or empty answer, quota/429, 5xx, timeout, and an error printed with exit 0. Assert silence for failures by default and cover the owner-authored persona line wherever the turn can exhaust its routes.

## Model-facing text

- Chat text that reaches a model (prompts, tool results, extraction inputs) goes through `model_view` filtering (`socialV2.context.stripFromModelText` and the model-text blacklist). Stored data, logs, console views and outgoing messages keep the original chat text relative to model-view filtering. Diagnostic and harness model-text record copies still apply session-token masking (`docs/agents/dependency-recovery.md`, `docs/agents/harness.md`).
- Every model-bound text rule (filtering, masking, length caps, blacklists) holds for the final delivered copy. A review follows the text from its source through each transform that follows (truncation, joining, escaping, templating, re-encoding) to the last string handed to the model and checks that copy; a rule applied only before a later transform is a required finding.
- Filter or redact every endpoint and every field carrying chat or user text at a model-view or redaction boundary, including unknown or extra object keys; byte or character spans (`instruction_spans`) must index the exact final string after every masking or transform step.
- Trace every branch of a prompt-source or render enum (including fallback, no-snapshot, and replay paths) so full config + blacklist filtering and accurate `instruction_spans` hold on every path; a fallback branch that skips blacklist loading or strips spans is a required finding.
- When adding a new credential, API key, or gateway token field, verify every secret collector (`TurnEngine`, diagnostic/log masking, and `setting_is_secret`) includes the new token.

## Concurrency

- A new lock states its acquisition order against every existing lock it can be held with, in a comment where it is defined, and each path takes the locks in that order. Nothing waits while holding a store-style gate (such as `MemoryStore` / `LazyMemoryStore` under `locks/restore-writers.lock`, or `locks/social-v2.lock`): no await, channel receive, other store lock, sleep, or I/O to another store. A path that can take two locks in opposite orders, or waits under the gate, is a required finding.
- When a CLI command or route acquires a non-blocking supervisor gate (`launch_gate` or `installation_gate`), verify how the background supervisor loop handles contention while the gate is held; unhandled contention that publishes a false refusal or alert is a required finding.
- Persist durable or terminal state transitions to the ledger or store before flipping in-memory terminal flags or releasing gates, and leave existing state intact when an operation is skipped or fails (`Outcome::Skipped`, failed `ack`).
- When adding a backend or mode switch, trace every persisted episode, queue, approval, or cache written under the previous mode so switching modes retires or skips stale state instead of firing old-mode actions or alerts.
- When adding a background startup task (migration, pre-warm, or sweep) or a shared prompt section, verify it is a no-op on empty/unconfigured runtimes and legacy modes (`--chat`, empty unmigrated DBs) so unrelated invariants (empty backup directories, legacy prompt layouts) hold.

## Store access

- When a module exposes a scoped or cached handle (`MemoryStore`, `with_blacklist`), list every added `open_store(` or `with_blacklist(` call in the diff and trace its full caller chain (`hub dispatch -> turn engine -> adapter`, `config_for_runtime -> helper`) to confirm zero duplicate open/read; re-opening the store or re-reading the blacklist file inside a downstream helper when the caller already holds it is a required finding.

## Comparisons

- A canonical form used for equality or change detection treats a missing value, null and empty alike, on both sides of the comparison and on every path that builds it (stored, incoming, default). A comparison where one side maps missing to empty and the other does not is a required finding.

## Tests

- A new test's red receipt must show it failing for the reason the ticket names (the assertion or panic message, not a compile error or an unrelated failure); a test that could pass without the fix is a required finding.
- Synchronize tests on observable state (fake server handlers, held replies, persisted state flags, or post-mutation UI settled indicators rather than raw `waitForResponse` alone) instead of wall-clock sleeps; drain stdin in cross-OS CLI test commands to avoid Linux `EPIPE`, and invoke `.cmd` fixtures instead of inner double quotes under `cmd.exe /c` on Windows.
- After `tokio::time::timeout` cancels a future around a `spawn_blocking` SQLite handle (`SharedJournal` / `Connection`), drain/signal the background task to drop its handle before `remove_dir_all` so Windows does not fail with sharing violation (`os error 32`).
- When removing or `#[cfg]`-gating a helper's callers, verify remaining callers across both Linux and Windows targets so `clippy -D warnings` stays clean on the opposite OS; when changing a config default or migrating a fixture from implicit `hold()` to explicit `PortCustody`, audit every direct spawn and seed caller in the suite.
- When retiring a runtime layout subdirectory, route, or backend/mode option, audit test fixtures (`fixture.mjs`, `rust-world.mjs`, unit/E2E fixtures) to keep required parent runtime areas (`resources/`, `user/dsh/`), match replacement route policies (such as `BodyLimit::Max1Mb`), and update seeded fixture IDs (`p1` vs `p2`).

## Console UI

- When changing a shared console UI contract (`SettingField`, `ConfirmModal` error propagation, `setDirtyEntry`, or overlay `z-index` layering), audit every sibling or manual caller that bypasses the shared primitive (such as `ModelRoutesTab` secrets, `WhitelistCard`, drawers, and reset handlers) and verify error, dirty-state, and stacking behavior on every path.
