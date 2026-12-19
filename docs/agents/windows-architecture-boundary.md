# Windows architecture boundary for Track 17 and Track 18

This document is the working specification boundary for the current staged experiments.

## Current implementation

- HER public code owns the Rust core, supervisor, harness, memory layer and Windows application.
- Local AI workers and evaluation helpers may use Python. They run with explicit local paths and synthetic inputs.
- Track 17 validation uses disposable Win32 fixtures, explicit target selection, local CPU speech recognition, optional local model inference, stale and focus invalidation, independent Stop and takeover, and receipt reconciliation.
- The current Track 18 directory is a private Python reference pilot. It does not count as formal Rust product integration.

## Skydive reference

The supplied private handoff describes a separate Windows product architecture with WinUI 3 or Windows App SDK, SkydiveRTC, Windows Graphics Capture, D3D11, Media Foundation H.264, WASAPI and Opus, Win32 input injection, session notifications, a named-pipe host bridge, and a persistent WebRTC control and media session. The remote real-time model produces command batches while the client performs local execution and receipt checks.

The current HER experiments do not implement or depend on that architecture. A local pipe used by a fixture or a Windows Job Object used to collect its own child processes must not be described as the Skydive transport.

## Evidence and authorization

Current receipts are limited to the exact mode they record. Synthetic fixtures, local models and local application readbacks do not establish cloud transport, persistent video, real microphone or playback behavior, general desktop control, cross-display behavior, session transfer, or real-account safety.

Adding a Skydive-derived capture, transport, permission or remote-command layer requires a new owner-approved ticket and separate review. The review must cover privacy, permissions, network behavior, target freshness, cancellation, receipt identity, resource release and real-device failure modes.

The supplied archive is private analysis input. Its binaries, captures, databases, logs, packet traces and reverse-engineering output are excluded from the public repository and from experiment evidence.
