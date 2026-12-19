#!/usr/bin/env python3
"""Map changed repository paths to affected Cargo test targets (including Windows E2E hints).

Run: python -I scripts/ci/affected-targets.py [--base origin/main] [--windows-only] [--json] [PATHS...]
"""
from __future__ import annotations

import argparse
from collections.abc import Sequence
import importlib.util
import json
import math
import os
from pathlib import Path
import re
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[2]
ALWAYS_VALID_NON_INTEGRATION = ("unit", "herupdate", "memory_library", "voice_helper", "control_stop")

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
    ("her/src/rules.rs", ("unit", "crisis_rule_e2e", "chat_mode_e2e", "persona_prompt_e2e", "companion_faithfulness_e2e")),
    ("her/src/console_rules.rs", ("unit", "crisis_rule_e2e", "console_runtime_routes")),
    ("her/src/faithfulness.rs", ("unit", "companion_faithfulness_e2e", "persona_suggestions_e2e")),
    ("her/src/faithfulness_eval.rs", ("unit", "companion_faithfulness_e2e")),
    ("her/src/persona.rs", ("unit", "persona_prompt_e2e", "persona_suggestions_e2e", "companion_faithfulness_e2e", "session_turn_recovery_e2e")),
    ("her/src/persona_command.rs", ("unit", "persona_prompt_e2e", "persona_suggestions_e2e")),
    ("her/src/persona_suggestions.rs", ("unit", "persona_suggestions_e2e", "companion_faithfulness_e2e")),
    ("her/src/console_persona.rs", ("unit", "console_runtime_routes", "persona_suggestions_e2e")),
    ("her/src/console_schedule.rs", ("unit", "console_runtime_routes", "scheduled_task")),
    ("her/src/chat.rs", ("unit", "chat_mode_e2e", "session_turn_recovery_e2e", "persona_prompt_e2e", "harness_e2e")),
    ("her/src/prompt.rs", ("unit", "chat_mode_e2e", "session_turn_recovery_e2e", "persona_prompt_e2e", "harness_e2e")),
    ("her/src/prompt_text.rs", ("unit", "chat_mode_e2e", "persona_prompt_e2e", "harness_e2e")),
    ("her/src/model_view.rs", ("unit", "chat_mode_e2e", "session_turn_recovery_e2e", "persona_prompt_e2e", "harness_e2e")),
    ("her/src/model_text_policy.rs", ("unit", "chat_mode_e2e", "persona_prompt_e2e", "harness_e2e")),
    ("her/src/model_failure.rs", ("unit", "chat_mode_e2e", "harness_e2e", "inbound_durable_e2e", "dependency_recovery_e2e")),
    ("her/src/reserved2.rs", ("unit", "chat_mode_e2e", "session_turn_recovery_e2e", "persona_prompt_e2e", "harness_e2e", "inbound_durable_e2e")),
    ("her/src/turn_engine.rs", ("unit", "chat_mode_e2e", "session_turn_recovery_e2e", "persona_prompt_e2e", "harness_e2e", "inbound_durable_e2e")),
    ("her/src/turn_recovery.rs", ("unit", "chat_mode_e2e", "session_turn_recovery_e2e", "persona_prompt_e2e", "harness_e2e")),
    ("her/src/pipeline.rs", ("unit", "chat_mode_e2e", "session_turn_recovery_e2e", "persona_prompt_e2e", "harness_e2e")),
    ("her/src/subprocess.rs", ("unit", "chat_mode_e2e", "harness_e2e", "supervisor_dependencies", "lifecycle_cli")),
    ("her/src/outbound_message.rs", ("unit", "chat_mode_e2e", "send_message_runtime_http", "session_turn_recovery_e2e")),
    ("her/src/send_outbox.rs", ("unit", "chat_mode_e2e", "send_message_runtime_http", "session_turn_recovery_e2e")),
    ("her/src/recorded_send.rs", ("unit", "chat_mode_e2e", "send_message_runtime_http")),
    ("her/src/console_send_guard.rs", ("unit", "chat_mode_e2e", "send_message_runtime_http", "console_runtime_routes")),
    ("her/src/onebot.rs", ("unit", "onebot11_fallback_e2e", "chat_mode_e2e", "send_message_runtime_http", "health_check")),
    ("her/src/live_bridge.rs", ("unit", "chat_mode_e2e", "session_turn_recovery_e2e", "persona_prompt_e2e", "harness_e2e", "isolated_live_e2e")),
    ("her/src/memory.rs", ("unit", "mcp_core_e2e", "memory_digest_e2e", "memory_migration_e2e", "aux_mcp_e2e")),
    ("her/src/memory_actions.rs", ("unit", "mcp_core_e2e", "memory_digest_e2e", "aux_mcp_e2e", "console_runtime_routes", "mcp_runtime", "console_mcp_two_instance_acceptance")),
    ("her/src/digest.rs", ("unit", "mcp_core_e2e", "memory_digest_e2e", "aux_mcp_e2e")),
    ("her/src/digest/", ("unit", "mcp_core_e2e", "memory_digest_e2e", "aux_mcp_e2e")),
    ("her/src/mcp.rs", ("unit", "mcp_core_e2e", "mcp_runtime", "console_mcp_two_instance_acceptance")),
    ("her/src/mcp_validate.rs", ("unit", "mcp_core_e2e", "mcp_runtime")),
    ("her/src/aux_mcp.rs", ("unit", "aux_mcp_e2e", "mcp_core_e2e")),
    ("her/src/qq_tools.rs", ("unit", "mcp_core_e2e", "mcp_runtime", "harness_e2e", "console_mcp_two_instance_acceptance")),
    ("her/spec/tools-snowluma-safe.json", ("unit", "mcp_core_e2e", "harness_e2e")),
    ("her/src/backup.rs", ("unit", "backup_restore_cli")),
    ("her/src/restore.rs", ("unit", "backup_restore_cli", "health_check", "console_runtime_routes")),
    ("her/src/harness.rs", ("unit", "harness_e2e", "chat_mode_e2e", "session_turn_recovery_e2e")),
    ("her/src/harness/", ("unit", "harness_e2e", "chat_mode_e2e", "session_turn_recovery_e2e")),
    ("her/src/console.rs", ("unit", "console_runtime_routes", "console_auth_cli")),
    ("her/src/console/", ("unit", "console_runtime_routes")),
    ("her/src/console_front.rs", ("unit", "console_runtime_routes", "console_auth_cli")),
    ("her/src/console_auth.rs", ("unit", "console_runtime_routes", "console_auth_cli")),
    ("her/src/console_auth/", ("unit", "console_runtime_routes", "console_auth_cli")),
    ("her/src/console_access.rs", ("unit", "console_runtime_routes", "console_auth_cli")),
    ("her/src/text_util.rs", ("unit", "chat_mode_e2e", "console_runtime_routes", "persona_prompt_e2e", "role_management_runtime_http", "social_runtime_http", "social_state_runtime_http")),
    ("her/src/config_tx.rs", ("unit", "console_runtime_routes", "console_auth_cli", "config_runtime")),
    ("her/src/supervisor.rs", ("unit", "supervisor_dependencies", "lifecycle_cli", "health_check")),
    ("her/src/supervisor_dependencies.rs", ("unit", "supervisor_dependencies", "dependency_versions")),
    ("her/src/supervisor_relay.rs", ("unit", "supervisor_dependencies", "lifecycle_cli", "isolated_live_e2e")),
    ("her/src/supervisor_voice.rs", ("unit", "supervisor_dependencies", "lifecycle_cli", "health_check")),
    ("her/src/lifecycle.rs", ("unit", "lifecycle_cli", "install_root", "release_install", "health_check")),
    ("her/src/lifecycle_cli.rs", ("unit", "lifecycle_cli", "her_binaries", "retired_cli")),
    ("her/src/health_check.rs", ("unit", "health_check", "onebot11_fallback_e2e", "dependency_versions")),
    ("her/src/qq_login.rs", ("unit", "onebot11_fallback_e2e", "console_runtime_routes")),
    ("her/src/schedule.rs", ("unit", "scheduled_task", "console_runtime_routes")),
    ("her/src/scheduled_task.rs", ("unit", "scheduled_task", "install_root", "release_install")),
    ("her/src/process_identity.rs", ("unit", "process_identity", "supervisor_dependencies")),
    ("her/src/process_tree.rs", ("unit", "process_identity", "supervisor_dependencies", "lifecycle_cli")),
    ("her/src/guarded_file.rs", ("unit", "herupdate", "install_root", "release_install", "backup_restore_cli", "lifecycle_cli", "config_runtime")),
    ("her/src/guarded_fetch.rs", ("unit", "sticker_runtime_http", "mcp_core_e2e", "console_runtime_routes", "release_install", "harness_e2e", "chat_mode_e2e")),
    ("her/src/handover.rs", ("herupdate", "release_install", "lifecycle_cli")),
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
    ("her/src/gateway_health.rs", ("unit", "onebot11_fallback_e2e", "dependency_recovery_e2e", "console_runtime_routes")),
    ("her/src/snowluma_heal.rs", ("unit", "onebot11_fallback_e2e", "dependency_recovery_e2e")),
    ("her/src/inbound.rs", ("unit", "inbound_durable_e2e", "session_turn_recovery_e2e")),
    ("her/src/turn_ledger.rs", ("unit", "inbound_durable_e2e", "session_turn_recovery_e2e")),
    ("her/src/ledger.rs", ("unit", "token_ledger_oracle_http", "session_turn_recovery_e2e")),
    ("her/src/ledger/", ("unit", "token_ledger_oracle_http", "session_turn_recovery_e2e")),
    ("her/src/voice.rs", ("unit", "voice_e2e", "console_runtime_routes")),
    ("her/src/voice_delivery.rs", ("unit", "voice_e2e", "mcp_core_e2e", "harness_e2e", "console_runtime_routes")),
    ("her/src/voice_stt.rs", ("unit", "voice_e2e", "chat_mode_e2e")),
    ("her/src/voice_tts.rs", ("unit", "voice_e2e", "console_runtime_routes")),
    ("her/src/wake_snapshot.rs", ("unit", "companion_faithfulness_e2e", "console_runtime_routes", "persona_prompt_e2e")),
    ("her/src/reply_timing.rs", ("unit", "offline_eval_cli_e2e", "console_runtime_routes")),
    ("her/src/evolution_store.rs", ("unit", "persona_suggestions_e2e", "playbook_proposals_e2e", "hand_skills_e2e", "backup_restore_cli", "console_runtime_routes")),
    ("her/src/evolution_ledger.rs", ("unit", "persona_suggestions_e2e", "playbook_proposals_e2e", "hand_skills_e2e", "console_runtime_routes")),
    ("her/src/console_evolution.rs", ("unit", "console_runtime_routes", "persona_suggestions_e2e", "playbook_proposals_e2e", "hand_skills_e2e")),
    ("her/src/regression_gate/", ("unit", "persona_suggestions_e2e", "companion_faithfulness_e2e", "playbook_proposals_e2e", "hand_skills_e2e")),
    ("her/src/local_egress.rs", ("unit", "offline_eval_cli_e2e", "playbook_proposals_e2e", "hand_skills_e2e", "harness_e2e")),
    ("her/src/playbook.rs", ("unit", "playbook_proposals_e2e", "offline_eval_cli_e2e", "memory_digest_e2e", "harness_e2e")),
    ("her/src/console_playbook.rs", ("unit", "console_runtime_routes", "playbook_proposals_e2e")),
    ("her/src/eval/", ("unit", "offline_eval_cli_e2e")),
    ("her/src/console_eval.rs", ("unit", "console_runtime_routes", "offline_eval_cli_e2e")),
    ("her/src/hand_skills.rs", ("unit", "hand_skills_e2e")),
    ("her/src/console_skills.rs", ("unit", "console_runtime_routes", "hand_skills_e2e")),
    ("her/src/sticker.rs", ("unit", "sticker_runtime_http")),
    ("her/src/role_han_order.txt", ("unit", "voice_e2e")),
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


