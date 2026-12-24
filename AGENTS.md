# HER

QQ bot bridge in Rust (`her/`, `her-memory/`, `her-voice/`) (ADR 0004). Terms: `GLOSSARY.md`. Specs and validation evidence live in the vault (`docs/agents/issue-tracker.md`).

Keep files used by the Rust runtime, build, tests, CI or agent workflow; memory data is protected (`docs/adr/0001-cleanup-retention.md`).

## Public and vault

- Develop in `bubbleofmoon/H.E.R.`. GitHub Issues tracks tickets and blockers (`#N` = ticket N). See `docs/agents/issue-tracker.md` for claims and merging.
- `bubbleofmoon/H.E.R.-vault`, checked out at `C:/her-vault` (Linux `/root/her-vault`), is the vault: specs, raw validation evidence, `.scratch/`, bot memory, chat and session samples, the patched copy of SnowLuma's non-commercial code and production incident detail stay there. No vault material moves into this repository or its history, except the owner-approved default persona text (ADR 0002). Coordinators commit to the vault with the repository-level git identity set in the vault checkout by the owner, on both hosts: user name `bubbleofmoon` and the owner's GitHub noreply address.
- A public ticket, comment or commit names vault files by path only. Post every issue, comment or pull-request body through `scripts/gh-public.sh` / `.ps1`, never a bare `gh` write (`docs/agents/issue-tracker.md`); `.githooks/pre-push` scans everything a push publishes.
- The scan refuses secrets, digit runs of 7 or more without a reviewed exception, account-home paths and lines that look like quoted chat or session records. It prints a finding's kind and position, never the matched text. Fix the text; do not widen a rule.
- Production is never a development target: never write `C:/qqbot` (plus archived pre-move folders until #127), and never contact real QQ, DSH, model or TTS services from development (`docs/agents/production-ops.md`).

## DOX

- An AGENTS.md binds its subtree; read the ones on the path to what you edit. When a contract, workflow or preference changes, update the nearest doc in the same change and delete stale text. Document current contracts only, no history or decision dates (git has those).

## User Preferences

- Start every background process hidden and keep consoles closed; open a window only for an app the owner asked to open.
- Write agent-facing docs (AGENTS.md, `docs/agents/`) in English.

## Agent workflow

- Follow `docs/agents/coordinator.md` for review, local validation, merges and the GitHub API budget. Every change gets Codex self-review and a fresh `agy` Gemini Neon independent review. Run validation locally; do not wait for or gate merges on hosted CI. Never poll GitHub.
- Ordinary ticket branches (`her/<n>-<slug>` in `C:/her-wt/<ticket>`) start at `origin/main`. Merge all work through reviewed, locally validated PRs. Never push directly to `main` or force-push.
- Local validation compiles, lints, formats and runs affected tests; build/test rules and Windows shell notes live in `docs/agents/rust-validation.md`.
- A case called "bounded" or "unlikely" is a finding: fix it or name a follow-up.
- Stop only processes you started, by recorded PID and creation time, never by name or pattern. Replace scripts atomically via a temporary sibling move.
- Keep ticket run artifacts under `C:/her-orch/<ticket>/`, never in the checkout.
- Domain docs: single-context, `GLOSSARY.md` + `docs/adr/`, see `docs/agents/domain.md`.
- Staged tracks (`implement-spec`): specs and task-graph indexes live in the vault at `C:/her-vault/.scratch/tracks/INDEX.md`; follow `docs/agents/coordinator.md` for integration branches and ticket readiness.

## Child DOX Index

- [Chinese owner guide](docs/user-guide.zh-CN.md)
- `her/AGENTS.md`: Crate layout and pointers to the bridge contracts.
- `her-ui/AGENTS.md`: Embedded console UI contracts and layout.
- `docs/adr/0001-cleanup-retention.md`: Repository retention.
- `docs/adr/0002-public-repo-polyform-noncommercial.md`: Public development repo, vault and license.
- `docs/adr/0011-gpl-3-0-license.md`: GPL-3.0 license adoption.
- `docs/adr/README.md`: Architecture Decision Records index.
- `docs/agents/coordinator.md`: Coordinator workflow, review gates and GitHub API budget.
- `docs/agents/issue-tracker.md`: GitHub Issues, claims, the scanned-text rule (published text versus numeric relation and state operations), wayfinding operations and ready queries.
- `docs/agents/implementer-protocol.md`: Subagent worker context, evidence and reports.
- `docs/agents/windows-lifecycle.md`: Windows launchers and scheduler fixtures.
- `docs/agents/rust-validation.md`: Build slots and validation evidence.
- `docs/agents/windows-native-proofs.md`: Elevated tests, release proofs and move rehearsals.
- docs/agents/windows-architecture-boundary.md: Track 17 and Track 18 Windows architecture boundary and Skydive reference policy.
- `docs/agents/production-ops.md`: Public production rules; procedures live in the vault.
- `CODING_STANDARDS.md`: Review rules.
- `docs/agents/runtime-paths.md`: Runtime selection, guards and configuration.
- `docs/agents/social-state.md`: Social state and console authority.
- `docs/agents/sessions-recovery.md`: Inbound and turn durability.
- `docs/agents/harness.md`: Harness and conversation storage.
- `docs/agents/prompts-modes.md`: Prompts and participation modes.
- `docs/agents/mcp-memory.md`: MCP and memory access.
- `docs/agents/media-transport.md`: Media and voice delivery.
- `docs/agents/dependency-recovery.md`: Dependency recovery, relay health and alerts.
- `docs/agents/lifecycle-tasks.md`: Supervisor lifecycle, health check, jobs and backups.
- `docs/agents/release-pipeline.md`: Release build, offline signing, verification and publish flow.
- `docs/agents/domain.md`: Glossary and ADR conventions.
- `docs/release-smoke.md`: Release window and tray checks.
- `CONTRIBUTING.md`: Setup, repository hooks, the public scan and license notices.

Index entries are short fixed phrases naming the topic; change one only when the file's topic changes, never to list new details (details belong in the file itself).
