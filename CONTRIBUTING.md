# Contributing to H.E.R.

Read AGENTS.md and the relevant docs/agents contract before changing code.
Enable the repository hooks once per clone:

```sh
git config core.hooksPath .githooks
python -I scripts/check-repo.py
python -I scripts/scan-public.py
```

`scripts/scan-public.py` enforces public-repo hygiene (secrets, digit runs of 7+, account-home paths, and quoted chat/session records) across tree, stdin, pushed blobs, and commit/tag messages; `.githooks/pre-push` runs it on every push. Post every issue, comment, or PR body through `scripts/gh-public.ps1` / `.sh` (never bare `gh` writes); the wrappers reject inline/stdin bodies, extra body files, `-F`/`-f`, attachments, and flags like `--web`/`--editor`/`--fill`, printing only finding kind and position.

Install Python 3, Node.js 24 with its bundled npm and pinned gitleaks 8.30.0 for local tooling. Install Rust stable for native Cargo checks. See [Rust build and validation](docs/agents/rust-validation.md) for the hosted job matrix, native checks and isolated fixtures.

Guard self-tests (`test_scan_public.py`, `test_pre_push_hook.py`, `test_gh_public.py`, `test_gh_public_py.py`, `test_check_repo.py` under `scripts/tests/`) require gitleaks on `PATH` or `HER_GITLEAKS` (exit 3 `scanner-missing` without it; exit 4 `gh-failed` on `gh` failure). Install pinned gitleaks via `python -I scripts/ci/install-gitleaks.py <dir>`.

Coordinators run `scripts/ci-wait.py` for rate-limited GitHub API waits (budget rules: `docs/agents/coordinator.md`; test: `python -I scripts/tests/test_ci_wait.py`).

Fixtures use short synthetic account identifiers. Numeric scan exceptions must
name a specific file/value and explain the non-account meaning. Secret scan
exceptions must be limited to a documented public protocol constant.

This project is licensed under GNU GPL-3.0-only. Preserve LICENSE and copyright notices in
NOTICE when redistributing. Publishing a repository, release or production change requires
the administrator's go-ahead.

Reusing code:

- Prefer a maintained crate over writing a well-established part.
- Copying or porting code from a permissively licensed project (MIT, Apache-2.0,
  BSD, ISC, Zlib, CC0), from any language, is allowed when no crate fits. The port
  keeps its license notice in `her/THIRD_PARTY_NOTICES.md`; for Apache-2.0 it also
  keeps the upstream NOTICE text and marks the changed files.
- Never copy or port non-commercial, proprietary, or unlicensed code. GPL-3.0-compatible
  code (including GPL-3.0, MIT, Apache-2.0, BSD, ISC, Zlib, CC0) is allowed when license
  and attribution notices are preserved.
- The qq-bridge upstream stays clean-room: features and bugs only.
