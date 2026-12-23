# Coordinator

Binding for the single Windows coordinator (`C:/her`, 48 GB, 10 cores / 20 threads, also hosts production). Core safety rules live in `AGENTS.md` and `docs/agents/production-ops.md`.

## Role and flow

1. Pick ready open issues (`docs/agents/issue-tracker.md`), claim `in-progress` and cut `her/<n>-<slug>` in `C:/her-wt/<n>` from `origin/main` or the staged integration branch below.
2. Implement directly or via subagents (`docs/agents/implementer-protocol.md`), test-first (`tdd` / `diagnosing-bugs`).
3. Apply the review and planning gates below.
4. Run the local gate in `docs/agents/rust-validation.md`: repository, dependency and public scans, formatting, clippy, affected Rust targets through `scripts/cargo-slot.ps1` / `scripts/ci/run-tests.py`, applicable console checks for `her-ui/` changes, and required Windows native/elevated/scheduler/ACL/release/move proofs. Keep the commands, exits and logs under `C:/her-orch/<ticket>/`.
5. Merge `origin/main` (`python -I scripts/merge-check.py` with no flags during an active `MERGE_HEAD` merge; `--ours`/`--theirs`/`--base` only post-merge), push cleanly, and open the PR via `scripts/gh-public.ps1` from the branch worktree (no `--base`/`--head`). Do not start, dispatch or wait for hosted CI.
6. Merge only after the head contains current `origin/main`, the local gate passes on that head, Codex self-review accepts the result, and every required Neon or high-risk independent review accepts the result. For ordinary tickets, remove the finished worktree and local branch, then close the resolved issue. For staged tracks, follow the cleanup and closure order below.

For ordinary and staged work, leave disposable `C:/her-targets/<ticket>` directories to the [low-disk cleanup](rust-validation.md) in `scripts/cargo-slot.ps1`. Keep run evidence under `C:/her-orch/<ticket>/`.

## Review and planning gates

- Codex performs a self-review of the complete diff, behavior and failure paths. Before opening a PR, give the diff to fresh `agy` `gemini-4-neon-high` Standards and Spec reviewers in parallel. One checks `CODING_STANDARDS.md`; the other checks the issue, spec and Rust contracts. Include new files with `git add -N` or commit them first. Enforce mechanical read-only access with `agy --sandbox --mode plan` or an equivalent read-only tool policy, and give the reviewer only an isolated evidence packet without the checkout or writable evidence. Reviewers may read only the assigned packet; they must not create, edit or delete files, invoke shell commands, run tests, start services, contact external systems or delegate.
- Before merging, recheck subsequent changes and affected paths, including tests. Repeat full Neon coverage if scope changes. Record the actual model, coverage, findings and verdict with the local evidence; a passing test is not a review verdict.
- For high-risk plans and changes, add a fresh independent reviewer to challenge assumptions and look for failure modes. This covers auth, tokens, ACLs, crypto, migrations, backups, restore, production ops, vendored C/FFI, new HTTP parsers and cross-module design changes with significant risk.
- Verify findings in code and file follow-up issues for non-blocking items. A case described as bounded or unlikely remains a finding.

## Staged tracks (`implement-spec`)

1. Use `C:/her-vault/.scratch/tracks/INDEX.md` and the track's `spec.md` to identify tickets and waves. Cut `her/<track-slug>` from `origin/main` in `C:/her-wt/<track-slug>`.
2. Before claiming a dependent ticket, check every open blocker. It must belong to the same track, be merged into this integration branch and have passing local focused tests on the integrated code. Record the tested commit and evidence path in the track report. Blockers outside the track must be closed.
3. Cut ticket branches from the integration branch. Run per-ticket implementer subagents in sibling worktrees using `tdd`. Pin shared wire and JSON schemas in each parallel prompt. Workers commit on ticket branches. The coordinator merges them in order.
4. Once the wave's focused tests pass on the integration branch, remove its ticket worktrees. Delete the merged local branches with `git branch -d` from the integration worktree to check ancestry.
5. Apply the review and local merge gates above to the combined PR (`Refs #...`). Keep dependency links intact and all staged tickets open until the reviewed, locally validated PR merges. Remove the remaining worktrees and local branches, run `git fetch --prune origin` and close each resolved issue per `docs/agents/issue-tracker.md`.

## Local checks

Use `C:/her/scripts/cargo-slot.ps1 <ticket> <worktree> <evidence-dir> <run-name> "<cargo>"` for Windows Rust builds, lint and tests, and the host-specific commands in `docs/agents/rust-validation.md` for the complete local gate, including required native/elevated/scheduler/ACL/release/move proofs and `docs/agents/windows-native-proofs.md` procedures. Never create or delete slot locks manually.

## GitHub API budget

- Limits: 5,000 REST calls/h/account + GraphQL + secondary burst limits (403/429).
- Hosted workflows may run after a push, but agents do not start, dispatch, poll, rerun or wait for them as a merge gate. Do not read `statusCheckRollup` to decide whether a local change is ready.
- Use bounded GraphQL or single list queries for issue, PR and merge state. `gh api rate_limit` is free.
