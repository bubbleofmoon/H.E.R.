# Hybrid release pipeline and trust boundary

Status: accepted

## Context

H.E.R. distributes Windows bridge releases (`her.exe`, `her-cli.exe`, `herupdate.exe`) via GitHub Releases and updates production side-by-side through `herupdate` ([ADR 0003](0003-self-update-by-trial-handover.md)). Building releases directly on an everyday Windows development checkout risks dirty working trees or local environment drift, while signing inside GitHub Actions would place offline Minisign secret keys or Windows Authenticode credentials in CI secrets.

## Decision

1. **Hybrid CI build, offline local sign and publish.** A manual `workflow_dispatch` GitHub Actions workflow (`release-build.yml`) verifies green `checks.yml` (Linux and Windows) on an exact `main` commit, checks version/key invariants, builds clean unsigned Windows release binaries with embedded `her-ui/dist`, and uploads them as a workflow artifact. One local Windows command (`scripts/release.ps1`) downloads that artifact, applies Windows Authenticode and offline Minisign signatures, verifies everything, and stages or publishes the GitHub Release. Private keys and certificate credentials never enter the repository or CI.
2. **Split runtime vs. publish-time trust anchors.** Detached Ed25519 `SHA256SUMS.minisig` over `SHA256SUMS` (verified against pinned keys in `her/release-signing/`) is the sole runtime self-update trust anchor for `her`, `her-cli`, and `herupdate`. Windows Authenticode (`signtool verify /pa`) is signed before `SHA256SUMS` is computed and enforced as a mandatory publish-time gate in `scripts/release.ps1` (plus Windows OS/SmartScreen execution trust), rather than checked by the runtime self-updater.
3. **Draft-first staging, committed vault Release go-ahead, and immutable published tags.** `Stage` uploads the five-asset release (`her.exe`, `her-cli.exe`, `herupdate.exe`, `SHA256SUMS`, `SHA256SUMS.minisig`; `her-voice` remains outside the core bridge release) to a GitHub Release draft after running an automated loopback real-feed rehearsal with the signed `her-cli.exe`. `Approve` records a matching **Release go-ahead** in the vault referencing the `docs/release-smoke.md` evidence (and pre-`v0.1.0` security review for `v0.1.0`). `Publish` requires that committed vault receipt, re-downloads and cryptographically re-verifies the draft assets, and undrafts the release. Published tags are immutable; fixes roll forward to `vX.Y.(Z+1)`.

## Considered Options

- **Build and sign end-to-end inside GitHub Actions:** Rejected. Storing offline Minisign keys or an Authenticode certificate/token in CI secrets expands the blast radius of a CI compromise and defeats offline key custody.
- **Build release binaries locally on the developer machine:** Rejected. Clean `windows-2022` CI builds ensure reproducible inputs tied to a green `checks.yml` commit on `main`.
- **Enforce Authenticode / `WinVerifyTrust` inside `herupdate` at runtime:** Rejected. Network/OCSP/root-store variations during an unattended handover could block legitimate rollbacks or updates already authenticated by pinned offline Ed25519 keys.
