#!/usr/bin/env python3
"""Map changed repository paths to affected Cargo test targets (including Windows E2E hints).

Run: python -I scripts/ci/affected-targets.py [--base origin/main] [--windows-only] [--json] [PATHS...]
"""
from __future__ import annotations

import argparse
from collections.abc import Sequence
import json
import os
from pathlib import Path
import re
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[2]
ALWAYS_VALID_NON_INTEGRATION = ("unit", "herupdate", "memory_library")

# Ordered exact/directory rules mapping changed paths under the repo root to run-tests.py targets.
_PATH_RULES: tuple[tuple[str, tuple[str, ...]], ...] = (
    ("her/src/mode.rs", ("unit", "chat_mode_e2e", "session_turn_recovery_e2e", "mcp_core_e2e", "console_runtime_routes", "config_runtime")),
    ("her/src/config.rs", ("unit", "chat_mode_e2e", "session_turn_recovery_e2e", "mcp_core_e2e", "console_runtime_routes", "config_runtime")),
    ("her/src/social_state.rs", ("unit", "chat_mode_e2e", "session_turn_recovery_e2e", "mcp_core_e2e", "console_runtime_routes", "config_runtime")),
    ("her/src/settings.rs", ("unit", "chat_mode_e2e", "session_turn_recovery_e2e", "mcp_core_e2e", "console_runtime_routes", "config_runtime")),
    ("her/src/settings/", ("unit", "chat_mode_e2e", "session_turn_recovery_e2e", "mcp_core_e2e", "console_runtime_routes", "config_runtime")),
    ("her/src/wake.rs", ("unit", "chat_mode_e2e", "session_turn_recovery_e2e", "persona_prompt_e2e", "harness_e2e")),
    ("her/src/wake_sm.rs", ("unit", "chat_mode_e2e", "session_turn_recovery_e2e", "persona_prompt_e2e", "harness_e2e")),
    ("her/src/wake_words.rs", ("unit", "chat_mode_e2e", "persona_prompt_e2e")),
    ("her/src/chat.rs", ("unit", "chat_mode_e2e", "session_turn_recovery_e2e", "persona_prompt_e2e", "harness_e2e")),
    ("her/src/prompt.rs", ("unit", "chat_mode_e2e", "session_turn_recovery_e2e", "persona_prompt_e2e", "harness_e2e")),
    ("her/src/prompt_text.rs", ("unit", "chat_mode_e2e", "persona_prompt_e2e", "harness_e2e")),
    ("her/src/model_view.rs", ("unit", "chat_mode_e2e", "session_turn_recovery_e2e", "persona_prompt_e2e", "harness_e2e")),
    ("her/src/model_text_policy.rs", ("unit", "chat_mode_e2e", "persona_prompt_e2e", "harness_e2e")),
    ("her/src/reserved.rs", ("unit", "chat_mode_e2e", "session_turn_recovery_e2e", "persona_prompt_e2e", "harness_e2e")),
    ("her/src/reserved2.rs", ("unit", "chat_mode_e2e", "session_turn_recovery_e2e", "persona_prompt_e2e", "harness_e2e")),
    ("her/src/turn_engine.rs", ("unit", "chat_mode_e2e", "session_turn_recovery_e2e", "persona_prompt_e2e", "harness_e2e")),
    ("her/src/turn_recovery.rs", ("unit", "chat_mode_e2e", "session_turn_recovery_e2e", "persona_prompt_e2e", "harness_e2e")),
    ("her/src/pipeline.rs", ("unit", "chat_mode_e2e", "session_turn_recovery_e2e", "persona_prompt_e2e", "harness_e2e")),
    ("her/src/backend.rs", ("unit", "chat_mode_e2e", "harness_e2e", "session_turn_recovery_e2e", "isolated_live_e2e")),
    ("her/src/subprocess.rs", ("unit", "chat_mode_e2e", "harness_e2e", "supervisor_dependencies", "lifecycle_cli")),
    ("her/src/outbound_message.rs", ("unit", "chat_mode_e2e", "send_message_runtime_http", "session_turn_recovery_e2e")),
    ("her/src/send_outbox.rs", ("unit", "chat_mode_e2e", "send_message_runtime_http", "session_turn_recovery_e2e")),
    ("her/src/recorded_send.rs", ("unit", "chat_mode_e2e", "send_message_runtime_http")),
    ("her/src/console_send_guard.rs", ("unit", "chat_mode_e2e", "send_message_runtime_http", "console_runtime_routes")),
    ("her/src/live_bridge.rs", ("unit", "chat_mode_e2e", "session_turn_recovery_e2e", "persona_prompt_e2e", "harness_e2e", "isolated_live_e2e")),
    ("her/src/memory.rs", ("unit", "mcp_core_e2e", "memory_digest_e2e", "aux_mcp_e2e")),
    ("her/src/memory_actions.rs", ("unit", "mcp_core_e2e", "memory_digest_e2e", "aux_mcp_e2e")),
    ("her/src/digest.rs", ("unit", "mcp_core_e2e", "memory_digest_e2e", "aux_mcp_e2e")),
    ("her/src/digest/", ("unit", "mcp_core_e2e", "memory_digest_e2e", "aux_mcp_e2e")),
    ("her/src/mcp.rs", ("unit", "mcp_core_e2e", "mcp_runtime", "console_mcp_two_instance_acceptance")),
    ("her/src/mcp_validate.rs", ("unit", "mcp_core_e2e", "mcp_runtime")),
    ("her/src/aux_mcp.rs", ("unit", "aux_mcp_e2e", "mcp_core_e2e")),
    ("her/src/backup.rs", ("unit", "backup_restore_cli")),
    ("her/src/restore.rs", ("unit", "backup_restore_cli")),
    ("her/src/harness.rs", ("unit", "harness_e2e", "chat_mode_e2e", "session_turn_recovery_e2e")),
    ("her/src/harness/", ("unit", "harness_e2e", "chat_mode_e2e", "session_turn_recovery_e2e")),
    ("her/src/console.rs", ("unit", "console_runtime_routes", "console_auth_cli")),
    ("her/src/console/", ("unit", "console_runtime_routes")),
    ("her/src/console_auth.rs", ("unit", "console_runtime_routes", "console_auth_cli")),
    ("her/src/console_auth/", ("unit", "console_runtime_routes", "console_auth_cli")),
    ("her/src/console_access.rs", ("unit", "console_runtime_routes", "console_auth_cli")),
    ("her/src/config_tx.rs", ("unit", "console_runtime_routes", "console_auth_cli", "config_runtime")),
    ("her/src/supervisor.rs", ("unit", "supervisor_dependencies", "lifecycle_cli", "health_check")),
    ("her/src/supervisor_dependencies.rs", ("unit", "supervisor_dependencies", "dependency_versions")),
    ("her/src/supervisor_relay.rs", ("unit", "supervisor_dependencies", "lifecycle_cli", "isolated_live_e2e")),
    ("her/src/lifecycle.rs", ("unit", "lifecycle_cli", "install_root", "release_install", "health_check")),
    ("her/src/lifecycle_cli.rs", ("unit", "lifecycle_cli", "her_binaries", "retired_cli")),
    ("her/src/schedule.rs", ("unit", "scheduled_task", "console_runtime_routes")),
    ("her/src/scheduled_task.rs", ("unit", "scheduled_task", "install_root", "release_install")),
    ("her/src/process_identity.rs", ("unit", "process_identity", "supervisor_dependencies")),
    ("her/src/process_tree.rs", ("unit", "process_identity", "supervisor_dependencies", "lifecycle_cli")),
    ("her/src/release.rs", ("unit", "release_install")),
    ("her/src/release_signature.rs", ("unit", "release_install")),
    ("her/src/release_store.rs", ("unit", "release_install")),
    ("her/src/update.rs", ("unit", "release_install", "lifecycle_cli")),
    ("her/src/updater.rs", ("unit", "herupdate", "her_binaries", "release_install")),
    ("her/src/install_root.rs", ("unit", "her_binaries", "install_root", "lifecycle_cli", "scheduled_task", "supervisor_dependencies", "release_install", "health_check")),
    ("her/src/entry.rs", ("unit", "her_binaries", "install_root", "lifecycle_cli", "retired_cli", "health_check")),
    ("her/src/runtime.rs", ("unit", "runtime_context", "install_root", "config_runtime", "console_runtime_routes")),
    ("her/src/dependency.rs", ("unit", "dependency_recovery_e2e", "dependency_versions", "supervisor_dependencies")),
    ("her/src/dependency_upgrade.rs", ("unit", "dependency_recovery_e2e", "supervisor_dependencies")),
    ("her/src/dependency_watch.rs", ("unit", "dependency_recovery_e2e", "dependency_versions")),
    ("her/src/inbound.rs", ("unit", "inbound_durable_e2e", "session_turn_recovery_e2e")),
    ("her/src/turn_ledger.rs", ("unit", "inbound_durable_e2e", "session_turn_recovery_e2e")),
    ("her/src/ledger.rs", ("unit", "token_ledger_oracle_http", "session_turn_recovery_e2e")),
    ("her/src/ledger/", ("unit", "token_ledger_oracle_http", "session_turn_recovery_e2e")),
    ("her/src/voice.rs", ("unit", "voice_e2e", "console_runtime_routes")),
    ("her/src/voice_stt.rs", ("unit", "voice_e2e")),
    ("her/src/sticker.rs", ("unit", "sticker_runtime_http")),
    ("her/src/role.rs", ("unit", "role_management_runtime_http")),
    ("her/src/social_mem.rs", ("unit", "social_runtime_http", "social_state_runtime_http")),
    ("her/src/feedback.rs", ("unit", "feedback_activity_runtime_http")),
    ("her/src/activity.rs", ("unit", "feedback_activity_runtime_http")),
    ("her/src/report.rs", ("unit", "report_cli")),
    ("her/src/upstream_capture.rs", ("unit", "upstream_capture_cli")),
    ("her/tests/support/chat.rs", ("chat_mode_e2e", "harness_e2e", "persona_prompt_e2e", "session_turn_recovery_e2e", "mcp_core_e2e", "inbound_durable_e2e", "voice_e2e", "aux_mcp_e2e")),
    ("her/tests/support/", ("unit", "chat_mode_e2e", "harness_e2e", "persona_prompt_e2e", "session_turn_recovery_e2e", "console_runtime_routes", "config_runtime")),
    ("her/tests/fixtures/", ("chat_mode_e2e", "harness_e2e", "persona_prompt_e2e", "session_turn_recovery_e2e", "dependency_recovery_e2e", "voice_e2e")),
)

