# Prompt rules and context rotation

## Sub-features

Mode prompt, persona version, owner context, aliases, bootstrap, nine rules, crisis notification, recommendations, blacklist and redaction. Context pressure, input and output reserves, checkpointing and rotation.

## How to get to it (user POV)

Activate a persona, switch modes and compare a first message with a continuing chat. Accumulate enough synthetic history to trigger context preparation.

## Driving it with fake-world and MCP stdio

Compare library version, assignment, effective settings and the next synthetic request. Use one synthetic sentinel per layer. Exercise the rule switches in `rules.rs` individually, verify crisis notices reach only the owner and check blacklisted text is absent while a visible control remains.

Use `harness/budget.rs` and `harness/rotation.rs`. Shrink the window, inject context overflow, verify bounded retry and checkpoint. Prepare while idle, advance past cache expiry, change generation and compare adoption with exclusive-mode and failed preparation.

## Gotchas

Record layer presence, counts and digests. Keep full prompts and credentials out of evidence. A successful preparation receipt without adoption is insufficient.
