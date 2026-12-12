# Coordinator

Binding for the single Windows coordinator (`C:/her`, 48 GB, 10 cores / 20 threads, also hosts production). Core safety rules live in `AGENTS.md` and `docs/agents/production-ops.md`.

## Role and flow

1. Pick ready open issues (`docs/agents/issue-tracker.md`), claim `in-progress` and cut `her/<n>-<slug>` in `C:/her-wt/<n>` from `origin/main` or the staged integration branch below.
2. Implement directly or via subagents (`docs/agents/implementer-protocol.md`), test-first (`tdd` / `diagnosing-bugs`).
3. Apply the review and planning gates below.
4. For `her-ui/` edits, run the `her-ui/AGENTS.md` ("Local checks") suite (persisting `ui-build.log`), `python -I scripts/check-repo.py --eol-base origin/main`, and `python -I scripts/scan-public.py --root .`.
5. Merge `origin/main` (`python -I scripts/merge-check.py` with no flags during an active `MERGE_HEAD` merge; `--ours`/`--theirs`/`--base` only post-merge), push cleanly, open PR via `scripts/gh-public.ps1` from the branch worktree (no `--base`/`--head`), and wait via `scripts/ci-wait.py`.
6. Run required native/elevated checks via `scripts/cargo-slot.ps1`, and dispatch Windows `quick.yml` batches pre-merge via `python -I scripts/ci/dispatch-windows-quick.py --ref <branch> [--include-console-ui]` (which runs `scripts/ci/affected-targets.py --base origin/main --windows-only --batch-minutes 18 --max-targets 7`) whenever a PR edits `#[cfg(windows)]` code, subprocess/CLI spawn fixtures, wake/settings defaults, or poll-timing tests.
7. Merge on green gates and verify the `main` push via `scripts/ci-wait.py --workflow checks.yml --event push --sha <merge sha>`. For ordinary tickets, remove the finished worktree and local branch, then close the resolved issue. For staged tracks, follow the cleanup and closure order below.

For ordinary and staged work, leave disposable `C:/her-targets/<ticket>` directories to the [low-disk cleanup](rust-validation.md) in `scripts/cargo-slot.ps1`. Keep run evidence under `C:/her-orch/<ticket>/`.

## Review and planning gates

- Before opening a PR, have two fresh reviewers check the full diff in parallel. One checks `CODING_STANDARDS.md` and the other checks the issue, spec and Rust contracts. Include new files with `git add -N` or commit them first.
- Before merging, have reviewers verify subsequent changes and affected paths, including tests. Repeat the full review if scope changes.
- For high-risk plans and changes, ask a third independent reviewer to challenge assumptions and look for failure modes. This covers auth, tokens, ACLs, crypto, migrations, backups, restore, production ops, vendored C/FFI, new HTTP parsers and cross-module design changes with significant risk.
- Verify findings in code and file follow-up issues for non-blocking items.

## Staged tracks (`implement-spec`)

1. Use `C:/her-vault/.scratch/tracks/INDEX.md` and the track's `spec.md` to identify tickets and waves. Cut `her/<track-slug>` from `origin/main` in `C:/her-wt/<track-slug>`.
2. Before claiming a dependent ticket, check every open blocker. It must belong to the same track, be merged into this integration branch and have passing focused tests on the integrated code. Record the tested commit and evidence path in the track report. Blockers outside the track must be closed.
3. Cut ticket branches from the integration branch. Run per-ticket implementer subagents in sibling worktrees using `tdd`. Pin shared wire and JSON schemas in each parallel prompt. Workers commit on ticket branches. The coordinator merges them in order.
4. Once the wave's focused tests pass on the integration branch, remove its ticket worktrees. Delete the merged local branches with `git branch -d` from the integration worktree to check ancestry.
5. Apply the review and merge gates above to the combined PR (`Refs #...`). Keep dependency links intact and all staged tickets open until the reviewed PR merges and the `main` push checks pass. Remove the remaining worktrees and local branches, run `git fetch --prune origin` and close each resolved issue per `docs/agents/issue-tracker.md`.

## Native checks

Hosted CI runs Linux/Windows compile/lint/fmt/test shards. Run native checks locally only for Windows-specific gates (`HER-Elevated-Test`, scheduler/ACL, release proofs, production-move rehearsals) via `C:/her/scripts/cargo-slot.ps1 <ticket> <worktree> <evidence-dir> <run-name> "<cargo>"` (`docs/agents/rust-validation.md`). Never create/delete slot locks manually.

## GitHub API budget

- Limits: 5,000 REST calls/h/account + GraphQL + secondary burst limits (403/429).
- Wait for CI only via background `scripts/ci-wait.py` from `C:/her` (never poll with `gh run watch`, `--watch`, loops, or repeated `gh run view`):
  - PR: `python -I scripts/ci-wait.py --workflow checks.yml --event pull_request --sha <head sha> --timeout 7200`
  - Dispatched or rerun: `python -I scripts/ci-wait.py [--workflow checks.yml] --label <n>-<run> --timeout 7200 --run <id> [--min-attempt <n>] [...]` (`--workflow` defaults to `quick.yml`, so pass `--workflow checks.yml` for `checks.yml` runs, and `--min-attempt` when waiting past an earlier finished attempt)
- `ci-wait.py` caches 1 run list/workflow in `%LOCALAPPDATA%\her-ci-wait` (~100s min refresh, conditional requests, backs off on low budget, stops on rate-limit reset). Exits: `0` green, `1` red, `3` cancelled/other, `2` usage, `4` timeout / `5` GitHub error (restart wait). For full multi-shard `checks.yml` failure extraction without runner/artifact upload noise, run `python -I scripts/ci/summarize-failed-run.py <run-id>`.
- Read `statusCheckRollup` once pre-merge (`issue-tracker.md`); prefer GraphQL/single list queries; `gh api rate_limit` is free; keep `ci-wait.py` intervals `>= 100s`.