WINDOWS_MARKERS: tuple[str, ...] = (
    "#[cfg(windows)]",
    "cfg!(windows)",
    'target_os = "windows"',
    "powershell.exe",
    "cmd.exe",
)


def valid_targets(root: Path = ROOT) -> set[str]:
    """Return every Cargo target name recognized by scripts/ci/run-tests.py."""
    targets = set(ALWAYS_VALID_NON_INTEGRATION)
    tests_dir = root / "her" / "tests"
    if tests_dir.is_dir():
        targets.update(path.stem for path in tests_dir.glob("*.rs") if path.is_file())
    return targets


def target_has_windows_specific_tests(target: str, root: Path = ROOT) -> bool:
    """Return True if a target is unit/herupdate or an integration target with Windows-gated cases."""
    if target in ("unit", "herupdate"):
        return True
    test_file = root / "her" / "tests" / f"{target}.rs"
    if not test_file.is_file():
        return False
    text = test_file.read_text(encoding="utf-8", errors="replace")
    return any(marker in text for marker in WINDOWS_MARKERS)


def _normalize_rel(raw: str) -> str:
    rel = raw.strip().replace("\\", "/")
    while rel.startswith("./"):
        rel = rel[2:]
    return rel.lstrip("/")


def _match_path(rel: str, root: Path) -> set[str]:
    targets: set[str] = set()
    test_match = re.fullmatch(r"her/tests/([A-Za-z0-9_]+)(?:/.*)?\.rs", rel)
    if test_match and (root / "her" / "tests" / f"{test_match.group(1)}.rs").is_file():
        targets.add(test_match.group(1))
        return targets

    if rel.startswith("her-memory/") and rel.endswith((".rs", "Cargo.toml", "Cargo.lock")):
        return {"memory_library", "mcp_core_e2e", "memory_digest_e2e"}

    for prefix, mapped in _PATH_RULES:
        if prefix.endswith("/") and rel.startswith(prefix):
            targets.update(mapped)
        elif rel == prefix:
            targets.update(mapped)

    if not targets:
        if rel.startswith("her/src/") and rel.endswith(".rs"):
            targets.add("unit")
        elif rel in ("her/Cargo.toml", "Cargo.toml", "Cargo.lock"):
            targets.update(("unit", "herupdate", "memory_library"))

    return targets


