# Host and web policy

## Sub-features

Host probe success and unavailability, OneBot fallback diagnostics, web validation and masked errors. `snowluma_status`, `web_search` and `web_fetch` run in distinct host and search services.

## How to get to it (user POV)

Inspect bot login, then ask to research a phrase. Compare a missing gateway with a reachable but signed-out account.

## Driving it with fake-world and MCP stdio

Start with the host drive. In a dedicated variant return a failed retcode, HTTP refusal and an unreachable local gateway. Compare `reachable`, `online` and the sanitized SnowLuma or `onebot11` hint. Require no launcher or installation action. For the web service pass an empty normalized query, malformed URL and blocked loopback target. Verify an error result and no provider request against an instrumented offline double.

## Gotchas

The host returns text containing JSON even on an unavailable gateway. Inspect the payload. A successful JSON-RPC envelope alone does not establish login. Public fetch remains outside the recipe.
