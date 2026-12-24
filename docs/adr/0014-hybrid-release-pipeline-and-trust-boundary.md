# Hybrid release pipeline and trust boundary

Status: accepted

## Context

H.E.R. distributes Windows bridge releases through GitHub Releases and updates side by side through `herupdate` ([ADR 0003](0003-self-update-by-trial-handover.md)). Developer checkouts may contain local changes. The owner must be able to verify exactly which workflow built the distributed files while keeping the updater signing keys offline.

## Decision

1. **Build identity.** The manual `release-build.yml` workflow checks the exact green `main` commit and builds `her.exe`, `her-cli.exe` and `herupdate.exe` with the bundled console on a GitHub-hosted Windows runner. A separate hosted job attests all three unchanged files together. Staging and publication require a verified statement for that repository, workflow identity, source ref and commit. Dry runs cannot produce release attestations.
2. **Updater trust.** The owner signs `SHA256SUMS` offline with Minisign. The detached signature verified against pinned keys in `her/release-signing/` remains the sole runtime update trust anchor. Modifying the images after the build would change their attested hashes. The pipeline leaves them without an Authenticode signature, so Windows may report an unknown publisher.
3. **Draft and approval.** Require repository release immutability and an unused tag. Stage the three images, `SHA256SUMS` and `SHA256SUMS.minisig` after checking key rotation and rehearsing the real loopback feed. The committed vault **Release go-ahead** binds the draft ID, notes digest, tag, commit, signed manifest and smoke evidence. Publication requires a separate owner decision. Recheck the downloaded draft before publishing and verify the immutable release, tag and each asset afterward. Notes can still change on GitHub. Keep the scanned text bound to approval. Ship fixes under a new version.

## Considered Options

- **Build and sign end-to-end inside GitHub Actions:** Rejected. Storing offline Minisign keys or an Authenticode certificate/token in CI secrets expands the blast radius of a CI compromise and defeats offline key custody.
- **Build release binaries locally on the developer machine:** Rejected. Clean `windows-2022` CI builds ensure reproducible inputs tied to a green `checks.yml` commit on `main`.
- **Enforce Authenticode / `WinVerifyTrust` inside `herupdate` at runtime:** Rejected. Network/OCSP/root-store variations during an unattended handover could block legitimate rollbacks or updates already authenticated by pinned offline Ed25519 keys.
