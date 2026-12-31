# Delivery safety and interruption

## Sub-features

Text, bursts, quotes, mentions, pokes, long forwards, QQ faces, stickers and voice. Rate limits, duplicate suppression, filtering, mute, readback and uncertain delivery.

## How to get to it (user POV)

Send a short message and a multi-part reply. Interrupt around submission, then inspect paused work and decide whether to retry or abandon.

## Driving it with fake-world and MCP stdio

Use the disposable `recorded_send.rs` and `turn_recovery.rs` seams. Compare target, normalized segments and number of gateway calls with outbox intent, attempt, confirmation and transcript. Try a forbidden marker, muted group, duplicate and quota limit alongside a successful control. Verify a rejected forward cannot bypass mute via fallback.

Interrupt before submission, after submission, before confirmation and during recording. Restore once with matching synthetic gateway history and once with no proof. Check verified history restoration, no blind duplicate and the paused or abandoned decision for unknown work.

## Gotchas

Use an interrupted profile with a known outstanding batch. Never terminate by name. Preserve per-part IDs and compare pre- and post-recovery counts. Synthetic acceptance cannot establish real QQ delivery.