def _match_path(rel: str, root: Path) -> tuple[set[str], set[str]]:
    targets: set[str] = set()
    direct_tests: set[str] = set()
    if rel == "her/examples/control_stop.rs" or (rel.startswith("her/examples/control_stop/") and rel.endswith(".rs")):
        return {"control_stop"}, {"control_stop"}

    test_match = re.fullmatch(r"her/tests/([A-Za-z0-9_]+)(?:/.*)?\.rs", rel)
    if test_match and (root / "her" / "tests" / f"{test_match.group(1)}.rs").is_file():
        stem = test_match.group(1)
        targets.add(stem)
        direct_tests.add(stem)
        return targets, direct_tests

    if rel.startswith("her-memory/") and rel.endswith((".rs", "Cargo.toml", "Cargo.lock")):
        return {"memory_library", "mcp_core_e2e", "memory_digest_e2e", "memory_migration_e2e"}, direct_tests

    if rel.startswith("her-voice/") and rel.endswith((".rs", ".c", ".h", "Cargo.toml", "Cargo.lock")):
        return {"voice_helper"}, direct_tests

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

    return targets, direct_tests


def _load_ci_suite():
    try:
        import ci_suite  # type: ignore[import-not-found]
        return ci_suite
    except ImportError:
        suite_path = Path(__file__).resolve().with_name("ci_suite.py")
        spec = importlib.util.spec_from_file_location("ci_suite", suite_path)
        assert spec is not None and spec.loader is not None, f"missing {suite_path}"
        module = importlib.util.module_from_spec(spec)
        sys.modules["ci_suite"] = module
        spec.loader.exec_module(module)
        return module


