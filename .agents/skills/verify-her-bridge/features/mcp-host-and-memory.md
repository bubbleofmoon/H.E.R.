# MCP protocol, host and memory

## Sub-features

Three newline-delimited JSON-RPC services share negotiation, request IDs, notifications, ping, tools and EOF. The owner menu includes `memory_write`, `memory_search`, `memory_forget`, `memory_acl`, `settings_get`, `settings_set` and `history_lookup`. The auxiliary menus contain `snowluma_status`, `web_search` and `web_fetch`.

## How to get to it (user POV)

Ask the private owner assistant to remember a unique fact, find it again and check gateway availability. Compare the selected console’s memory search with the tool response.

## Driving it with fake-world and MCP stdio

Run the indexed drive. It negotiates `initialize` with client info and capabilities, sends `notifications/initialized`, pings and lists all three services. It requires a fresh write ID, exact search hit, console readback, a nonempty database and a matching login GET. Check every child’s EOF receipt.

For manual protocol edges use `her/src/mcp.rs` and `aux_mcp.rs`. Request an unsupported version and compare the negotiated fallback with `SUPPORTED_PROTOCOLS`. Interleave string and integer IDs, verify an unknown method returns `-32601`, malformed tool arguments yield an error result and notifications add no reply. Close stdin after collecting IDs.

## Gotchas

Validation precedes session defaults. Include key and token in memory arguments. Test `directory=true` alone, reject it with a query, list ACLs before and after grant and revoke, then forget a disposable visible ID. Check a hot setting by writing and rereading it as owner and refusing a group edit. Keep all credentials in memory. The script only discovers web tools.
