# Chatonly turn and transcript

## Sub-features

Group ingress, model turn, automatic delivery, confirmed transcript, session continuation and silence. Compare owner-private behavior with member slash handling.

## How to get to it (user POV)

Send an ordinary message in an admitted group, follow it with a reference to the previous turn and try the same input from a denied scope.

## Driving it with fake-world and MCP stdio

Run the indexed drive. The unique probe must appear in a user message, then exactly one `send_group_msg` must match the expected text digest and group. `history_lookup` must return the inbound and outbound IDs in sequence. Compare with `her/src/chat.rs`, `turn_engine.rs` and `recorded_send.rs`.

Manually repeat privately, inspect prior context on the second request, return `[SILENT]` and check terminal work with no send. Toggle silent mode and compare owner and member handling.

## Gotchas

Chatonly relays ordinary assistant text. Mimic requires a send tool. A model response, submitted intent or an old transcript row by itself cannot prove delivery.