def pack_batches(targets: Sequence[str], *, max_minutes: float = 25.0, max_targets: int = 7) -> list[list[str]]:
    """Pack targets into comma-ready quick.yml batches bounded by ci_suite.WEIGHTS and max_targets."""
    if not math.isfinite(max_minutes) or max_minutes <= 0:
        raise ValueError("max_minutes must be a finite positive number")
    if not isinstance(max_targets, int) or isinstance(max_targets, bool) or max_targets < 1:
        raise ValueError("max_targets must be a positive integer")
    suite = _load_ci_suite()
    weights = suite.WEIGHTS
    default_weight = suite.DEFAULT_WEIGHT

    ordered = sorted(
        dict.fromkeys(targets),
        key=lambda target: (-weights.get(target, default_weight), target),
    )
    bins: list[tuple[float, list[str]]] = []
    for target in ordered:
        weight = weights.get(target, default_weight)
        placed = False
        for idx, (used, items) in enumerate(bins):
            if used + weight <= max_minutes + 1e-9 and len(items) < max_targets:
                items.append(target)
                bins[idx] = (used + weight, items)
                placed = True
                break
        if not placed:
            bins.append((weight, [target]))

    packed = [(used, sorted(items)) for used, items in bins]
    packed.sort(key=lambda entry: (-entry[0], entry[1][0]))
    return [items for _, items in packed]


