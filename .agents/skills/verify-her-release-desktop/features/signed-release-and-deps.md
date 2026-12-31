# Signed test releases and dependency upgrades

## Sub-features

Cover release discovery, installation, trust generation, key transitions, approval freshness, automatic idle gating and restore exclusion. Dependency upgrades have their own approval, pinned version and recovery path.

## How to get to it (user POV)

Compare the offered tag on Overview, System and the tray. Approve the exact displayed tag on separate installations. Verify change or revocation forces refresh. A synthetic private administrator can request `/update`. A lost reply, group request or unprivileged request must not stage an update. Check dependency status separately with `/update deps`.

## Driving it with Windows fixtures and herupdate

`node $helper drive --state $state --feature signed-release-install` returns `not-run`. For an approved offline Windows slot from the integration checkout run `python -I scripts/ci/run-tests.py --slot-ticket TICKET --slot-worktree WORKTREE --evidence FRESH_DIR --only release_install`. Require the debug test target `test --test release_install --features parity-clock,release-test-keys -- --test-threads=1`. See [slot rules](../../../../docs/agents/rust-validation.md) and `her/tests/release_install.rs`. Isolate its temp root, binaries, synthetic signing pins and loopback feed from ordinary builds.

Use fixture-owned installed CLIs for `release check --runtime-root R` and `release install --runtime-root R`. Use `--install-root I` only with the environment selector absent. Check `current` and `available` before staging, then `installed.tag` and the published directory. Require `her.exe`, `her-cli.exe`, `herupdate.exe`, `SHA256SUMS` and `SHA256SUMS.minisig`. Check semver ordering, disabled policy, malformed feed, missing assets, invalid signature, changed checksums, rotated keys, lost authority and held restore gate. Failed candidates must publish nothing. Under auto, hold a fake turn in flight, then release it and observe [handover](updater-handover-and-rollback.md) through healthy promotion or rollback.

In a separate fake SnowLuma layout use `her-cli dependencies --help`, `dependencies upgrade --help` and `dependencies upgrade snowluma --runtime-root R --archive ZIP --sha256 HASH --version VERSION`. Alternatively supply `--from-dir DIR` alone with the selected runtime. Check an exact stable version and the local manifest and checksums. Verify wrong hashes leave the pin and files unchanged. For synthetic SnowLuma and relay feeds compare candidate, approval, staged version, rewritten paths, restart health and rollback after forced failure. Check disabled SnowLuma behavior in onebot11 mode.

## Gotchas

Use only synthetic artifacts and offline feeds. The test-key feature is rejected for release builds. Never publish or invoke online release staging. A passing test feed cannot prove public keys, hosted provenance or distribution. See [release contracts](../../../../docs/agents/release-pipeline.md).
