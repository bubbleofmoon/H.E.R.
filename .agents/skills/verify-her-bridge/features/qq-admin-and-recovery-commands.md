# QQ commands and recovery

## Sub-features

Owner `/silent` or `/quiet`, `/active` or `/speak`, `/status`, `/reset` or `/new`, retired `/role`, persona assignment, update decisions and paused-turn recovery.

## How to get to it (user POV)

Send commands privately as owner, then as an ordinary group member. Check status and whether subsequent ordinary messages reach the model.

## Driving it with fake-world and MCP stdio

Run the indexed drive for a fresh `member-slash` refusal, two exact owner acknowledgements and `current-role.json` transitions. Manually compare `/status` with live session, allow state and role. Reset and verify a new generation. Exercise the group admin rule and retired command text in `chat.rs`.

Use `/persona`, `/persona <name>`, `/persona <name> K`, `/persona off K` and `/persona undo <suggestionId>:<applicationId>`. Inspect assignment and next prompt. Try `/update` and `/update deps` against absent, stale and eligible offline candidates. Compare ordinary slash text. Correlate any approval with the release fixture.

Seed paused ledger work per `turn_recovery.rs`. Send `abandon <code>` or `retry <code> [confirm]`, also `放弃 <code>` and `重试 <code> [确认]`. Compare terminal decisions, unresolved-send confirmation and retry count.

## Gotchas

Use an eight-hex-digit code. Try malformed, stale and wrong-owner input and confirm no ledger mutation. Unrecognized owner text may reach the model. The scripted subset does not resolve paused work or install updates.
