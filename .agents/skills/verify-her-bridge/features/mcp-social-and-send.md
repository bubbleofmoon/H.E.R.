# Social reads, feedback and sends

## Sub-features

Read `qq_get_prompt`, `qq_get_unread_messages`, `qq_get_recent_messages`, `qq_social_state`, `qq_get_my_recent_messages`, `qq_get_message_detail` and `qq_get_active_members`. Coordinate `qq_mark_read`, `qq_set_wake_config`, `qq_wait_for_messages` and `qq_report_feedback`.

## How to get to it (user POV)

In mimic, have two members speak, quote a prior message, then ask for a reply. Check the bot’s own messages separately from unread member input.

## Driving it with fake-world and MCP stdio

Bind a mimic group as in `scripts/mcp.mjs`. Use the schemas in `her/spec/tools-snowluma-safe.json`. Compare prompt identity, sequence, sender and message ID across reads. Look up detail by one selector at a time. Set a wake trigger, hold a wait, inject another event and mark through only the first sequence. Check feedback and remaining unread state on a new request.

Exercise `qq_send_group_message`, `qq_reply`, `qq_send_burst`, `qq_send_message` and `qq_send_poke` in the group. Rebind private for `qq_send_private_message`. Compare target, quote, order and action count to confirmed history.

## Gotchas

Use parallel IDs for an in-flight wait. Never mark an unseen arrival. Exercise a stale binding and a wrong target, then compare the gateway counter and persisted state. A poke need not create a text transcript.
