# Wake, timing and turn limits

## Sub-features

Mimic diving, sleep, first and manual wake, directed and opportunistic triggers, observations, no-action limits, proactive opportunities and reply checks. Include quiet-window batching, revisions, waits, timeouts and cancellation.

## How to get to it (user POV)

Send a short burst, interrupt a draft with a correction and mention the bot. Let an eligible conversation idle, then repeat during quiet hours.

## Driving it with fake-world and MCP stdio

In an isolated parity-clock fixture use `wake_sm.rs`, `reserved2.rs`, `reply_timing.rs` and `turn_engine.rs`. Fix random input and advance through idle interval, group affinity, allowed reach-out targets, self-message cap, poke and suppressed opportunities. Compare wake reasons, observation counts, unread watermark and model submissions.

Hold a wait while a new event arrives. Verify immediate owner or mention behavior against the quiet batch, supersession and revised reply before send. Force the turn cap, overall ceiling, wait allowance and timeout separately. Queue work, change generation and verify stale work is cancelled with at most one active turn per conversation.

## Gotchas

Require a positive trigger on each side of a suppression case. Missing parity clock or controllable waiting is blocked. Keep parity binaries separate from the ordinary launch.
