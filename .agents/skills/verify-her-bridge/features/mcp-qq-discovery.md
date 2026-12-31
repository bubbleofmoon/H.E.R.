# QQ discovery and authority

## Sub-features

`qq_status` is the sole chatonly QQ tool. `qq_list_groups`, `qq_get_group_members` and `qq_get_group_history` belong to ClosedAgent. Chat, OwnerPrivate, Reserved2 and Reserved2Owner have different owner, target and learning gates.

## How to get to it (user POV)

Compare the available tools in a group, the owner’s private chat and a conversation removed from service. Switch participation modes on a separate fixture.

## Driving it with fake-world and MCP stdio

Run the indexed drive. Compare the frozen 35 names with the server-filtered lists. Require a successful status POST before checking unavailable send and settings calls, an unadmitted key and a separate mimic peer. Disabled voice and stickers and the opposite target must be absent and reject calls.

Manually seed closed-agent with an active owner. Return listed and unlisted groups, members and history from OneBot. Check allowed rows and deny a foreign target. Remove admission, reload configuration and repeat list and call on the same pipe.

Use separate fixtures with the same admitted, bound group. With `data/mode.json` missing, expect the default Mimic menu and a successful `qq_status` call. With corrupt JSON, require an empty `tools/list` and a `Tool qq_status not found` refusal from `tools/call`.

## Gotchas

Use `her/src/harness/profile.rs`, `qq_tools.rs` and `mcp.rs`. An unbound menu is a union. A successful empty list alone cannot establish enforcement. Approved group sends in closed-agent are harness-only.
