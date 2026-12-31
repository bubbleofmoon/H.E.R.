# Media, stickers and voice

## Sub-features

Positive, negative/refusal checks

- `GET /api/images/message`
- `GET /api/socialV2/forward-message`
- `GET /api/socialV2/self-image`
- `GET /api/socialV2/sticker-image`
- `GET /api/socialV2/sticker-list`
- `GET /api/socialV2/voices`
- `GET /api/stickers`
- `GET /api/voice/list`

- `POST /api/send/voice`
- `POST /api/socialV2/collect-sticker`
- `POST /api/socialV2/forward-media`
- `POST /api/socialV2/say-voice`
- `POST /api/socialV2/send-sticker`
- `POST /api/socialV2/send-voice`
- `POST /api/socialV2/sticker-list`
- `POST /api/socialV2/sticker-note`
- `POST /api/socialV2/sticker-remark`
- `POST /api/stickers/note`
- `POST /api/stickers/remark`
- `POST /api/stickers/sync`
- `POST /api/voice/send`

## How to get to it (user POV)

Open media detail, edit a sticker note and inspect voice choices.

## Driving it with HTTP and her-cli

`GET /api/voice/list?probe=0`

Use `key` and `messageId` for an image, or `key` and `id` for a forward. Compare forwarded media with owned files. Filter stickers by `query` and `count`. Verify local note persistence independently of gateway sync and remote remarks. Repeat with a scoped sticker ID. List voices with `probe=0` and submit `target`, `file` and `dryRun:true` to the operator route.

## Gotchas

Use synthetic media, fake gateway receipts and a loopback synthesizer for positive send, collection, poke, voice and readback checks. Compare disabled tools and wrong-conversation refusals. A dry run cannot prove delivery.
