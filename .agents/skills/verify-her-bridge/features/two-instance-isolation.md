# Two simultaneous runtimes

## Sub-features

Two consoles, live gateways and bound MCP children share a synthetic conversation label and have distinct roots, owners, credentials and ports.

## How to get to it (user POV)

Remember a different fact in each instance. Try to find and remove the first fact from the second. Return to the first console to check that it survived.

## Driving it with fake-world and MCP stdio

Run the indexed drive. Keep the first MCP connection open while the second performs a missing search, denied `memory_forget`, crossed binding refusal and a local write. Compare each exact console hit and ID. Review peer manifest and cleanup under this feature. For a history variant inject one fresh turn per root and cross-check `history_lookup` and gateway targets.

## Gotchas

Numeric row IDs may coincide. Attempt deletion before creating the peer fact. Use `her/tests/console_mcp_two_instance_acceptance.rs` for interleaved settings and ACL variants. If interrupted, clean up the marked peer by its own state first.