def affected_targets(
    paths: Sequence[str],
    *,
    root: Path = ROOT,
    windows_only: bool = False,
) -> list[str]:
    """Map repository-relative file paths to sorted affected run-tests.py target names."""
    available = valid_targets(root)
    selected: set[str] = set()
    direct_tests: set[str] = set()
    for raw in paths:
        rel = _normalize_rel(raw)
        if not rel:
            continue
        matched, direct = _match_path(rel, root)
        selected.update(matched)
        direct_tests.update(direct)

    selected &= available
    if windows_only:
        selected = {
            t for t in selected if t in direct_tests or target_has_windows_specific_tests(t, root=root)
        }
    return sorted(selected)


def changed_files_from_git(root: Path, base: str) -> list[str]:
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
    parser.add_argument(
        "--batch-minutes",
        type=float,
        default=None,
        help="Pack affected targets into quick.yml batches bounded by ci_suite weights (minutes)",
    )
    parser.add_argument(
        "--max-targets",
        type=int,
        default=7,
        help="Maximum targets allowed in a single --batch-minutes batch (default: 7)",
    )
    parser.add_argument("--json", action="store_true", help="Print JSON array instead of one target per line")
    args = parser.parse_args(argv)

    if args.batch_minutes is not None and (not math.isfinite(args.batch_minutes) or args.batch_minutes <= 0):
        parser.error("--batch-minutes must be a finite positive number")
    if args.max_targets < 1:
        parser.error("--max-targets must be >= 1")

    root = args.root.resolve()
    paths = list(args.paths) if args.paths else changed_files_from_git(root, args.base)
    targets = affected_targets(paths, root=root, windows_only=args.windows_only)
    if args.batch_minutes is not None:
        batches = pack_batches(targets, max_minutes=args.batch_minutes, max_targets=args.max_targets)
        if args.json:
            print(json.dumps(batches))
        else:
            for batch in batches:
                print(",".join(batch))
        return 0
    if args.json:
        print(json.dumps(targets))
    else:
        for target in targets:
            print(target)
    return 0


if __name__ == "__main__":
    sys.exit(main())
