---
name: verify-her-voice
description: Verify the standalone her-voice loopback HTTP server, raw TCP limits, SILK transcription with offline Sherpa weights, process cleanup and Windows installer refusal in isolated ticket storage.
---

# Verify HER voice

## Launch

Use Node 20 or newer on Windows or Linux. Choose a trusted same-revision her-voice binary and two new, disjoint directories in authorized ticket storage outside the checkout. Keep shared runtime libraries beside the executable on Windows. Use a system library location or a suitable runtime search path built into the Linux binary. The helper strips inherited runtime selectors, proxies and provider settings. Every server child gets a PATH limited to its validated executable directory, disposable home and temp directories, `HER_TEST_BLOCK_PUBLIC_HOSTS=1` and a private `HER_INSTALL_ROOT`.

```powershell
$tool = '.agents/skills/verify-her-voice/scripts/verify-her-voice.mjs'
$state = Join-Path $run 'state.json'
node $tool launch --bin $bin --run-dir $run --evidence-dir $evidence --state $state --model-dir $model
```

State defaults to `state.json` directly under the run directory. Supply `--commit <sha>` to identify the binary revision explicitly. Otherwise the helper reads the checkout HEAD. It rejects protected roots, UNC paths, redirected output paths, overlaps, evidence under an owned run and runs inside existing verification evidence.

If set, the inherited `HER_INSTALL_ROOT` must be absolute. Optionally pass `--cli <path>` to a trusted her-cli executable. Before creating either directory, the helper runs `install-root check-development` for both paths with the default install root and again with the inherited root if set. It reserves and releases an ephemeral IPv4 loopback port and retries bind failures. The service rejects port 0.

**For real recognition**, use a build with `--features sherpa` and provision `model.int8.onnx` and `tokens.txt` locally. The helper copies both files into the run and omits optional `silero_vad.onnx` so silence reaches the recognizer. Nothing downloads a model.

**Without weights**, the stock binary exits 2 before binding. The default build also exits 2 because the engine is disabled. For live protocol checks, supply the separately built [HTTP fixture](./scripts/http_fixture.rs) with `--http-bin`. It uses the crate's real server, CLI address parser and SILK decoder. Its engine advertises readiness and refuses all transcription. The helper first records the actual candidate exit, then starts this fixture only for a recognized missing prerequisite.

```powershell
node $tool launch --bin $bin --run-dir $run --evidence-dir $evidence --http-bin $fixture
```

Without either prerequisite the launch is `blocked`. Retain the state for blocked drives, the installer check and cleanup. Use fresh paths when switching profiles.

## Doctor

```powershell
node $tool doctor --state $state
```

Check the marker, manifest, binary hashes, PID, creation time, process image, listen argument, socket owner, exact health JSON and private model hashes. Read `doctor.json`. The `http-component` profile can pass server checks with `modelReady: false`. Only `sherpa` can establish model readiness. Exit 0 means pass, 1 means failure and 2 means a prerequisite is missing.

## Drive

Use the [feature index](./features/README.md). Run one drive at a time with no other clients. The worker check occupies all 16 slots for about ten seconds.

```powershell
foreach ($feature in 'health-and-tcp-limits','transcribe-error-contracts','transcribe-offline-model','installer-offline-contract') {
  node $tool drive --state $state --feature $feature
  Write-Output "$feature exit $LASTEXITCODE"
}
```

Inspect the status of every drive. The model check must be blocked without a real engine and local weights. The installer drive verifies the reviewed script and, on Windows, its missing-local-archive refusal under the disposable install root.

## Evidence

Retain `manifest.json`, `doctor.json` and `cleanup.json`. Each feature writes `proof.json`, `actions.jsonl`, `before.json`, `after.json` and `side-effects.json`. Read the profile, startup result, revision, executable digests, input hashes, expected and observed results, timings and follow-up health together. A drive replaces any previous proof with a failure record before inspection. The final result replaces that record when the drive finishes. Keep state, stderr and model copies private. Evidence omits transcript text.

## Cleanup

```powershell
node $tool cleanup --state $state
```

Always attempt cleanup after failures. Cleanup refuses teardown while `pendingLaunch` remains in state because the detached server may still be running without a verified process identity. There is **no HTTP shutdown endpoint**. Process-only teardown checks the recorded PID and creation time, confirms exit and rebinds the released port. It refuses foreign markers and any nested proof, removes only the owned run directory and checks retained proof hashes. Investigate ownership mismatches without killing other processes or removing evidence.

## Helpers

- [verify-her-voice.mjs](./scripts/verify-her-voice.mjs) dispatches commands and performs HTTP and raw TCP assertions.
- [runtime.mjs](./scripts/runtime.mjs) validates paths, manages process identity and retains evidence.
- [installer.mjs](./scripts/installer.mjs) checks installer flags, source digest, isolation and refusal.
- [http_fixture.rs](./scripts/http_fixture.rs) is an optional component entry point for a builder with the same revision's default-feature `her_voice` library. After the approved offline slot build of the library and binary, link it with the matching toolchain. Set `$out` to the profile directory containing `libher_voice.rlib` and `$fixture` to a fresh executable path in ticket storage.

```powershell
rustc --edition=2021 .agents/skills/verify-her-voice/scripts/http_fixture.rs --extern "her_voice=$out/libher_voice.rlib" -L "dependency=$out/deps" -o $fixture
```

## Stand-in Gaps

Component proofs cover HTTP, TCP and decoding only. Synthetic SILK checks the real offline response contract with Sherpa. Neither profile measures real-world speech accuracy, accents, QQ codec variations, VAD segmentation or external service delivery. The installer refusal leaves successful extraction, DLL loading, upgrade promotion and rollback unproved. No network isolation claim follows from environment settings alone.