def affected_targets(
    paths: Sequence[str],
    *,
    root: Path = ROOT,
    windows_only: bool = False,
) -> list[str]:
    """Map repository-relative file paths to sorted affected run-tests.py target names."""
    available = valid_targets(root)
    selected: set[str] = set()
    for raw in paths:
        rel = _normalize_rel(raw)
        if not rel:
            continue
        selected.update(_match_path(rel, root))

    selected &= available
    if windows_only:
        selected = {t for t in selected if target_has_windows_specific_tests(t, root=root)}
    return sorted(selected)


def _changed_files_from_git(root: Path, base: str) -> list[str]:
    clean_env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
    mb = subprocess.run(
        ["git", "merge-base", base, "HEAD"],
        cwd=root,
        env=clean_env,
        capture_output=True,
        text=True,
        check=False,
    )
    rev = mb.stdout.strip() if mb.returncode == 0 and mb.stdout.strip() else base

    changed: set[str] = set()
    commands = (
        ["git", "diff", "--name-only", "-z", f"{rev}..HEAD"],
        ["git", "diff", "--name-only", "-z"],
        ["git", "diff", "--name-only", "--cached", "-z"],
        ["git", "ls-files", "--others", "--exclude-standard", "-z"],
    )
    for cmd in commands:
        res = subprocess.run(cmd, cwd=root, env=clean_env, capture_output=True, check=True)
        for item in res.stdout.split(b"\0"):
            if item:
                changed.add(item.decode("utf-8", errors="replace"))
    return sorted(changed)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="List Cargo test targets affected by changed files.")
    parser.add_argument("paths", nargs="*", help="Explicit repo-relative paths (omit to diff against --base)")
    parser.add_argument("--base", default="origin/main", help="Git ref to diff against when PATHS is omitted")
    parser.add_argument("--root", type=Path, default=ROOT, help="Repository root directory")
    parser.add_argument("--windows-only", action="store_true", help="Filter to targets with Windows-specific tests")
    parser.add_argument("--json", action="store_true", help="Print JSON array instead of one target per line")
    args = parser.parse_args(argv)

    root = args.root.resolve()
    paths = list(args.paths) if args.paths else _changed_files_from_git(root, args.base)
    targets = affected_targets(paths, root=root, windows_only=args.windows_only)
    if args.json:
        print(json.dumps(targets))
    else:
        for target in targets:
            print(target)
    return 0


if __name__ == "__main__":
    sys.exit(main())
