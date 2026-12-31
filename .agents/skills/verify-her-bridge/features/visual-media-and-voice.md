# Visuals, forwards, stickers and speech

## Sub-features

`qq_get_message_images`, `qq_get_forward_msg`, `qq_get_self_image`, `qq_list_stickers`, `qq_get_sticker_image`, `qq_send_sticker`, `qq_collect_sticker`, `qq_sticker_note`, `qq_set_sticker_remark`, `qq_list_voices`, `qq_send_voice` and `qq_say_voice`.

## How to get to it (user POV)

Send an image, forwarded message and voice note. Opt out for one conversation. On a media-enabled mimic fixture collect a sticker, annotate it, inspect and send it. Select recorded and synthesized voice separately.

## Driving it with fake-world and MCP stdio

Populate approved synthetic assets. Compare global denial, conversation overrides and primary-route visual support with current, wake unread, wait arrivals, replay and access loss. Inspect model part counts and fallback labels. Follow `docs/agents/media-transport.md` for JPEG, PNG, BMP, TIFF, WebP, HEIC, animated GIF, WebP and APNG plus MP4, MOV, AVI, MKV, FLV and WMV. Try corrupt data and exceed dimension, size, duration and count limits individually.

Use `voice_stt.rs` with an offline downloader and SILK samples, helper cues for emotion and events, timeout and replay cache. Verify one transcription and label fallback. Compare sticker catalog changes and voice preflight against gateway and outbox IDs.

## Gotchas

Enable each required switch including TTS opt-in and remark permission. Loopback helper replies alone cannot establish media download, codec or synthesis quality. Never relax guarded fetch for local samples.
