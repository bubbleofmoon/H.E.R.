# Social state and message delivery

## Sub-features

Positive, negative/refusal checks

- `GET /api/socialV2/active-members`
- `GET /api/socialV2/feedback`
- `GET /api/socialV2/initial-prompt`
- `GET /api/socialV2/message-detail`
- `GET /api/socialV2/my-recent`
- `GET /api/socialV2/prompt`
- `GET /api/socialV2/recent`
- `GET /api/socialV2/send-outbox`
- `GET /api/socialV2/state`
- `GET /api/socialV2/states`
- `GET /api/socialV2/tool-log`
- `GET /api/socialV2/unread`

- `POST /api/send/group`
- `POST /api/send/private`
- `POST /api/send/reply`
- `POST /api/socialV2/feedback`
- `POST /api/socialV2/feedback-clear`
- `POST /api/socialV2/initial-prompt`
- `POST /api/socialV2/mark-read`
- `POST /api/socialV2/send-burst`
- `POST /api/socialV2/send-message`
- `POST /api/socialV2/send-poke`
- `POST /api/socialV2/tool-log/clear`
- `POST /api/socialV2/wait`
- `POST /api/socialV2/wake`
- `POST /api/socialV2/wake-config`
- `POST /api/socialV2/wake-snapshot`

## How to get to it (user POV)

Inspect the conversation timeline, unread messages and delivery outbox.

## Driving it with HTTP and her-cli

`GET /api/socialV2/states`

With two synthetic senders compare recent, my-recent and unread with `key` and `limit`. Resolve one `seq` to detail and mark through `throughSeq`. Check wake configuration and snapshot, then wait with `purpose` set to `messages` or `reply`. Save an initial prompt with `key` and `text`, read it back and compare the effective prompt. Inspect feedback and tool logs before clearing.

## Gotchas

For sends require a recording gateway. Use `groupId` or `userId` with `message` and a reply reference where required. In mimic, send `key` and `messages`, compare ordered receipts against the outbox and resume by `resumeBatchId` only after verifying delivery. Check pause, stale generation and unsupported tool refusals.
