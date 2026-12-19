#!/usr/bin/env python3
"""Tests for scripts/ci/affected-targets.py.

Run: python -I scripts/tests/test_affected_targets.py
"""
from __future__ import annotations

import importlib.util
from pathlib import Path
import sys
import unittest

ROOT = Path(__file__).resolve().parent.parent.parent
SCRIPT = ROOT / "scripts" / "ci" / "affected-targets.py"


def load_module():
    spec = importlib.util.spec_from_file_location("affected_targets", SCRIPT)
    assert spec is not None and spec.loader is not None, f"missing {SCRIPT}"
    mod = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = mod
    spec.loader.exec_module(mod)
    return mod


class AffectedTargetsTests(unittest.TestCase):
    def test_every_configured_rule_path_and_target_exists_on_disk(self):
        mod = load_module()
        valid = mod.valid_targets(ROOT)
        for prefix, mapped in mod._PATH_RULES:
            if prefix.endswith("/"):
                self.assertTrue((ROOT / prefix.rstrip("/")).is_dir(), f"missing rule directory {prefix!r}")
            else:
                self.assertTrue((ROOT / prefix).is_file(), f"missing rule file {prefix!r}")
            for target in mapped:
                self.assertIn(target, valid, f"rule {prefix!r} references unknown target {target!r}")

    def test_wake_settings_supervisor_and_mode_map_to_windows_e2e_targets(self):
        mod = load_module()
        for rel in ("her/src/wake.rs", "her/src/settings/registry/social.rs", "her/src/mode.rs"):
            all_targets = mod.affected_targets([rel], root=ROOT, windows_only=False)
            self.assertIn("chat_mode_e2e", all_targets, rel)
            win_targets = mod.affected_targets([rel], root=ROOT, windows_only=True)
            self.assertIn(
                "session_turn_recovery_e2e",
                win_targets,
                f"windows filter dropped session_turn_recovery_e2e for {rel}",
            )
        sup = mod.affected_targets(["her/src/supervisor_dependencies.rs"], root=ROOT, windows_only=True)
        self.assertIn("supervisor_dependencies", sup)
        deps = mod.affected_targets(["her/src/dependency.rs"], root=ROOT, windows_only=True)
        self.assertIn("dependency_versions", deps)

    def test_direct_integration_test_submodules_and_memory_crate_paths(self):
        mod = load_module()
        self.assertEqual(mod.affected_targets(["her/tests/chat_mode_e2e.rs"], root=ROOT), ["chat_mode_e2e"])
        self.assertEqual(
            mod.affected_targets(["her/tests/inbound_durable_e2e/cases.rs"], root=ROOT),
            ["inbound_durable_e2e"],
        )
        mem = mod.affected_targets(["her-memory/src/lib.rs"], root=ROOT)
        self.assertIn("memory_library", mem)
        self.assertIn("mcp_core_e2e", mem)
        self.assertEqual(mod.affected_targets(["her-voice/src/silk.rs"], root=ROOT), ["voice_helper"])

    def test_control_stop_example_and_modules_select_the_example(self):
        mod = load_module()
        for path in ("her/examples/control_stop.rs", "her/examples/control_stop/windows.rs"):
            for windows_only in (False, True):
                self.assertEqual(mod.affected_targets([path], windows_only=windows_only), ["control_stop"], path)
        self.assertEqual(mod.affected_targets(["her/examples/control_stop/README.md"]), [])

    def test_docs_and_dotfiles_preserve_path_and_map_empty(self):
        mod = load_module()
        self.assertEqual(mod._normalize_rel("./.github/workflows/checks.yml"), ".github/workflows/checks.yml")
        self.assertEqual(
            mod.affected_targets(
                ["README.md", "docs/agents/coordinator.md", ".github/workflows/checks.yml", "scripts/gh-public.sh"],
                root=ROOT,
            ),
            [],
        )

    def test_guarded_front_handover_and_preset_rules(self):
        mod = load_module()
        self.assertEqual(
            mod.affected_targets(["her/src/guarded_file.rs"], root=ROOT),
            ["backup_restore_cli", "config_runtime", "herupdate", "install_root", "lifecycle_cli", "release_install", "unit"],
        )
        self.assertEqual(
            mod.affected_targets(["her/src/guarded_fetch.rs"], root=ROOT),
            ["chat_mode_e2e", "console_runtime_routes", "harness_e2e", "mcp_core_e2e", "release_install", "sticker_runtime_http", "unit"],
        )
        self.assertEqual(
            mod.affected_targets(["her/src/console_front.rs"], root=ROOT),
            ["console_auth_cli", "console_runtime_routes", "unit"],
        )
        self.assertEqual(
            mod.affected_targets(["her/src/handover.rs"], root=ROOT),
            ["herupdate", "lifecycle_cli", "release_install"],
        )
        self.assertEqual(
            mod.affected_targets(["her/src/text_util.rs"], root=ROOT),
            ["chat_mode_e2e", "console_runtime_routes", "persona_prompt_e2e", "role_management_runtime_http", "social_runtime_http", "social_state_runtime_http", "unit"],
        )
        self.assertIn("console_runtime_routes", mod.affected_targets(["her/src/memory_actions.rs"], root=ROOT))
        self.assertIn("health_check", mod.affected_targets(["her/src/restore.rs"], root=ROOT))
        for src in ("her/src/turn_engine.rs", "her/src/reserved2.rs", "her/src/model_failure.rs"):
            self.assertIn("inbound_durable_e2e", mod.affected_targets([src], root=ROOT), src)
        self.assertIn("dependency_recovery_e2e", mod.affected_targets(["her/src/model_failure.rs"], root=ROOT))

    def test_onebot_health_and_tool_rules_and_direct_tests_survive_windows_filter(self):
        mod = load_module()
        expected = {
            "her/src/health_check.rs": {"unit", "health_check", "onebot11_fallback_e2e", "dependency_versions"},
            "her/src/onebot.rs": {"unit", "onebot11_fallback_e2e", "chat_mode_e2e", "send_message_runtime_http", "health_check"},
            "her/src/gateway_health.rs": {"unit", "onebot11_fallback_e2e", "dependency_recovery_e2e", "console_runtime_routes"},
            "her/src/qq_login.rs": {"unit", "onebot11_fallback_e2e", "console_runtime_routes"},
            "her/src/snowluma_heal.rs": {"unit", "onebot11_fallback_e2e", "dependency_recovery_e2e"},
            "her/src/qq_tools.rs": {"unit", "mcp_core_e2e", "mcp_runtime", "harness_e2e", "console_mcp_two_instance_acceptance"},
        }
        for path, targets in expected.items():
            got = set(mod.affected_targets([path], root=ROOT))
            self.assertTrue(targets.issubset(got), f"{path}: expected {targets} in {got}")

        win_direct = mod.affected_targets(["her/tests/onebot11_fallback_e2e.rs"], root=ROOT, windows_only=True)
        self.assertEqual(win_direct, ["onebot11_fallback_e2e"])

        self.assertEqual(
            mod.affected_targets(["her/spec/tools-snowluma-safe.json"], root=ROOT),
            ["harness_e2e", "mcp_core_e2e", "unit"],
        )

        split = mod.pack_batches(["chat_mode_e2e", "lifecycle_cli", "sticker_runtime_http", "unit"], max_minutes=18.0)
        self.assertGreaterEqual(len(split), 2)
        self.assertFalse(any("chat_mode_e2e" in b and "unit" in b for b in split), split)

    def test_pack_batches_splits_heavy_windows_sets_and_rejects_bad_limits(self):
        mod = load_module()
        self.assertEqual(mod.pack_batches([], max_minutes=25), [])

        heavy_eight = [
            "chat_mode_e2e",
            "supervisor_dependencies",
            "console_runtime_routes",
            "session_turn_recovery_e2e",
            "release_install",
            "harness_e2e",
            "persona_prompt_e2e",
            "send_message_runtime_http",
        ]
        batches = mod.pack_batches(heavy_eight, max_minutes=25.0)
        self.assertGreaterEqual(len(batches), 3)
        self.assertEqual(sorted(t for b in batches for t in b), sorted(heavy_eight))
        weights = mod._load_ci_suite().WEIGHTS
        default_w = mod._load_ci_suite().DEFAULT_WEIGHT
        for batch in batches:
            self.assertEqual(batch, sorted(batch))
            self.assertLessEqual(sum(weights.get(t, default_w) for t in batch), 25.0 + 1e-9)

        # Single oversized target still gets its own batch.
        oversized = mod.pack_batches(["session_turn_recovery_e2e", "persona_prompt_e2e"], max_minutes=10.0)
        self.assertEqual(oversized, [["session_turn_recovery_e2e"], ["persona_prompt_e2e"]])

        for bad in (0, -5, float("nan"), float("inf")):
            with self.assertRaises(ValueError):
                mod.pack_batches(["unit"], max_minutes=bad)
        for bad_max in (0, -1, True):
            with self.assertRaises(ValueError):
                mod.pack_batches(["unit"], max_minutes=18.0, max_targets=bad_max)

    def test_track04_rules_and_max_targets_cap(self):
        mod = load_module()
        rules_targets = set(mod.affected_targets(["her/src/rules.rs"], root=ROOT))
        self.assertTrue({"crisis_rule_e2e", "companion_faithfulness_e2e"}.issubset(rules_targets))
        faith_targets = set(mod.affected_targets(["her/src/faithfulness.rs"], root=ROOT))
        self.assertTrue({"companion_faithfulness_e2e", "persona_suggestions_e2e"}.issubset(faith_targets))
        ps_targets = set(mod.affected_targets(["her/src/persona_suggestions.rs"], root=ROOT))
        self.assertIn("persona_suggestions_e2e", ps_targets)
        mem_targets = set(mod.affected_targets(["her/src/memory.rs"], root=ROOT))
        self.assertIn("memory_migration_e2e", mem_targets)
        mig_targets = set(mod.affected_targets(["her-memory/src/migrate.rs"], root=ROOT))
        self.assertIn("memory_migration_e2e", mig_targets)

        fourteen = [
            "crisis_rule_e2e",
            "her_binaries",
            "install_root",
            "isolated_live_e2e",
            "lifecycle_cli",
            "mcp_runtime",
            "memory_digest_e2e",
            "memory_migration_e2e",
            "persona_prompt_e2e",
            "persona_suggestions_e2e",
            "retired_cli",
            "scheduled_task",
            "supervisor_dependencies",
            "voice_e2e",
        ]
        batches = mod.pack_batches(fourteen, max_minutes=18.0, max_targets=7)
        self.assertGreaterEqual(len(batches), 2)
        self.assertEqual(sorted(t for b in batches for t in b), sorted(fourteen))
        weights = mod._load_ci_suite().WEIGHTS
        default_w = mod._load_ci_suite().DEFAULT_WEIGHT
        for batch in batches:
            self.assertLessEqual(len(batch), 7)
            self.assertLessEqual(sum(weights.get(t, default_w) for t in batch), 18.0 + 1e-9)

    def test_cli_batch_minutes_plain_json_and_validation(self):
        import json
        import subprocess

        plain = subprocess.run(
            [
                sys.executable,
                "-I",
                str(SCRIPT),
                "--batch-minutes",
                "25",
                "her/src/wake.rs",
                "her/src/guarded_file.rs",
                "her/src/console_front.rs",
            ],
            cwd=ROOT,
            capture_output=True,
            text=True,
            encoding="utf-8",
            check=False,
        )
        self.assertEqual(plain.returncode, 0, plain.stderr)
        lines = [ln for ln in plain.stdout.splitlines() if ln.strip()]
        self.assertGreaterEqual(len(lines), 2)
        for line in lines:
            self.assertRegex(line, r"^[A-Za-z0-9_]+(,[A-Za-z0-9_]+)*$")

        as_json = subprocess.run(
            [
                sys.executable,
                "-I",
                str(SCRIPT),
                "--batch-minutes",
                "25",
                "--json",
                "her/src/wake.rs",
                "her/src/guarded_file.rs",
            ],
            cwd=ROOT,
            capture_output=True,
            text=True,
            encoding="utf-8",
            check=False,
        )
        self.assertEqual(as_json.returncode, 0, as_json.stderr)
        parsed = json.loads(as_json.stdout)
        self.assertIsInstance(parsed, list)
        self.assertTrue(all(isinstance(batch, list) and batch for batch in parsed))

        bad = subprocess.run(
            [sys.executable, "-I", str(SCRIPT), "--batch-minutes", "0", "her/src/wake.rs"],
            cwd=ROOT,
            capture_output=True,
            text=True,
            encoding="utf-8",
            check=False,
        )
        self.assertEqual(bad.returncode, 2)

        bad_cap = subprocess.run(
            [sys.executable, "-I", str(SCRIPT), "--batch-minutes", "18", "--max-targets", "0", "her/src/wake.rs"],
            cwd=ROOT,
            capture_output=True,
            text=True,
            encoding="utf-8",
            check=False,
        )
        self.assertEqual(bad_cap.returncode, 2)

    def test_track11_and_voice_tts_rules(self):
        mod = load_module()
        expected = {
            "her/src/evolution_ledger.rs": {
                "unit",
                "persona_suggestions_e2e",
                "playbook_proposals_e2e",
                "hand_skills_e2e",
                "console_runtime_routes",
            },
            "her/src/console_evolution.rs": {
                "unit",
                "console_runtime_routes",
                "persona_suggestions_e2e",
                "playbook_proposals_e2e",
                "hand_skills_e2e",
            },
            "her/src/regression_gate/mod.rs": {
                "unit",
                "persona_suggestions_e2e",
                "companion_faithfulness_e2e",
                "playbook_proposals_e2e",
                "hand_skills_e2e",
            },
            "her/src/local_egress.rs": {
                "unit",
                "offline_eval_cli_e2e",
                "playbook_proposals_e2e",
                "hand_skills_e2e",
                "harness_e2e",
            },
            "her/src/playbook.rs": {
                "unit",
                "playbook_proposals_e2e",
                "offline_eval_cli_e2e",
                "memory_digest_e2e",
                "harness_e2e",
            },
            "her/src/console_playbook.rs": {"unit", "console_runtime_routes", "playbook_proposals_e2e"},
            "her/src/eval/ab.rs": {"unit", "offline_eval_cli_e2e"},
            "her/src/console_eval.rs": {"unit", "console_runtime_routes", "offline_eval_cli_e2e"},
            "her/src/hand_skills.rs": {"unit", "hand_skills_e2e"},
            "her/src/console_skills.rs": {"unit", "console_runtime_routes", "hand_skills_e2e"},
            "her/src/voice_tts.rs": {"unit", "voice_e2e", "console_runtime_routes"},
        }
        valid = mod.valid_targets(ROOT)
        for path, targets in expected.items():
            got = set(mod.affected_targets([path], root=ROOT))
            self.assertTrue(targets.issubset(got), f"{path}: expected {targets} in {got}")
            self.assertTrue(got.issubset(valid), f"{path}: unknown targets {got - valid}")

        weights = mod._load_ci_suite().WEIGHTS
        for target in ("playbook_proposals_e2e", "offline_eval_cli_e2e", "hand_skills_e2e"):
            self.assertIn(target, weights)


if __name__ == "__main__":
    unittest.main()
