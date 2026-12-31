# Gateway, ingress and replay

## Sub-features

Startup scope, SnowLuma and generic `onebot11`, login, readiness, reconnect, event normalization, durable ingress and gap recovery. Trace received, processing, completed and interrupted work.

## How to get to it (user POV)

Allow a group and a private chat. Send plain text, an at-mention, reply, poke and media. Disconnect during processing, send while offline and reconnect.

## Driving it with fake-world and MCP stdio

Use `her/tests/isolated_live_e2e.rs` and `her/src/live_bridge.rs`. Match rollout with `--live-groups`, then omit one listed key in a separate startup and require refusal. Correlate login, live heartbeat, prompt self and WS connection count. In a dedicated reconnect variant omit `--no-reconnect`, use `closeOnebotSockets`, script missing history and require a new handshake. With the flag require exit.

Send duplicates with identical message IDs, self, blocked sender, empty and malformed segments alongside valid controls. Compare normalized messages, inbound journal transitions, held keys, catch-up cursor and confirmed replies before and after restart.

## Gotchas

The scripted server expects one connection. Use a separate supervised fixture for disconnects. Preserve the first receipt and compare unique IDs across replay. A handshake alone does not prove login or turn readiness.
