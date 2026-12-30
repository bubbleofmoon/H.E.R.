#!/usr/bin/env python3
"""Tests for scripts/check-invariants.py.

Run: python -I scripts/tests/test_check_invariants.py
"""
from __future__ import annotations

import importlib.util
import json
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
        (self.tmp / "her-memory" / "src").mkdir(parents=True)
        (self.tmp / "scripts").mkdir(parents=True)

    def write_ratchet(self, data: dict):
        path = self.tmp / "scripts" / "invariants-ratchet.json"
        path.write_text(json.dumps(data, indent=2, sort_keys=True) + "\n", encoding="utf-8", newline="\n")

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

    def test_flags_canonical_and_legacy_mode_comparisons_in_both_directions(self):
        mod = load_module()
        for mode in ("chatonly", "chat", "mimic", "reserved2", "simulation", "closed-agent", "reserved"):
            with self.subTest(mode=mode):
                self.write_src(
                    "her/src/handler.rs",
                    f'fn a(m: &str) -> bool {{ m == "{mode}" }}\n'
                    f'fn b(m: &str) -> bool {{ "{mode}" != m }}\n',
                )
                findings = mod.scan_repository(self.tmp)
                self.assertEqual(sum("mode-string-comparison:" in f for f in findings), 2, findings)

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
        self.write_src("her/src/harness/store.rs", 'fn open(root: &Path) { let p = root.join("conversations.db"); let _ = Connection::open(&p); }\n')
        self.write_src("her/src/turn_ledger.rs", 'fn open(root: &Path) { let p = root.join("conversations.db"); let _ = Connection::open(&p); }\n')
        self.write_src("her/src/inbound.rs", 'fn open(root: &Path) { let p = root.join("inbound.db"); let _ = Connection::open(&p); }\n')
        self.write_src("her/src/send_outbox.rs", 'pub const ISOLATED_OUTBOX_FILE: &str = "send-outbox.jsonl";\n')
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

    def test_ratchet_baseline_pass_and_count_reduction(self):
        mod = load_module()
        self.write_src(
            "her/src/a.rs",
            "\n".join([
                "fn f(x: Option<i32>, y: Result<i32, ()>) -> i32 {",
                "    x.unwrap() + y.expect(\"ok\") + x.unwrap()",
                "}",
            ]) + "\n",
        )
        self.write_src(
            "her-memory/src/b.rs",
            "fn g() {\n    unsafe { std::hint::unreachable_unchecked() }\n}\n",
        )
        self.write_ratchet({
            "her/src/a.rs": {"unwrap": 2, "expect": 1, "undocumented_unsafe": 0},
            "her-memory/src/b.rs": {"unwrap": 0, "expect": 0, "undocumented_unsafe": 1},
        })
        self.assertEqual(mod.scan_repository(self.tmp), [])

        # Lowering counts below baseline (including to 0) passes without updating baseline yet.
        self.write_src("her/src/a.rs", "fn f(x: Option<i32>) -> i32 { x.unwrap() }\n")
        self.write_src("her-memory/src/b.rs", "fn g() {}\n")
        self.assertEqual(mod.scan_repository(self.tmp), [])

    def test_ratchet_count_increase_fails_with_file_line_and_metric(self):
        mod = load_module()
        self.write_src(
            "her/src/a.rs",
            "\n".join([
                "fn f(x: Option<i32>, y: Result<i32, ()>) -> i32 {",
                "    let a = x.unwrap();",
                "    let b = x.unwrap();",
                "    let c = y.expect(\"e1\");",
                "    let d = y.expect(\"e2\");",
                "    a + b + c + d",
                "}",
            ]) + "\n",
        )
        self.write_src(
            "her-memory/src/b.rs",
            "\n".join([
                "fn g() {",
                "    unsafe { }",
                "    unsafe { }",
                "}",
            ]) + "\n",
        )
        self.write_ratchet({
            "her/src/a.rs": {"unwrap": 1, "expect": 1, "undocumented_unsafe": 0},
            "her-memory/src/b.rs": {"unwrap": 0, "expect": 0, "undocumented_unsafe": 1},
        })
        findings = mod.scan_repository(self.tmp)
        joined = "\n".join(findings)
        self.assertEqual(len(findings), 3, joined)
        self.assertIn("her/src/a.rs:", joined)
        self.assertIn("unwrap", joined)
        self.assertIn("2", joined)
        self.assertIn("1", joined)
        self.assertIn("expect", joined)
        self.assertIn("her-memory/src/b.rs:", joined)
        self.assertIn("undocumented_unsafe", joined)
        # Line numbers of the offending occurrences must be surfaced.
        self.assertRegex(joined, r"her/src/a\.rs:2\b|her/src/a\.rs:.*2, 3")
        self.assertRegex(joined, r"her-memory/src/b\.rs:2\b|her-memory/src/b\.rs:.*2, 3")

        done = subprocess.run(
            [sys.executable, "-I", str(CHECK_SCRIPT), "--root", str(self.tmp)],
            cwd=ROOT,
            capture_output=True,
            text=True,
            encoding="utf-8",
            check=False,
        )
        self.assertEqual(done.returncode, 1, done.stdout + done.stderr)

    def test_unlisted_file_and_missing_ratchet_treat_baseline_as_zero(self):
        mod = load_module()
        self.write_src("her/src/new_mod.rs", "fn f(x: Option<i32>) -> i32 { x.unwrap() }\n")
        self.write_src("her-memory/src/new_mem.rs", "fn g(x: Option<i32>) -> i32 { x.expect(\"boom\") }\n")
        self.write_src("her/src/new_unsafe.rs", "fn h() { unsafe { } }\n")

        # Without invariants-ratchet.json (default 0 for all files)
        findings_no_file = mod.scan_repository(self.tmp)
        self.assertEqual(len(findings_no_file), 3, findings_no_file)

        # With invariants-ratchet.json present, unlisted files still default to 0
        self.write_ratchet({"her/src/other.rs": {"unwrap": 5, "expect": 0, "undocumented_unsafe": 0}})
        findings = mod.scan_repository(self.tmp)
        joined = "\n".join(findings)
        self.assertEqual(len(findings), 3, joined)
        self.assertIn("her/src/new_mod.rs:1:", joined)
        self.assertIn("unwrap", joined)
        self.assertIn("her-memory/src/new_mem.rs:1:", joined)
        self.assertIn("expect", joined)
        self.assertIn("her/src/new_unsafe.rs:1:", joined)
        self.assertIn("undocumented_unsafe", joined)

    def test_safety_comment_exempts_unsafe_within_five_preceding_lines_or_same_line(self):
        mod = load_module()
        self.write_src(
            "her/src/ok_safety.rs",
            "\n".join([
                "fn same_line() {",
                "    unsafe { } // SAFETY: same line",
                "}",
                "fn one_above() {",
                "    // SAFETY: one line above",
                "    unsafe { }",
                "}",
                "fn five_above() {",
                "    // SAFETY: five lines above",
                "    let a = 1;",
                "    let b = 2;",
                "    let c = 3;",
                "    let d = 4;",
                "    unsafe { let _ = a + b + c + d; }",
                "}",
                "fn block_comment() {",
                "    /* SAFETY: block comment */",
                "    unsafe { }",
                "}",
            ]) + "\n",
        )
        self.assertEqual(mod.scan_repository(self.tmp), [])

        self.write_src(
            "her/src/bad_safety.rs",
            "\n".join([
                "fn six_above() {",
                "    // SAFETY: too far away",
                "    let a = 1;",
                "    let b = 2;",
                "    let c = 3;",
                "    let d = 4;",
                "    let e = 5;",
                "    unsafe { let _ = a + b + c + d + e; }",
                "}",
                "fn string_spoof() {",
                "    let _ = \"SAFETY: not a comment\";",
                "    unsafe { }",
                "}",
            ]) + "\n",
        )
        findings = mod.scan_repository(self.tmp)
        joined = "\n".join(findings)
        self.assertEqual(len(findings), 1, joined)
        self.assertIn("her/src/bad_safety.rs:", joined)
        self.assertIn("undocumented_unsafe", joined)
        self.assertIn("2", joined)

    def test_ratchet_ignores_cfg_test_test_files_comments_and_string_literals(self):
        mod = load_module()
        self.write_src(
            "her/src/clean_ratchet.rs",
            "\n".join([
                "// x.unwrap(); y.expect(\"a\"); unsafe { }",
                "/* multi.unwrap() line.expect(\"b\") unsafe { } */",
                "fn prod() -> &'static str {",
                "    let _a = \"foo.unwrap() bar.expect(\\\"c\\\") unsafe { }\";",
                "    let _b = r#\"raw.unwrap() raw.expect(\"d\") unsafe { }\"#;",
                "    let _c = b\"bytes.unwrap()\";",
                "    let _d = br#\"rawbytes.expect(\"e\") unsafe { }\"#;",
                "    let _e = ['\"', '\\'', '{'];",
                "    \"ok\"",
                "}",
                "#[cfg(test)]",
                "mod tests {",
                "    #[test]",
                "    fn test_only() {",
                "        Some(1).unwrap();",
                "        Ok::<_, ()>(1).expect(\"ok\");",
                "        unsafe { }",
                "    }",
                "}",
            ]) + "\n",
        )
        self.write_src("her/src/foo_tests.rs", "fn t() { Some(1).unwrap(); unsafe { } }\n")
        self.write_src("her-memory/src/bar_tests.rs", "fn t() { Some(1).expect(\"x\"); unsafe { } }\n")
        self.write_src("her/src/tests/sub.rs", "fn t() { Some(1).unwrap(); }\n")
        self.write_src("her-memory/src/tests/sub.rs", "fn t() { unsafe { } }\n")
        self.assertEqual(mod.scan_repository(self.tmp), [])

    def test_update_ratchet_writes_sorted_non_zero_baseline_and_omits_zeroes(self):
        self.write_src("her/src/clean.rs", "fn ok() -> i32 { 1 }\n")
        self.write_src("her/src/z_mod.rs", "fn f(x: Option<i32>) -> i32 { x.unwrap() }\n")
        self.write_src(
            "her-memory/src/a_mem.rs",
            "fn g(x: Option<i32>) -> i32 { unsafe { } x.expect(\"m\") }\n",
        )
        done = subprocess.run(
            [sys.executable, "-I", str(CHECK_SCRIPT), "--root", str(self.tmp), "--update-ratchet"],
            cwd=ROOT,
            capture_output=True,
            text=True,
            encoding="utf-8",
            check=False,
        )
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)

        ratchet_path = self.tmp / "scripts" / "invariants-ratchet.json"
        self.assertTrue(ratchet_path.is_file())
        data = json.loads(ratchet_path.read_text(encoding="utf-8"))
        self.assertEqual(
            list(data.keys()),
            ["her-memory/src/a_mem.rs", "her/src/z_mod.rs"],
        )
        self.assertNotIn("her/src/clean.rs", data)
        self.assertEqual(
            data["her-memory/src/a_mem.rs"],
            {"unwrap": 0, "expect": 1, "undocumented_unsafe": 1},
        )
        self.assertEqual(
            data["her/src/z_mod.rs"],
            {"unwrap": 1, "expect": 0, "undocumented_unsafe": 0},
        )

        verify = subprocess.run(
            [sys.executable, "-I", str(CHECK_SCRIPT), "--root", str(self.tmp)],
            cwd=ROOT,
            capture_output=True,
            text=True,
            encoding="utf-8",
            check=False,
        )
        self.assertEqual(verify.returncode, 0, verify.stdout + verify.stderr)
        self.assertIn("Invariant scan: 0 findings", verify.stdout)

    def test_flags_evolution_db_direct_open_outside_allowlist(self):
        mod = load_module()
        self.write_src(
            "her/src/other.rs",
            "\n".join([
                'fn open_evo(root: &Path) {',
                '    let p = root.join("data/evolution.db");',
                '    let _ = rusqlite::Connection::open(&p);',
                '}',
                'fn open_evo_by_helper(ctx: &RuntimeContext) {',
                '    let p = evolution_db_path(ctx).unwrap_or_default();',
                '    let _ = Connection::open_with_flags(&p, flags);',
                '}',
            ]) + "\n",
        )
        self.write_src(
            "her/src/evolution_store.rs",
            'fn open(p: &Path) { /* evolution.db */ let _ = Connection::open(p.join("evolution.db")); }\n',
        )
        self.write_src(
            "her/src/backup.rs",
            'fn open(ctx: &RuntimeContext) { let p = evolution_db_path(ctx); let _ = Connection::open(p); }\n',
        )
        findings = mod.scan_repository(self.tmp)
        joined = "\n".join(findings)
        self.assertEqual(len(findings), 2, joined)
        self.assertIn("her/src/other.rs:3: evolution-db-direct-open:", joined)
        self.assertIn("her/src/other.rs:7: evolution-db-direct-open:", joined)

    def test_flags_reqwest_blocking_across_workspace_crates(self):
        mod = load_module()
        self.write_src("her/src/net.rs", "fn f() { let _ = reqwest::blocking::Client::new(); }\n")
        self.write_src("her-memory/src/net.rs", "use reqwest::blocking::get;\n")
        self.write_src("her-voice/src/net.rs", "fn f() { let _ = reqwest :: blocking::Client::new(); }\n")
        self.write_src(
            "her/src/clean.rs",
            "\n".join([
                "// reqwest::blocking::Client::new()",
                'fn ok() -> &\'static str { "reqwest::blocking" }',
                "#[cfg(test)]",
                "mod tests { fn t() { let _ = reqwest::blocking::Client::new(); } }",
            ]) + "\n",
        )
        findings = mod.scan_repository(self.tmp)
        joined = "\n".join(findings)
        self.assertEqual(len(findings), 3, joined)
        self.assertIn("her/src/net.rs:1: no-reqwest-blocking:", joined)
        self.assertIn("her-memory/src/net.rs:1: no-reqwest-blocking:", joined)
        self.assertIn("her-voice/src/net.rs:1: no-reqwest-blocking:", joined)

    def test_flags_upward_console_imports_in_lower_layers(self):
        mod = load_module()
        self.write_src("her/src/briefing.rs", "fn f() { let _ = crate::console::state(); }\n")
        self.write_src("her/src/faithfulness.rs", "use crate::console_agent::helper;\n")
        self.write_src("her/src/eval/ab.rs", "use crate::console_reply;\n")
        self.write_src("her/src/runtime.rs", "fn f() { crate::console_voice::ping(); }\n")
        self.write_src("her/src/voice_delivery.rs", "//! Sits below `console` and `console_voice.rs`\n")
        self.write_src("her/src/wake_snapshot.rs", 'fn s() -> &\'static str { "console::status console_agent" }\n')
        self.write_src("her/src/reply_timing.rs", "#[cfg(test)]\nmod tests { fn t() { crate::console_reply::x(); } }\n")
        self.write_src("her/src/console_routes.rs", "fn f() { crate::console::ok(); }\n")

        findings = mod.scan_repository(self.tmp)
        joined = "\n".join(findings)
        self.assertEqual(len(findings), 4, joined)
        self.assertIn("her/src/briefing.rs:1: no-upward-console-import:", joined)
        self.assertIn("her/src/faithfulness.rs:1: no-upward-console-import:", joined)
        self.assertIn("her/src/eval/ab.rs:1: no-upward-console-import:", joined)
        self.assertIn("her/src/runtime.rs:1: no-upward-console-import:", joined)

    def test_flags_regression_gate_caller_cycle(self):
        mod = load_module()
        self.write_src(
            "her/src/regression_gate/mod.rs",
            "\n".join([
                "//! zero imports into `persona_suggestions`, `playbook`, or `hand_skills`.",
                "use crate::persona_suggestions;",
                "fn evaluate_playbook() -> &\'static str {",
                '    "candidate introduces a non-redundant playbook update"',
                "}",
                "fn bad1() { crate::playbook::check(); }",
                "fn bad2() { crate::hand_skills::load(); }",
                "#[cfg(test)]",
                "mod tests { fn t() { crate::persona_suggestions::ok(); } }",
            ]) + "\n",
        )
        self.write_src("her/src/regression_gate/tests.rs", "fn t() { crate::playbook::ok(); }\n")
        findings = mod.scan_repository(self.tmp)
        joined = "\n".join(findings)
        self.assertEqual(len(findings), 3, joined)
        self.assertIn("her/src/regression_gate/mod.rs:2: no-regression-gate-caller-cycle:", joined)
        self.assertIn("her/src/regression_gate/mod.rs:6: no-regression-gate-caller-cycle:", joined)
        self.assertIn("her/src/regression_gate/mod.rs:7: no-regression-gate-caller-cycle:", joined)

    def test_flags_inbound_db_direct_open_outside_allowlist(self):
        mod = load_module()
        self.write_src(
            "her/src/rogue_inbound.rs",
            "\n".join([
                'fn open_in(root: &Path) {',
                '    let p = root.join("data/inbound.db");',
                '    let _ = rusqlite::Connection::open(&p);',
                '}',
                '#[cfg(test)]',
                'mod tests {',
                '    fn ok() { let p = root.join("inbound.db"); let _ = Connection::open(&p); }',
                '}',
            ]) + "\n",
        )
        self.write_src(
            "her/src/inbound.rs",
            'fn open(root: &Path) { let p = root.join("inbound.db"); let _ = Connection::open(&p); }\n',
        )
        self.write_src(
            "her/src/backup.rs",
            'fn open(root: &Path) { let p = root.join("inbound.db"); let _ = Connection::open_with_flags(&p, f); }\n',
        )
        findings = mod.scan_repository(self.tmp)
        joined = "\n".join(findings)
        self.assertEqual(len(findings), 1, joined)
        self.assertIn("her/src/rogue_inbound.rs:3: inbound-db-direct-open:", joined)

    def test_flags_conversations_db_direct_open_outside_allowlist(self):
        mod = load_module()
        self.write_src(
            "her/src/rogue_conv.rs",
            "\n".join([
                'fn open_conv(root: &Path) {',
                '    let p = root.join("conversations.db");',
                '    let _ = Connection::open_with_flags(&p, flags);',
                '}',
                '#[cfg(test)]',
                'mod tests {',
                '    fn ok() { let p = root.join("conversations.db"); let _ = Connection::open(&p); }',
                '}',
            ]) + "\n",
        )
        for allowed in (
            "her/src/harness/store.rs",
            "her/src/turn_ledger.rs",
            "her/src/backup.rs",
            "her/src/restore.rs",
            "her/src/report.rs",
            "her/src/faithfulness.rs",
            "her/src/persona_suggestions.rs",
        ):
            self.write_src(
                allowed,
                'fn open(root: &Path) { let p = root.join("conversations.db"); let _ = Connection::open(&p); }\n',
            )
        findings = mod.scan_repository(self.tmp)
        joined = "\n".join(findings)
        self.assertEqual(len(findings), 1, joined)
        self.assertIn("her/src/rogue_conv.rs:3: conversations-db-direct-open:", joined)

    def test_flags_send_outbox_direct_path_outside_allowlist(self):
        mod = load_module()
        self.write_src(
            "her/src/rogue_outbox.rs",
            "\n".join([
                '// "send-outbox.jsonl" in comment is ignored',
                'fn p(root: &Path) -> PathBuf { root.join("send-outbox.jsonl") }',
                '#[cfg(test)]',
                'mod tests { fn ok(root: &Path) { let _ = root.join("send-outbox.jsonl"); } }',
            ]) + "\n",
        )
        self.write_src(
            "her/src/send_outbox.rs",
            'pub const ISOLATED_OUTBOX_FILE: &str = "send-outbox.jsonl";\n',
        )
        findings = mod.scan_repository(self.tmp)
        joined = "\n".join(findings)
        self.assertEqual(len(findings), 1, joined)
        self.assertIn("her/src/rogue_outbox.rs:2: send-outbox-direct-path:", joined)

    def test_hardened_store_invariants_catch_bypasses_and_avoid_cross_fn_false_positives(self):
        mod = load_module()
        self.write_src(
            "her/src/prefixed_outbox.rs",
            'fn p(root: &Path) -> PathBuf { root.join("data/send-outbox.jsonl") }\n',
        )
        self.write_src(
            "her/src/multiline_open.rs",
            "\n".join([
                "fn bad_multi() {",
                "    let _ = rusqlite::Connection::",
                '        open("inbound.db");',
                "    let _ = rusqlite::Connection::",
                '        open("conversations.db");',
                "}",
            ]) + "\n",
        )
        self.write_src(
            "her/src/const_open.rs",
            "\n".join([
                'const DB_NAME: &str = "inbound.db";',
                "",
                "fn open_via_const(ctx: &RuntimeContext) {",
                "    let path = ctx.resolve_path(RuntimeArea::Data, DB_NAME, PathIntent::WriteFile).unwrap();",
                "    let _ = Connection::open_with_flags(&path, flags);",
                "}",
                "fn open_via_store_const(root: &Path) {",
                "    let p = root.join(crate::harness::store::DB);",
                "    let _ = Connection::open(&p);",
                "}",
            ]) + "\n",
        )
        self.write_src(
            "her/src/helper_open.rs",
            "\n".join([
                "fn bad_helpers(root: &Path) {",
                '    let _ = open_sqlite_read_only(root, "data", "inbound.db");',
                '    let _ = open_sqlite_read_only(root, "data", "conversations.db");',
                "}",
            ]) + "\n",
        )
        self.write_src(
            "her/src/unrelated_adj.rs",
            "\n".join([
                'fn list() { let _ = ["inbound.db", "conversations.db"]; }',
                'fn cache() { let _ = rusqlite::Connection::open("cache.db"); }',
                "fn adjacent_calls(root: &Path) {",
                '    let first = Connection::open(root.join("inbound.db"));',
                '    let second = Connection::open(root.join("cache.db"));',
                "}",
            ]) + "\n",
        )
        self.write_src(
            "her/src/store_import.rs",
            "\n".join([
                "use crate::harness::store::DB;",
                "use crate::harness::store;",
                "fn open_imported(root: &Path) {",
                "    let p1 = root.join(DB);",
                "    let _ = Connection::open(&p1);",
                "    let p2 = root.join(store::DB);",
                "    let _ = Connection::open(&p2);",
                "}",
                "fn fn_literal_between(root: &Path) {",
                '    let p = root.join("inbound.db");',
                '    let _note = "fn helper";',
                "    let _ = Connection::open(&p);",
                "}",
                "fn direct_literal_bindings() {",
                '    let m = "memory.db";',
                "    let _ = Connection::open(m);",
                '    let e = "evolution.db";',
                "    let _ = Connection::open(e);",
                '    let i = "inbound.db";',
                "    let _ = Connection::open(i);",
                '    let c = "conversations.db";',
                "    let _ = Connection::open(c);",
                "}",
                "fn shadowed_binding(root: &Path) {",
                '    let p = root.join("inbound.db");',
                '    let p = root.join("cache.db");',
                "    let _ = Connection::open(&p);",
                "}",
                "impl Foo {",
                "    fn first(root: &Path) {",
                '        let p = root.join("inbound.db");',
                "        let _ = Connection::open(&p);",
                "    }",
                "    fn second(root: &Path) {",
                '        let p = root.join("cache.db");',
                "        let _ = Connection::open(&p);",
                "    }",
                "}",
                "fn literal_open_text() {",
                '    let _msg = "Connection::open(\\"inbound.db\\")";',
                "}",
                "fn mutable_push(root: &Path) {",
                "    let mut p = root.to_path_buf();",
                '    p.push("memory.db");',
                "    let _ = Connection::open(&p);",
                "}",
                "fn mutable_ext(root: &Path) {",
                "    let mut p = root.to_path_buf();",
                '    p.push("memory");',
                '    p.set_extension("db");',
                "    let _ = Connection::open(&p);",
                "}",
                "fn mutable_replaced(root: &Path) {",
                "    let mut p = root.to_path_buf();",
                '    p.push("memory.db");',
                '    p.set_file_name("cache.db");',
                "    let _ = Connection::open(&p);",
                "}",
                "fn mutable_ext_bak(root: &Path) {",
                "    let mut p = root.to_path_buf();",
                '    p.set_file_name("inbound.db");',
                '    p.set_extension("bak");',
                "    let _ = Connection::open(&p);",
                "}",
                "fn mutable_chained_ext(root: &Path) {",
                '    let mut p = root.join("user").join("memory");',
                '    p.set_extension("db");',
                "    let _ = Connection::open(&p);",
                "}",
                "fn mutable_conditional(root: &Path, cache: bool) {",
                '    let mut p = root.join("memory.db");',
                '    if cache { p.set_file_name("cache.db"); }',
                "    let _ = Connection::open(&p);",
                "}",
                "fn mutable_slash_name(root: &Path) {",
                '    let mut p = root.join("tmp");',
                '    p.set_file_name("data/inbound.db");',
                "    let _ = Connection::open(&p);",
                "}",
                "fn mutable_dot_ext(root: &Path) {",
                '    let mut p = root.join("memory");',
                '    p.set_extension(".db");',
                "    let _ = Connection::open(&p);",
                "}",
                "fn mutable_empty_base() {",
                '    let mut p = PathBuf::from("");',
                '    p.set_file_name(".");',
                '    p.set_extension("..");',
                "    let _ = Connection::open(&p);",
                "}",
            ]) + "\n",
        )
        findings = sorted(f for f in mod.scan_repository(self.tmp) if ": ratchet-" not in f)
        expected_prefixes = sorted([
            "her/src/const_open.rs:5: inbound-db-direct-open:",
            "her/src/const_open.rs:9: conversations-db-direct-open:",
            "her/src/helper_open.rs:2: inbound-db-direct-open:",
            "her/src/helper_open.rs:3: conversations-db-direct-open:",
            "her/src/multiline_open.rs:2: inbound-db-direct-open:",
            "her/src/multiline_open.rs:4: conversations-db-direct-open:",
            "her/src/prefixed_outbox.rs:1: send-outbox-direct-path:",
            "her/src/store_import.rs:5: conversations-db-direct-open:",
            "her/src/store_import.rs:7: conversations-db-direct-open:",
            "her/src/store_import.rs:12: inbound-db-direct-open:",
            "her/src/store_import.rs:16: memory-db-direct-open:",
            "her/src/store_import.rs:18: evolution-db-direct-open:",
            "her/src/store_import.rs:20: inbound-db-direct-open:",
            "her/src/store_import.rs:22: conversations-db-direct-open:",
            "her/src/store_import.rs:32: inbound-db-direct-open:",
            "her/src/store_import.rs:45: memory-db-direct-open:",
            "her/src/store_import.rs:51: memory-db-direct-open:",
            "her/src/store_import.rs:68: memory-db-direct-open:",
            "her/src/store_import.rs:73: memory-db-direct-open:",
            "her/src/store_import.rs:78: inbound-db-direct-open:",
            "her/src/unrelated_adj.rs:4: inbound-db-direct-open:",
        ])
        self.assertEqual(len(findings), len(expected_prefixes), "\n".join(findings))
        for actual, prefix in zip(findings, expected_prefixes):
            self.assertTrue(actual.startswith(prefix), f"expected {prefix!r}, got {actual!r}")

    def test_conservative_path_scanner_handles_straight_line_and_r7_r8_cases(self):
        mod = load_module()
        self.write_src(
            "her/src/branch_paths.rs",
            "\n".join([
                "fn consecutive_conditional(root: &Path, flag: bool) {",
                '    let mut p = root.join("cache");',
                "    if flag {",
                '        p.set_file_name("memory");',
                '        p.set_extension("db");',
                "    }",
                "    let _ = Connection::open(&p);",
                "}",
                "fn alternative_literals(root: &Path, flag: bool) {",
                '    let mut p = root.join(if flag { "memory" } else { "cache" });',
                '    p.set_extension("db");',
                "    let _ = Connection::open(&p);",
                "}",
                "fn leading_dot_extension(root: &Path) {",
                '    let mut p = root.join("memory.db");',
                '    p.set_extension(".bak");',
                "    let _ = Connection::open(&p);",
                "}",
                "fn shadowed_hit(root: &Path) {",
                '    let mut p = root.join("cache");',
                '    let mut p = p.join("memory");',
                '    p.set_extension("db");',
                "    let _ = Connection::open(&p);",
                "}",
                "fn match_unbraced_hit(root: &Path, kind: u8) {",
                '    let mut p = root.join("cache");',
                "    match kind {",
                '        0 => p.set_file_name("memory.db"),',
                '        _ => p.set_file_name("cache.db"),',
                "    }",
                "    let _ = Connection::open(&p);",
                "}",
                "fn match_in_join_hit(root: &Path, kind: u8) {",
                '    let mut p = root.join(match kind { 0 => "memory", _ => "cache" });',
                '    p.set_extension("db");',
                "    let _ = Connection::open(&p);",
                "}",
                "fn non_literal_arm_hit(root: &Path, flag: bool) {",
                '    let mut p = if flag { memory_db_path(root) } else { root.join("cache") };',
                '    p.set_extension("db");',
                "    let _ = Connection::open(&p);",
                "}",
                "fn empty_base_set_file_name_hit(root: &Path, flag: bool) {",
                '    let mut p = root.join(if flag { "a" } else { "" });',
                '    p.set_file_name("memory");',
                '    p.set_extension("db");',
                "    let _ = Connection::open(&p);",
                "}",
                "fn root_base_set_file_name_hit() {",
                '    let mut p = PathBuf::from("/");',
                '    p.set_file_name("memory");',
                '    p.set_extension("db");',
                "    let _ = Connection::open(&p);",
                "}",
                "fn param_if_else_if_hit(mut p: PathBuf, a: bool, b: bool) {",
                "    if a {",
                '        p.set_file_name("memory.db");',
                "    } else if b {",
                '        p.set_file_name("cache1.db");',
                "    } else {",
                '        p.set_file_name("cache2.db");',
                "    }",
                "    let _ = Connection::open(&p);",
                "}",
                "fn conditional_mut_arg_hit(root: &Path, flag: bool) {",
                '    let mut p = root.join("cache");',
                '    p.set_file_name(if flag { "memory" } else { "cache" });',
                '    p.set_extension("db");',
                "    let _ = Connection::open(&p);",
                "}",
                "fn raw_string_mut_hit(root: &Path) {",
                '    let mut p = root.join(r"memory");',
                '    p.set_extension(r"db");',
                "    let _ = Connection::open(&p);",
                "}",
                "fn struct_in_else_if_hit(root: &Path, cond: bool, x: Foo) {",
                '    let mut p = root.join("cache");',
                "    if cond {",
                '        p.set_file_name("memory.db");',
                "    } else if matches!(x, Foo { a: 1 }) {",
                '        p.set_file_name("other.db");',
                "    } else {",
                '        p.set_file_name("third.db");',
                "    }",
                "    let _ = Connection::open(&p);",
                "}",
                "fn open_inside_branch_hit(root: &Path, flag: bool) {",
                '    let mut p = root.join("cache");',
                "    if flag {",
                '        p.set_file_name("memory.db");',
                "        let _ = Connection::open(&p);",
                "    }",
                "}",
            ]) + "\n",
        )
        self.write_src(
            "her/src/r8_regressions.rs",
            "\n".join([
                "fn tuple_field(scratch: &(PathBuf,)) {",
                '    let database = scratch.0.join("memory.db");',
                "    let _ = Connection::open(&database);",
                "}",
                "fn resolve_path_call(ctx: &RuntimeContext) {",
                '    let p = ctx.resolve_path(RuntimeArea::Data, "inbound.db", PathIntent::WriteFile).unwrap();',
                "    let _ = Connection::open(&p);",
                "}",
                "fn format_and_concat(root: &str, opt: Option<PathBuf>) {",
                '    let p1 = format!("{}/memory.db", root);',
                "    let _ = Connection::open(&p1);",
                '    let p2 = concat!("data/", "memory.db");',
                "    let _ = Connection::open(&p2);",
                '    let p3 = opt.unwrap_or(PathBuf::from("memory.db"));',
                "    let _ = Connection::open(&p3);",
                '    let p4 = PathBuf::from("memory.db");',
                "    let _ = Connection::open(normalize(&p4));",
                "}",
                "fn async_and_unsafe(root: PathBuf) {",
                "    tokio::spawn(async move {",
                '        let p = root.join("memory.db");',
                "        let _ = Connection::open(&p);",
                "    });",
                '    let mut q = root.join("cache");',
                '    unsafe { q.set_file_name("memory.db"); }',
                "    let _ = Connection::open(&q);",
                "}",
                "fn nested_generic<T: Into<Option<i32>>>(root: &Path) -> bool {",
                '    let p = root.join("memory.db");',
                "    Connection::open(&p).is_ok()",
                "}",
                "fn cond_side_effect_and_if_let(root: &Path, s: State) {",
                '    let mut p = root.join("memory");',
                '    if p.set_extension("db") {',
                "        let _ = Connection::open(&p);",
                "    }",
                '    let mut q = root.join("cache");',
                "    if let State::Active { id } = s {",
                '        q.set_file_name("memory.db");',
                "    } else {",
                '        q.set_file_name("cache.db");',
                "    }",
                "    let _ = Connection::open(&q);",
                "}",
                "fn index_and_turbofish(roots: &[PathBuf], root: &Path) {",
                '    let p = roots[0].join("memory.db");',
                "    let _ = Connection::open(&p);",
                '    let q = root.join::<&str>("memory.db");',
                "    let _ = Connection::open(&q);",
                "}",
                "fn self_shadow_open(root: &Path) {",
                '    let db = root.join("memory.db");',
                "    let db = Connection::open(&db);",
                "}",
                "fn inner_block_shadow() {",
                '    let p = "memory.db";',
                '    { let p = "cache"; }',
                "    let _ = Connection::open(p);",
                "}",
                "fn uncalled_closure() {",
                '    let mut p = PathBuf::from("memory.db");',
                '    let _c = || { p.set_file_name("cache"); };',
                "    let _ = Connection::open(p);",
                "}",
                "fn match_assign_and_tuple(root: &Path, kind: u8) {",
                '    let mut p = root.join("cache");',
                "    match kind {",
                '        0 => p = root.join("memory.db"),',
                '        _ => p = root.join("other.db"),',
                "    }",
                "    let _ = Connection::open(&p);",
                '    let (t, _x) = (root.join("memory.db"), 1);',
                "    let _ = Connection::open(&t);",
                "}",
            ]) + "\n",
        )
        findings = sorted(f for f in mod.scan_repository(self.tmp) if ": ratchet-" not in f)
        expected = sorted([
            "her/src/branch_paths.rs:7: memory-db-direct-open:",
            "her/src/branch_paths.rs:12: memory-db-direct-open:",
            "her/src/branch_paths.rs:23: memory-db-direct-open:",
            "her/src/branch_paths.rs:31: memory-db-direct-open:",
            "her/src/branch_paths.rs:36: memory-db-direct-open:",
            "her/src/branch_paths.rs:41: memory-db-direct-open:",
            "her/src/branch_paths.rs:47: memory-db-direct-open:",
            "her/src/branch_paths.rs:53: memory-db-direct-open:",
            "her/src/branch_paths.rs:63: memory-db-direct-open:",
            "her/src/branch_paths.rs:69: memory-db-direct-open:",
            "her/src/branch_paths.rs:74: memory-db-direct-open:",
            "her/src/branch_paths.rs:85: memory-db-direct-open:",
            "her/src/branch_paths.rs:91: memory-db-direct-open:",
            "her/src/r8_regressions.rs:3: memory-db-direct-open:",
            "her/src/r8_regressions.rs:7: inbound-db-direct-open:",
            "her/src/r8_regressions.rs:11: memory-db-direct-open:",
            "her/src/r8_regressions.rs:13: memory-db-direct-open:",
            "her/src/r8_regressions.rs:15: memory-db-direct-open:",
            "her/src/r8_regressions.rs:17: memory-db-direct-open:",
            "her/src/r8_regressions.rs:22: memory-db-direct-open:",
            "her/src/r8_regressions.rs:26: memory-db-direct-open:",
            "her/src/r8_regressions.rs:30: memory-db-direct-open:",
            "her/src/r8_regressions.rs:35: memory-db-direct-open:",
            "her/src/r8_regressions.rs:43: memory-db-direct-open:",
            "her/src/r8_regressions.rs:47: memory-db-direct-open:",
            "her/src/r8_regressions.rs:49: memory-db-direct-open:",
            "her/src/r8_regressions.rs:53: memory-db-direct-open:",
            "her/src/r8_regressions.rs:58: memory-db-direct-open:",
            "her/src/r8_regressions.rs:63: memory-db-direct-open:",
            "her/src/r8_regressions.rs:71: memory-db-direct-open:",
            "her/src/r8_regressions.rs:73: memory-db-direct-open:",
        ])
        self.assertEqual(len(findings), len(expected), "\n".join(findings))
        for actual, prefix in zip(findings, expected):
            self.assertTrue(actual.startswith(prefix), f"expected {prefix!r}, got {actual!r}")

    def test_bounded_context_and_deep_parens_do_not_blow_up_or_recurse(self):
        mod = load_module()
        src = "\n".join([
            "fn many_pushes(root: &Path, flag: bool) {",
            "    let mut p = root.to_path_buf();",
            *['    if flag { p.push("d' + str(i) + '"); }' for i in range(18)],
            "    let _ = Connection::open(&p);",
            "}",
        ]) + "\n"
        masked = mod.mask_literals_preserving_lines(src)
        m = mod.CONN_OPEN_RE.search(masked)
        assert m is not None
        ctx = mod._scoped_db_context(src, masked, m.start(), m.end() - 1)
        self.assertLessEqual(len(ctx.splitlines()), 50, ctx)

        deep = f'fn deep() {{\n    let p = {"(" * 500}"memory.db"{")" * 500};\n    let _ = Connection::open(p);\n}}\n'
        self.write_src("her/src/deep_parens.rs", deep)
        findings = [f for f in mod.scan_repository(self.tmp) if ": ratchet-" not in f]
        self.assertEqual(len(findings), 1, findings)
        self.assertIn("her/src/deep_parens.rs:3: memory-db-direct-open:", findings[0])

    def test_r9_cross_binding_helper_guard_and_complexity_regressions(self):
        import time

        mod = load_module()
        self.write_src(
            "her/src/r9_cases.rs",
            "\n".join([
                'const DB: &str = "inbound.db";',
                "fn var_ext_arg(root: &Path) {",
                '    let mut p = root.join("memory");',
                '    let ext = "db";',
                "    p.set_extension(ext);",
                "    let _ = Connection::open(p);",
                "}",
                "fn var_move_ext(root: &Path) {",
                '    let p = root.join("memory");',
                "    let mut q = p;",
                '    q.set_extension("db");',
                "    let _ = Connection::open(q);",
                "}",
                "fn expect_msg_and_mut(root: &Path) {",
                '    let mut p = root.join("memory").canonicalize().expect("path");',
                '    p.set_extension("db");',
                "    let _ = Connection::open(p);",
                "}",
                "fn const_and_mut(root: &Path) {",
                '    let mut p = root.join("data").join(DB);',
                '    p.push("");',
                "    let _ = Connection::open(&p);",
                "}",
                "fn runtime_area_and_mut(ctx: &RuntimeContext) {",
                '    let mut p = ctx.resolve_path(RuntimeArea::Memory, "sqlite", PathIntent::WriteFile).unwrap();',
                '    p.set_extension("db");',
                "    let _ = Connection::open(&p);",
                "}",
                "fn tuple_and_mut(root: &Path) {",
                '    let (mut p, _tag) = (root.join("memory"), "cache");',
                '    p.set_extension("db");',
                "    let _ = Connection::open(&p);",
                "}",
                "fn match_guard_and_short_circuit(root: &Path, flag: bool) {",
                '    let mut p = root.join("memory.db");',
                '    let _ = matches!(false, true if p.set_extension("bak"));',
                "    let _ = Connection::open(p);",
                '    let mut q = root.join("memory.db");',
                '    let _ = flag && q.set_extension("bak");',
                "    let _ = Connection::open(&q);",
                '    let mut r = root.join("memory.db");',
                '    let _c = || r.set_file_name("cache");',
                "    let _ = Connection::open(r);",
                "}",
                "fn if_let_tuple_shadow(flag: bool) {",
                '    let p = "memory.db";',
                '    if let (p, true) = ("cache", flag) {};',
                "    let _ = Connection::open(p);",
                "}",
                "fn seq_ext_strip(root: &Path, flag: bool) {",
                '    let mut p = root.join("memory.tar.gz");',
                '    p.set_extension("");',
                "    if flag {",
                '        p.set_extension("db");',
                "    }",
                "    let _ = Connection::open(p);",
                "}",
                "fn block_rhs_mut(root: &Path) {",
                '    let mut p = root.join("memory");',
                '    let q = { p.set_extension("db"); p };',
                "    let _ = Connection::open(q);",
                "    let r = {",
                '        let mut s = root.join("memory");',
                '        s.set_extension("db");',
                "        s",
                "    };",
                "    let _ = Connection::open(&r);",
                "}",
                "fn immutable_with_ext(root: &Path) {",
                '    let p = root.join("memory").with_extension("db");',
                "    let _ = Connection::open(&p);",
                "}",
            ]) + "\n",
        )
        findings = sorted(f for f in mod.scan_repository(self.tmp) if ": ratchet-" not in f)
        expected = sorted([
            "her/src/r9_cases.rs:6: memory-db-direct-open:",
            "her/src/r9_cases.rs:12: memory-db-direct-open:",
            "her/src/r9_cases.rs:17: memory-db-direct-open:",
            "her/src/r9_cases.rs:22: inbound-db-direct-open:",
            "her/src/r9_cases.rs:27: memory-db-direct-open:",
            "her/src/r9_cases.rs:32: memory-db-direct-open:",
            "her/src/r9_cases.rs:37: memory-db-direct-open:",
            "her/src/r9_cases.rs:40: memory-db-direct-open:",
            "her/src/r9_cases.rs:43: memory-db-direct-open:",
            "her/src/r9_cases.rs:48: memory-db-direct-open:",
            "her/src/r9_cases.rs:56: memory-db-direct-open:",
            "her/src/r9_cases.rs:61: memory-db-direct-open:",
            "her/src/r9_cases.rs:67: memory-db-direct-open:",
            "her/src/r9_cases.rs:71: memory-db-direct-open:",
        ])
        self.assertEqual(len(findings), len(expected), "\n".join(findings))
        for actual, prefix in zip(findings, expected):
            self.assertTrue(actual.startswith(prefix), f"expected {prefix!r}, got {actual!r}")

        # Verify linear time on long uninitialized typed let comment (no ReDoS).
        redos = f'fn r() {{\n    let p: /* {"x" * 2000} */ PathBuf;\n    p = PathBuf::from("cache.db");\n    let _ = Connection::open(&p);\n}}\n'
        self.write_src("her/src/r9_redos.rs", redos)
        t0 = time.monotonic()
        mod.scan_repository(self.tmp)
        self.assertLess(time.monotonic() - t0, 0.5)

        # Verify nested block bindings do not grow context quadratically.
        nested = "fn n() {\n    " + ("let p = { " * 100) + '"memory.db"' + (" ; p }" * 100) + ";\n    let _ = Connection::open(p);\n}\n"
        masked = mod.mask_literals_preserving_lines(nested)
        m = mod.CONN_OPEN_RE.search(masked)
        assert m is not None
        ctx = mod._scoped_db_context(nested, masked, m.start(), m.end() - 1)
        self.assertLess(len(ctx), 1000, len(ctx))

        # Verify dense same-line lets/opens remain fast.
        dense = "fn d() {\n" + ("let a = 1; " * 200) + ('Connection::open("cache"); ' * 200) + "\n}\n"
        self.write_src("her/src/r9_dense.rs", dense)
        t1 = time.monotonic()
        mod.scan_repository(self.tmp)
        self.assertLess(time.monotonic() - t1, 1.0)

    def test_r10_position_bounded_closure_ext_pooling_and_no_op_segments(self):
        import time

        mod = load_module()
        self.write_src(
            "her/src/r10_cases.rs",
            "\n".join([
                "fn same_name_rebind(root: &Path) {",
                '    let p = root.join("memory.db");',
                "    let p = p.as_path();",
                "    let _ = Connection::open(p);",
                "}",
                "fn clone_then_mutate_src(root: &Path) {",
                '    let mut a = root.join("memory.db");',
                "    let p = a.clone();",
                '    a.set_extension("bak");',
                "    let _ = Connection::open(p);",
                "}",
                "fn later_shadow_after_copy(root: &Path) {",
                '    let s = root.join("memory.db");',
                "    let p = s;",
                '    let s = root.join("cache.db");',
                "    let _ = Connection::open(&p);",
                "}",
                "fn self_ref_set_ext(root: &Path) {",
                '    let mut p = root.join("memory");',
                '    p.set_extension(if p.is_absolute() { "db" } else { "db" });',
                "    let _ = Connection::open(&p);",
                "}",
                "fn noop_push_and_join(root: &Path, memory_db_path: &Path) {",
                '    let base = root.join("memory");',
                "    let mut p = base.clone();",
                '    p.push("");',
                '    p.set_extension("db");',
                "    let _ = Connection::open(&p);",
                '    let mut q = memory_db_path.join("");',
                '    q.push("");',
                "    let _ = Connection::open(&q);",
                "}",
                "fn var_with_ext_and_tuple_ext(root: &Path) {",
                '    let ext = "db";',
                '    let p = root.join("memory").with_extension(ext);',
                "    let _ = Connection::open(&p);",
                '    let mut q = root.join("memory");',
                '    let (ext2, _) = ("db", "other");',
                "    q.set_extension(ext2);",
                "    let _ = Connection::open(&q);",
                "}",
                "fn loop_carried_inside_and_after() {",
                '    let mut p = PathBuf::from("cache.db");',
                "    for _ in 0..2 {",
                "        let q = p.clone();",
                '        p.set_file_name("memory.db");',
                "        let _ = Connection::open(q);",
                "    }",
                '    let mut a = PathBuf::from("cache.db");',
                '    let mut b = PathBuf::from("cache.db");',
                "    for _ in 0..2 {",
                "        b = a.clone();",
                '        a = PathBuf::from("memory.db");',
                "    }",
                "    let _ = Connection::open(&b);",
                "}",
                "fn noop_dot_slash(root: &Path, memory_db_path: &Path) {",
                '    let mut q = memory_db_path.join("./");',
                '    q.push("");',
                "    let _ = Connection::open(&q);",
                '    let base = root.join("memory");',
                "    let mut p = base.clone();",
                '    p.push("./");',
                '    p.set_extension("db");',
                "    let _ = Connection::open(&p);",
                "}",
                "fn clone_and_shadow_inside_loop() {",
                "    for _ in 0..2 {",
                '        let mut p = PathBuf::from("memory.db");',
                "        let q = p.clone();",
                '        p.set_file_name("cache.db");',
                "        let _ = Connection::open(q);",
                "    }",
                '    let p = PathBuf::from("memory.db");',
                "    for _ in 0..2 {",
                "        let q = p.clone();",
                '        let p = PathBuf::from("unrelated.db");',
                "        let _ = Connection::open(q);",
                "    }",
                "}",
                "fn hrtb_and_struct_pat_loop<F: for<'a> Fn(&'a Path)>(_f: F, items: &[Item]) {",
                '    let mut p = PathBuf::from("memory.db");',
                "    let q = p.clone();",
                '    p.set_file_name("cache.db");',
                "    let _ = Connection::open(q);",
                '    let mut a = PathBuf::from("cache.db");',
                '    let mut b = PathBuf::from("cache.db");',
                "    for Item { id } in items {",
                "        b = a.clone();",
                '        a = PathBuf::from("memory.db");',
                "    }",
                "    let _ = Connection::open(&b);",
                "}",
                "fn loops_in_spawn_match_closure_and_while_let_prefix(kind: u8, let_flag: bool) {",
                "    tokio::spawn(async move {",
                '        let mut a = PathBuf::from("cache.db");',
                '        let mut b = PathBuf::from("cache.db");',
                "        for _ in 0..2 {",
                "            b = a.clone();",
                '            a = PathBuf::from("memory.db");',
                "        }",
                "        let _ = Connection::open(&b);",
                "    });",
                '    let mut c = PathBuf::from("cache.db");',
                "    let mut d = c.clone();",
                "    match kind {",
                "        0 => for _ in 0..2 {",
                "            d = c.clone();",
                '            c = PathBuf::from("memory.db");',
                "        },",
                "        _ => {},",
                "    }",
                "    let _ = Connection::open(&d);",
                '    let mut e = PathBuf::from("cache.db");',
                "    let mut g = e.clone();",
                "    while let_flag {",
                "        g = e.clone();",
                '        e = PathBuf::from("memory.db");',
                "    }",
                "    let _ = Connection::open(&g);",
                '    let mut p = "cache.db";',
                "    for _ in 0..2 {",
                "        let q = p;",
                '        p = "memory.db";',
                '        let p = "unrelated.db";',
                "        let _ = Connection::open(choose(q, p));",
                "    }",
                '    let mut m = "cache.db";',
                "    let mut n = m;",
                "    for _ in (0..2).map(|_| for _ in 0..1 {}) {",
                "        n = m;",
                '        m = "memory.db";',
                "    }",
                "    let _ = Connection::open(n);",
                '    let mut u = "cache.db";',
                "    let mut v = u;",
                "    run(|| for _ in 0..2 {",
                "        v = u;",
                '        u = "memory.db";',
                "    });",
                "    let _ = Connection::open(v);",
                "    if cond(loop { break true }) {",
                '        let mut x = PathBuf::from("memory.db");',
                "        let y = x.clone();",
                '        x.set_file_name("cache.db");',
                "        let _ = Connection::open(y);",
                "    }",
                '    let mut g1 = "cache.db";',
                "    let mut g2 = g1;",
                "    while let None::<u8> = next() {",
                "        g2 = g1;",
                '        g1 = "memory.db";',
                "    }",
                "    let _ = Connection::open(g2);",
                "}",
            ]) + "\n",
        )
        findings = sorted(f for f in mod.scan_repository(self.tmp) if ": ratchet-" not in f)
        expected = sorted([
            "her/src/r10_cases.rs:4: memory-db-direct-open:",
            "her/src/r10_cases.rs:10: memory-db-direct-open:",
            "her/src/r10_cases.rs:16: memory-db-direct-open:",
            "her/src/r10_cases.rs:21: memory-db-direct-open:",
            "her/src/r10_cases.rs:28: memory-db-direct-open:",
            "her/src/r10_cases.rs:31: memory-db-direct-open:",
            "her/src/r10_cases.rs:36: memory-db-direct-open:",
            "her/src/r10_cases.rs:40: memory-db-direct-open:",
            "her/src/r10_cases.rs:47: memory-db-direct-open:",
            "her/src/r10_cases.rs:55: memory-db-direct-open:",
            "her/src/r10_cases.rs:60: memory-db-direct-open:",
            "her/src/r10_cases.rs:65: memory-db-direct-open:",
            "her/src/r10_cases.rs:72: memory-db-direct-open:",
            "her/src/r10_cases.rs:78: memory-db-direct-open:",
            "her/src/r10_cases.rs:85: memory-db-direct-open:",
            "her/src/r10_cases.rs:92: memory-db-direct-open:",
            "her/src/r10_cases.rs:102: memory-db-direct-open:",
            "her/src/r10_cases.rs:113: memory-db-direct-open:",
            "her/src/r10_cases.rs:120: memory-db-direct-open:",
            "her/src/r10_cases.rs:126: memory-db-direct-open:",
            "her/src/r10_cases.rs:134: memory-db-direct-open:",
            "her/src/r10_cases.rs:141: memory-db-direct-open:",
            "her/src/r10_cases.rs:146: memory-db-direct-open:",
            "her/src/r10_cases.rs:154: memory-db-direct-open:",
        ])
        self.assertEqual(len(findings), len(expected), "\n".join(findings))
        for actual, prefix in zip(findings, expected):
            self.assertTrue(actual.startswith(prefix), f"expected {prefix!r}, got {actual!r}")

        # Discriminating assertion: parenthesized loop does not mark enclosing `if` as a loop body.
        non_loop = "if cond(loop { break true }) { BODY }"
        self.assertEqual(mod._loop_end_per_pos(non_loop)[non_loop.index("BODY")], -1)

        # Verify long same-line dependency chain stays well below cubic timing.
        chain_stmts = ['let a0 = "memory.db";'] + [f"let a{i} = a{i - 1};" for i in range(1, 200)]
        self.write_src("her/src/r10_chain.rs", f"fn c() {{\n    {' '.join(chain_stmts)}\n    let _ = Connection::open(a199);\n}}\n")
        t0 = time.monotonic()
        chain_findings = [f for f in mod.scan_repository(self.tmp) if f.startswith("her/src/r10_chain.rs:")]
        self.assertLess(time.monotonic() - t0, 0.5)
        self.assertEqual(len(chain_findings), 1, chain_findings)


if __name__ == "__main__":
    unittest.main()
