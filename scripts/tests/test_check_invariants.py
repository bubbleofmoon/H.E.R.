#!/usr/bin/env python3
"""Tests for scripts/check-invariants.py.

Run: python -I scripts/tests/test_check_invariants.py
"""
from __future__ import annotations

import importlib.util
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parent.parent.parent
CHECK_SCRIPT = ROOT / "scripts" / "check-invariants.py"


def load_module():
    spec = importlib.util.spec_from_file_location("check_invariants", CHECK_SCRIPT)
    assert spec is not None and spec.loader is not None, f"missing {CHECK_SCRIPT}"
    mod = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = mod
    spec.loader.exec_module(mod)
    return mod


class InvariantCheckTests(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp(prefix="check-invariants-"))
        self.addCleanup(shutil.rmtree, self.tmp, ignore_errors=True)
        (self.tmp / "her" / "src" / "settings" / "registry").mkdir(parents=True)

    def write_src(self, rel: str, content: str):
        path = self.tmp / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content, encoding="utf-8", newline="\n")

    def test_real_repository_has_zero_invariant_findings(self):
        done = subprocess.run(
            [sys.executable, "-I", str(CHECK_SCRIPT)],
            cwd=ROOT,
            capture_output=True,
            text=True,
            encoding="utf-8",
            check=False,
        )
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        self.assertIn("Invariant scan: 0 findings", done.stdout)

    def test_flags_violations_outside_allowlists(self):
        mod = load_module()
        self.write_src(
            "her/src/other.rs",
            '\n'.join([
                'fn check_mode(m: &str) -> bool { m == "reserved2" }',
                'fn read_owner(cfg: &Value) -> Option<&Value> { cfg.get("ownerQQ") }',
                'fn open_mem(root: &Path) {',
                '    let p = root.join("data/memory.db");',
                '    let _ = rusqlite::Connection::open(&p);',
                '}',
            ]) + '\n',
        )
        findings = mod.scan_repository(self.tmp)
        joined = "\n".join(findings)
        self.assertEqual(len(findings), 3, joined)
        self.assertIn("her/src/other.rs:1: mode-string-comparison:", joined)
        self.assertIn("her/src/other.rs:2: owner-qq-direct-read:", joined)
        self.assertIn("her/src/other.rs:5: memory-db-direct-open:", joined)

    def test_allows_designated_owner_modules_and_conversations_db_opens(self):
        mod = load_module()
        self.write_src("her/src/mode.rs", 'fn check(m: &str) -> bool { m == "closed-agent" }\n')
        self.write_src("her/src/config.rs", 'fn owner(cfg: &Value) -> Option<&Value> { cfg.get("ownerQQ") }\n')
        self.write_src("her/src/config_tx.rs", 'fn owner(file: &Value) -> &Value { &file["ownerQQ"] }\n')
        self.write_src("her/src/memory.rs", 'fn open(root: &Path) { let p = root.join("memory.db"); let _ = Connection::open(&p); }\n')
        self.write_src("her/src/backup.rs", 'fn open(root: &Path) { let p = root.join("memory.db"); let _ = Connection::open(&p); }\n')
        self.write_src("her/src/harness.rs", 'fn open(root: &Path) { let p = root.join("conversations.db"); let _ = Connection::open(&p); }\n')
        self.assertEqual(mod.scan_repository(self.tmp), [])

    def test_ignores_comments_test_files_and_cfg_test_blocks_including_escaped_quotes_and_all(self):
        mod = load_module()
        self.write_src(
            "her/src/clean.rs",
            '\n'.join([
                '// m == "reserved" and cfg["ownerQQ"] in line comment',
                '/* Connection::open(root.join("memory.db")) in /* nested */ comment */',
                '#[cfg(test)]',
                'mod tests {',
                '    #[test]',
                '    fn braces_and_raw_strings() {',
                '        let s = r#"{"ownerQQ": 1} } } }"#;',
                '        let q = [\'\\\'\', \'}\'];',
                '        assert!("chat" == "chat");',
                '        let _ = cfg["ownerQQ"];',
                '        let p = root.join("memory.db");',
                '        let _ = Connection::open(&p);',
                '    }',
                '}',
                '#[cfg(all(test, windows))]',
                'mod win_tests {',
                '    fn f() { let _ = m == "reserved2"; }',
                '}',
                'fn after_tests_still_checked(m: &str) -> bool { m != "chat" }',
            ]) + '\n',
        )
        self.write_src("her/src/foo_tests.rs", 'fn f() { let _ = cfg["ownerQQ"]; }\n')
        self.write_src("her/src/settings/tests/sub.rs", 'fn f() { let _ = m == "reserved"; }\n')
        findings = mod.scan_repository(self.tmp)
        self.assertEqual(len(findings), 1, findings)
        self.assertIn("her/src/clean.rs:19: mode-string-comparison:", findings[0])

    def test_param_or_enum_cfg_test_and_string_literal_cfg_test_never_swallow_production_code(self):
        mod = load_module()
        self.write_src(
            "her/src/bleed.rs",
            '\n'.join([
                'enum Kind { #[cfg(test)] TestOnly, Prod }',
                'fn with_param(a: i32, #[cfg(test)] b: Result<i32, String>, c: i32) -> bool {',
                '    let marker = "#[cfg(test)]";',
                '    let esc = "x\\"#[cfg(test)]";',
                '    a.to_string() == "chat" && c > 0',
                '}',
                '#[cfg(test)]',
                '#[doc = \']\']',
                'fn test_result_helper<A, B>(m: &str) -> Result<bool, String> {',
                '    Ok(m == "reserved2")',
                '}',
                '#[cfg(not(test))]',
                'fn non_test_only(cfg: &Value) -> Option<&Value> { cfg.get("ownerQQ") }',
            ]) + '\n',
        )
        findings = mod.scan_repository(self.tmp)
        joined = "\n".join(findings)
        self.assertEqual(len(findings), 2, joined)
        self.assertIn("her/src/bleed.rs:5: mode-string-comparison:", joined)
        self.assertIn("her/src/bleed.rs:13: owner-qq-direct-read:", joined)


if __name__ == "__main__":
    unittest.main()
