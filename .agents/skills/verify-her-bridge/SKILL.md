---
name: verify-her-bridge
description: Verify HER live QQ gateway behavior, MCP stdio authority, model turns, operator commands and confirmed delivery with isolated Windows or Linux loopback fixtures. Use for bridge proofs, refusal checks, two-runtime isolation and tool inventory reconciliation.
---

# Verify HER bridge

## Launch

Use Node 20 or newer, an approved same-revision her-cli and fresh disjoint run and evidence directories in authorized ticket storage outside the checkout. Start from the repository root. On Windows use a hidden builder session. Keep real providers, accounts, production paths and vault data out of the fixture.

```sh
node .agents/skills/verify-her-bridge/scripts/verify-her-bridge.mjs launch --cli "$CLI" --run-dir "$RUN" --evidence-dir "$EVIDENCE" --state "$RUN/state.json" --commit "$SHA"
```

State defaults to a JSON file directly under the run root. Omit `--commit` only when validated Git can read HEAD. The development guard checks default and inherited install roots separately. The helper rejects protected roots, UNC paths, redirected scratch paths, owned evidence ancestors and overlap. It pins disposable install, home and temp directories, validates executable directories for PATH, drops inherited service credentials and proxies and sets `HER_TEST_BLOCK_PUBLIC_HOSTS=1`.

The detached coordinator uses the repository fake world for OneBot WS and Chat Completions. The front listener serves OneBot HTTP, model, relay health and speech doubles. A companion `--console-serve` and `--live --live-groups K1,K2 --no-reconnect` share `--runtime-root R --console-port P`. The selected scopes are a synthetic group and owner private chat in chatonly. The launcher reserves and releases an ephemeral console port and retries startup. All child logs stay in the run tree.

## Doctor

```sh
node .agents/skills/verify-her-bridge/scripts/verify-her-bridge.mjs doctor --state "$RUN/state.json"
```

Require zero exit status before driving. Inspect `doctor.json` for the ownership check, executable digest, process creation stamps, console health, checked settings, mode, bot identity, prompt self and connected live heartbeat. The control endpoint checks run and listener identity and counts sockets by sending a synthetic heartbeat. Investigate a failed integrity or health check before continuing. A missing prerequisite is blocked.

## Drive

Run one [indexed feature](./features/README.md) at a time. Each scripted drive checks readiness before and after. Run in a trusted, exclusive directory. Never print state, raw RPC, request bodies or logs.

```sh
node .agents/skills/verify-her-bridge/scripts/verify-her-bridge.mjs drive --state "$RUN/state.json" --feature chatonly-live-turn
```

The three MCP flags are `--mcp-serve`, `--mcp-host-serve` and `--mcp-web-search-serve` with the same explicit root and port. Bind the QQ service with `QQ_SESSION_KEY` and `QQ_SESSION_TOKEN` from the selected conversation. See [MCP helper](./scripts/mcp.mjs) for framed requests, discovery, scoped calls and EOF. Search and host discovery use separate pipes. Manual recipes require their own disposable variants for mode changes, clocks, interruptions or additional resources. A manual slug only records `not-run`.

## Evidence

Keep `manifest.json`, `doctor.json`, `cleanup.json` and each `<feature>/proof.json` outside the run. Compare commit, executable SHA-256, platform, fixture profile, action, expected and observed results, independent effects and stand-in boundaries. Dynamic proofs retain selected IDs, counters, hashes and menus. Raw synthetic credentials are confined to disposable state and fixture files. Repeating a feature replaces its latest proof. Use fresh evidence for independent runs.

Only `pass` supports the stated assertions. Exit 1 indicates failure. Exit 2 indicates a blocked prerequisite or an unexecuted manual recipe. Preserve the reason and record manual results separately with the same fields. Link adjacent console, scheduler, voice or release evidence by run and event ID. Never move raw evidence into the repository.

## Cleanup

```sh
node .agents/skills/verify-her-bridge/scripts/verify-her-bridge.mjs cleanup --state "$RUN/state.json"
```

Clean up after failure too. If interrupted with an owned peer, use its `peer-*/state.json` first. Verify the manifest and exact ownership marker. Cleanup refuses pending launches, nested proofs, foreign markers, redirections and reused PIDs. A pending launch means a detached child may have started without a verified process record. It matches creation times before signaling, checks released ports, removes only the run tree and rechecks every retained proof digest. Resolve ownership discrepancies without killing unrelated processes or deleting evidence.

## Helpers

- [Dispatcher](./scripts/verify-her-bridge.mjs), [safety](./scripts/safety.mjs) and [runtime](./scripts/runtime.mjs) manage selectors, process identity, readiness and teardown.
- [Coordinator](./scripts/fake-world-server.mjs) and [drives](./scripts/drives.mjs) pair fresh ingress with observed model and delivery activity.
- Run `node .agents/skills/verify-her-bridge/scripts/reconcile-bridge.mjs` or dispatch `reconcile`. Require 35 QQ, seven memory, history and settings, three auxiliary tools and zero unmapped names. [Reconciliation](./scripts/reconcile-bridge.mjs) excludes the index.

## Stand-in Gaps

Inventory coverage is static. Scripted checks cover the scenarios named in the index. Loopback responses cannot prove real QQ behavior, provider reasoning, billing, public retrieval, speech quality, native scheduling, installed updates or general network confinement. The baseline disables stickers, transcription and voice sends. Keep failure injection, signed release, parity clock, dense recall and native fixtures separate. Record missing resources as blocked.
