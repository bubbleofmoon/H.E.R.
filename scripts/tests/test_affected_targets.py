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
            self.assertIn("chat_mode_e2e", win_targets, f"windows filter dropped chat_mode_e2e for {rel}")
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


if __name__ == "__main__":
    unittest.main()
