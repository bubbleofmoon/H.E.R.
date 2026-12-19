# ADR 0017: Keep the Skydive Windows design as a reference boundary

Status: accepted

## Context

The owner supplied a private reverse-engineering handoff for Skydive. Its Windows design uses a WinUI 3 or Windows App SDK client, a SkydiveRTC native component, Windows Graphics Capture with a D3D11 frame pool, Media Foundation H.264, WASAPI and Opus audio, Win32 input injection, session notifications, a named-pipe host bridge and a persistent WebRTC control and media session. A remote real-time model produces command batches. The client performs local target checks, input injection and receipt handling.

The current HER Track 17 slice has a different boundary. The public Rust control_stop example is a disposable Win32 fixture. The private Rig dialogue harness uses a local CPU speech worker, a local model worker, a loopback mail child and a Windows Job Object for processes started by the fixture. It has no SkydiveRTC component, persistent WebRTC media path, Windows Graphics Capture pipeline, Media Foundation encoder, WASAPI stream, Skydive named-pipe protocol or remote command batch.

The supplied archive also contains private reverse-engineering output, local captures, databases and network traces. Those artifacts are analysis input and must not enter the public repository or the experiment receipts.

## Decision

Skydive is a reference architecture for future research. Track 17 remains an offline, local-only validation slice with explicit synthetic target grants, local CPU speech recognition, an optional local model, stale and focus checks, independent Stop and takeover paths, and local receipts.

Track 17 will not add a cloud endpoint, persistent screen or audio streaming, WebRTC or SkydiveRTC compatibility, a remote command DSL, real-account control, or automatic changes to Windows privacy settings. A future adoption of any Skydive transport or capture layer requires a separate owner-approved ticket, threat model, privacy and permission review, dependency review, and real-device evidence.

Track 18 remains a private synthetic reference until its formal Rust integration, storage, grants, exclusions, provenance and recovery contracts are implemented and reviewed. Its Python current pilot is evidence only and is not a replacement for the Rust memory layer.

## Consequences

Existing Track 17 evidence must be described as local fixture, local-model or synthetic evidence. It cannot claim Skydive protocol compatibility, continuous-video feasibility or remote-agent capability. The reusable concepts are target identity, freshness checks, cancellation, receipts and resource release.

The public repository records this boundary without copying the supplied archive. Private receipts may cite the boundary by document name, while raw archive contents remain outside the repository.
