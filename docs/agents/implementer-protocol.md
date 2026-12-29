# Implementer protocol

Binding for subagents working on a ticket. Core rules live in `AGENTS.md`, `CODING_STANDARDS.md`, `docs/agents/coordinator.md`, and `docs/agents/rust-validation.md`.

## Context and workspace

- Read `AGENTS.md`, the nearest crate `AGENTS.md`, `docs/agents/rust-validation.md`, the matching vault spec (`C:/her-vault/.scratch/<feature>/spec.md`), the GitHub issue, `GLOSSARY.md`, and relevant ADRs.
- Work only in the assigned worktree (`C:/her-wt/<ticket>`) on branch `her/<n>-<slug>` (`origin/main` or the coordinator's integration branch). Keep temporary files and validation output under `C:/her-orch/<ticket>/`.
- Only the coordinator posts to GitHub, opens/merges PRs, or runs `scripts/ci-wait.py`. Workers never poll GitHub or wait for hosted CI; wait for background `cargo-slot.ps1` runs without polling.

## Execution and pre-review checks

- Write a failing test first (`tdd`), cover all valid inputs without stubs or skips, and list out-of-scope defects with `file:line`.
- Before reporting ready: grep sibling callers of changed admission/token/mode guards, run affected sibling E2E tests for shared contract changes, re-capture a failing red receipt when tests/fixtures change, persist `ui-build.log` under `C:/her-orch/<ticket>/evidence/` for `her-ui/` changes, and supply the committed diff for coordinator reviews.

## Report

Back every claim with an exact command, exit code, log path, and proof line (or `file:line` for reads). Mark unrun items as `not run` / `not verified`.

```text
Ticket: <NN>   Branch: <branch>   Base commit: <hash>   Changed files: <list>
AC1: met | partial | not met   evidence: <command> -> exit <code>, <log path>, "<proof line>"
Changed existing tests: <name: why justified> or none
Shared-file edits: <file: what> or none
Not verified / not run: <items> or none
Open or blocked: <items> or none
```

Keep `C:/her-orch/<ticket>/PROGRESS.md` updated during multi-step work so any resumed run picks up cleanly.
