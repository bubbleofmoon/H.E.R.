# Release pipeline

Contract for building, signing, verifying, approving and publishing bridge releases (`vX.Y.Z`, ADR 0014).

## Release manifest and key source

- **Five-asset bridge manifest:** every release publishes `her.exe`, `her-cli.exe`, `herupdate.exe`, `SHA256SUMS` (`# HER-RELEASE <tag> <generation>`, `# HER-KEYS <primary> <backup>`, and the three SHA-256 lines), and `SHA256SUMS.minisig`. `her-voice` stays outside the core bridge release.
- **Single source of truth (`her/release-signing/`):** `primary.pub`, `backup.pub`, and `trust-generation.txt` hold the pinned production Minisign public keys and **Trust generation**. Both `her/src/release_signature.rs` (`include_str!`) and `scripts/release.ps1` / `scripts/release_pipeline.py` read them directly. `trust-generation.txt` increments only when rotating keys; key rotation requires signing the transition release with a key present in both the previous and new key sets.
- **Key custody:** private Minisign keys and Windows Authenticode certificates/tokens stay outside `C:/her`, `C:/her-vault`, and GitHub Actions.

## CI build (`.github/workflows/release-build.yml`)

- Triggered manually via `workflow_dispatch` with `tag` (`vX.Y.Z`), exact `commit_sha` (verified on `main`), and optional `dry_run` (`false` by default).
- Runs `scripts/ci/verify-release-build.py`: verifies green `checks.yml` (`checks-gate` plus all Windows test shards on `commit_sha`, unless `dry_run=true`), verifies `her/Cargo.toml` version matches `X.Y.Z`, verifies valid distinct Minisign keys with no placeholders, builds `her-ui/dist` and `cargo build --release --locked --bins` (`HER_REQUIRE_UI_DIST=1`, no test features), runs `install-root layout` and `herupdate --help` sanity checks, and uploads `her.exe`, `her-cli.exe`, `herupdate.exe`, and `build-manifest.json` as a workflow artifact. Never creates or publishes a GitHub Release.

## Local stage, approve and publish (`scripts/release.ps1`)

- **`Stage`:** downloads the `release-build.yml` artifact (requiring `headBranch == 'main'` unless `-DryRun`, or accepts `-ArtifactDir` only with `-DryRun`), verifies `build-manifest.json`, Authenticode-signs the three executables with `signtool.exe` (`/fd SHA256`, RFC 3161 `/tr ... /td SHA256`) and runs `signtool verify /pa` (in `-DryRun`, accepts a local self-signed cert and blocks any GitHub upload), generates `SHA256SUMS`, signs `SHA256SUMS.minisig` offline with `minisign`, checks rotation compatibility against the latest published GitHub Release, runs `scripts/release_pipeline.py rehearse-feed` (positive `her-cli release install` and 1-byte tampered-signature `release check` refusal against a loopback GitHub Releases JSON array), scans `-NotesFile` via `scripts/scan-public.py` + `gitleaks`, and uploads the five assets to a **draft** GitHub Release targeting `commit_sha`. Re-staging an existing draft requires `-ReplaceDraft`; published tags are refused.
- **`Approve`:** owner-interactive step that reads the local staging receipt, requires typing `<tag>` and supplying an existing `docs/release-smoke.md` evidence path (plus the closed `pre-v0.1.0-review.md` path for `v0.1.0`), and writes `C:/her-vault/releases/<tag>/go-ahead.{json,md}` without auto-committing.
- **`Publish`:** requires the matching **Release go-ahead** receipt committed cleanly in `C:/her-vault` (`git status` clean and tracked), re-downloads all five assets from the GitHub draft, cryptographically re-verifies `SHA256SUMS`, `SHA256SUMS.minisig`, `signtool verify /pa`, and `target_commitish`, and undrafts the release.

## Standing security re-review trigger

- Re-run the security review (`C:/her-vault/security/pre-v0.1.0-review.md` and follow-up records) whenever a change touches any of the five shipped security surfaces: (1) release & update chain, (2) console auth & tokens, (3) exposed HTTP routes, (4) MCP & harness tool permissions, or (5) backup & restore (including archive extraction bounds).
