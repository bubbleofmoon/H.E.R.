# Model wire, routing and search

## Sub-features

Chat Completions and Responses, tool loop, cancellation, failover and provider quotas. Managed and explicit `web_search`, guarded `web_fetch` and accounting boundaries.

## How to get to it (user POV)

Select a route for a conversation, request a search and ask a follow-up. Repeat when the primary route is unavailable or lacks a needed capability.

## Driving it with fake-world and MCP stdio

Use `harness/protocol_tests.rs` frame shapes. Send fragmented tool arguments, a result keyed by call ID and a final response. Check the second request, malformed completion and cancellation. Set route order, pin and capability constraints, return rate limits and quota errors per provider pool and daily limit, then a healthy fallback. Compare attempt order, backoff, health reset and the all-failed persona line.

In `harness/search.rs` and `aux_mcp.rs` compare global, route, task, conversation and wake permissions. With an offline provider double test query normalization, model and provider order, redaction and fallback. Try invalid or blocked fetch URLs. Use guarded-fetch test doubles for redirects, size and response handling.

## Gotchas

Discovery makes no search request. Record observed versus possible charges separately. Keep public retrieval disabled. Missing provider doubles block positive retrieval. The default drive exercises the Chat Completions text path.
