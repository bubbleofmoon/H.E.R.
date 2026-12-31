# Scope changes and retained history

## Sub-features

Admission changes during ingestion, wait, turn and delivery. Transcript lookup, hidden records, retention limit, rotation, reset, clearing and monotonic local sequences.

## How to get to it (user POV)

Remove a group from service while the bot is thinking. Add it back and ask for an earlier message. Clear the conversation and compare with an unrelated one.

## Driving it with fake-world and MCP stdio

Capture the old generation, MCP menu and an original lookup. Change access through checked settings and confirm effective scope in `social_state/access.rs`. Release the pending operation, require cancellation and no stale send, then re-admit and check the prior binding fails while a new turn works.

Using `harness/store/verbatim.rs`, append past the retention floor. Compare keyword, range and around-sequence results before and after rotation, reset and explicit clear. Check missing or hidden availability flags, increasing IDs, preserved duplicate suppression and unaffected control history.

## Gotchas

The same visible key can have a different generation. Check both a confirmed outbound and an inbound original. A pruned message should not become invented context.
