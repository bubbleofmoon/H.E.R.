# Owner questions, approvals and reminders

## Sub-features

Closed-agent owner-only ingress, `ask_owner`, `qq_send_group_message` approval and reminder lifecycle. Mimic offers `reminder_create`, `reminder_list`, `reminder_change` and `reminder_cancel` through the harness.

## How to get to it (user POV)

Answer an owner question with an option or free text. Review a proposed group send or reminder privately. Reply with `/approve <id>` or `/deny <id>`.

## Driving it with fake-world and MCP stdio

Script a model tool call in `harness/interactions.rs` format. Inspect the pending question, answer, replace it, expire it, reset and remove owner eligibility in separate cases. Check resumed model input. For group delivery compare no send before approval with exactly one matching gateway action afterward. Repeat with wrong, expired, reused and denied IDs and a mode change.

Follow `harness/reminders.rs` and `schedule.rs` for owner and group proposals. List pending items, change recurrence and mentions, approve and advance the isolated scheduler through on-time and late delivery. Cancel another and verify retirement on mode change.

## Gotchas

Do not infer approval from tool discovery. Join scheduler receipts by reminder ID. Real system task execution is outside this fixture.
