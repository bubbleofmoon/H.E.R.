# Release pipeline

Contract for building, signing, verifying, approving and publishing bridge releases (`vX.Y.Z`, ADR 0014).

## Release manifest and key source

- **Five-asset bridge manifest:** every release publishes `her.exe`, `her-cli.exe`, `herupdate.exe`, `SHA256SUMS` (`# HER-RELEASE <tag> <generation>`, `# HER-KEYS <primary> <backup>`, and the three SHA-256 lines), and `SHA256SUMS.minisig`. `her-voice` stays outside the core bridge release.
- **Single source of truth (`her/release-signing/`):** `primary.pub`, `backup.pub`, and `trust-generation.txt` hold the pinned production Minisign public keys and **Trust generation**. Both `her/src/release_signature.rs` (`include_str!`) and `scripts/release.ps1` / `scripts/release_pipeline.py` read them directly. `trust-generation.txt` increments only when rotating keys; key rotation requires signing the transition release with a key present in both the previous and new key sets.
- Keep private Minisign keys offline and outside both repositories and GitHub Actions.

## CI build (`.github/workflows/release-build.yml`)

- Triggered manually via `workflow_dispatch` with `tag` (`vX.Y.Z`), exact `commit_sha` (verified on `main`), and optional `dry_run` (`false` by default).
- Runs `scripts/ci/verify-release-build.py`: verifies green `checks.yml` (`checks-gate` plus all Windows test shards on `commit_sha`, unless `dry_run=true`), verifies `her/Cargo.toml` version matches `X.Y.Z`, verifies valid distinct Minisign keys with no placeholders, builds `her-ui/dist` and `cargo build --release --locked --bins` (`HER_REQUIRE_UI_DIST=1`, no test features), runs `install-root layout` and `herupdate --help` sanity checks, and uploads `her.exe`, `her-cli.exe`, `herupdate.exe`, and `build-manifest.json` as a workflow artifact. Never creates or publishes a GitHub Release.
- Real runs require `github.sha == commit_sha` on `refs/heads/main`. The dedicated attestation job downloads the build artifact by ID and attests all three unchanged executables in one statement. Dry runs omit that job.

## Local stage, approve and publish (`scripts/release.ps1`)

Use a GitHub CLI with `gh attestation verify`, `gh release verify` and `gh release verify-asset`. Confirm repository release immutability is enabled. Keep the release tag unused until publication. The images have no Authenticode publisher signature. Respect Windows policy if the system reports an unknown publisher.

1. **Stage.** Supply `-RunId`, `-Tag`, `-NotesFile` and the offline Minisign key. The script scans the notes, checks the successful workflow dispatch, manifest, keys, commit, green checks and all three file hashes. It requires verified GitHub provenance for the repository, `release-build.yml@refs/heads/main`, source digest, source ref and hosted runners before signing the manifest. It checks rotation against the previous release and runs a loopback install plus a tampered-signature refusal. It uploads exactly the five assets to a draft, checks the draft and saves the receipt. Review the draft before using `-ReplaceDraft`, which deletes the old draft. Local `-DryRun` checks artifact integrity only and permits `-ArtifactDir` without signing, executing images or uploading.
2. **Approve.** The owner checks the draft ID, notes and manifest hashes, commit and checks, supplies the [smoke evidence](../release-smoke.md) and types the exact tag. For `v0.1.0`, include the completed `security/pre-v0.1.0-review.md`. Review and commit `releases/<tag>/go-ahead.{json,md}` in the vault. Staging and approval leave the draft unpublished.
3. **Publish.** Proceed only after the owner separately decides to publish. Require the matching clean, committed approval. The script downloads all five assets and repeats the manifest signature, provenance and key rotation checks. It rechecks policy and draft contents immediately before publishing by approved release ID. It then verifies the immutable release and tag, and runs `gh release verify-asset` on every file.
4. **Verify.** On uncertain status or a post-publication failure, halt distribution. Run `scripts/release.ps1 -Action Verify -Tag <tag>` with the same vault and Minisign paths. This read-only action requires a published release and a committed approval. It downloads the five files again and verifies the release, tag, notes, digests, signature and build provenance. A failure requires investigation. Never replace a published tag.

## Standing security re-review trigger

- Re-run the security review (`C:/her-vault/security/pre-v0.1.0-review.md` and follow-up records) whenever a change touches any of the five shipped security surfaces: (1) release & update chain, (2) console auth & tokens, (3) exposed HTTP routes, (4) MCP & harness tool permissions, or (5) backup & restore (including archive extraction bounds).
