#!/usr/bin/env python3
"""Tests for scripts/ci/dispatch-windows-quick.py.

Run: python -I scripts/tests/test_dispatch_windows_quick.py
"""
from __future__ import annotations

import contextlib
import importlib.util
import io
from pathlib import Path
import subprocess
import sys
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parent.parent.parent
SCRIPT = ROOT / "scripts" / "ci" / "dispatch-windows-quick.py"


def load_module():
    spec = importlib.util.spec_from_file_location("dispatch_windows_quick", SCRIPT)
    assert spec is not None and spec.loader is not None, f"missing {SCRIPT}"
    mod = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = mod
    spec.loader.exec_module(mod)
    return mod


class DispatchWindowsQuickTests(unittest.TestCase):
    def test_empty_paths_prints_notice_without_calling_gh(self):
        mod = load_module()
        calls: list[list[str]] = []

        def runner(cmd, _cwd):
            calls.append(list(cmd))
            return subprocess.CompletedProcess(cmd, 0, stdout="", stderr="")

        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            rc = mod.dispatch_and_wait([], ref="her/demo", runner=runner, sleep=lambda _: None)
        self.assertEqual(rc, 0)
        self.assertEqual(calls, [])
        self.assertIn("no affected windows targets", out.getvalue())

    def test_dry_run_builds_batches_and_skips_gh(self):
        mod = load_module()
        specs = mod.build_dispatches(
            ["her/src/wake.rs", "her/src/rules.rs"],
            root=ROOT,
            batch_minutes=18.0,
            max_targets=7,
            include_console_ui=True,
        )
        self.assertTrue(any(s.os_name == "windows" and "unit" in s.target for s in specs))
        self.assertTrue(any(s.os_name == "linux" and s.target == "console_ui" for s in specs))
        self.assertTrue(any(s.os_name == "windows" and s.target == "console_ui" for s in specs))

        calls: list[list[str]] = []
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            rc = mod.dispatch_and_wait(
                specs,
                ref="her/demo",
                dry_run=True,
                runner=lambda cmd, _cwd: calls.append(list(cmd)) or subprocess.CompletedProcess(cmd, 0),
                sleep=lambda _: None,
            )
        self.assertEqual(rc, 0)
        self.assertEqual(calls, [])
        self.assertIn("[dry-run] ui-linux:", out.getvalue())
        self.assertIn("--ref her/demo", out.getvalue())

    def test_unit_gets_solo_windows_batch_under_default_budget(self):
        mod = load_module()
        specs = mod.build_dispatches(["her/src/wake.rs", "her/src/rules.rs"], root=ROOT)
        unit_specs = [s for s in specs if "unit" in s.target.split(",")]
        self.assertEqual(len(unit_specs), 1)
        self.assertEqual(unit_specs[0].os_name, "windows")
        self.assertEqual(unit_specs[0].target, "unit")

    def test_dispatches_all_batches_and_waits_with_single_ci_wait_call(self):
        mod = load_module()
        specs = [
            mod.DispatchSpec("windows", "unit,harness_e2e", "win-1"),
            mod.DispatchSpec("windows", "crisis_rule_e2e", "win-2"),
            mod.DispatchSpec("linux", "console_ui", "ui-linux"),
        ]
        calls: list[list[str]] = []
        run_counter = iter(["12341", "12342", "12343"])

        def runner(cmd, _cwd):
            calls.append(list(cmd))
            if cmd[0] == "gh":
                rid = next(run_counter)
                return subprocess.CompletedProcess(
                    cmd,
                    0,
                    stdout=f"https://github.com/bubbleofmoon/H.E.R./actions/runs/{rid}\n",
                    stderr="",
                )
            return subprocess.CompletedProcess(cmd, 0, stdout="CI success\n", stderr="")

        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            rc = mod.dispatch_and_wait(
                specs,
                ref="her/demo",
                repo="example/repo",
                wait_label="demo-win",
                runner=runner,
                sleep=lambda _: None,
            )
        self.assertEqual(rc, 0)
        self.assertEqual(len(calls), 4)
        self.assertIn("-R", calls[0])
        self.assertIn("example/repo", calls[0])
        wait_cmd = calls[-1]
        wait_script = Path(wait_cmd[2])
        self.assertEqual(wait_script.resolve(), (ROOT / "scripts" / "ci-wait.py").resolve())
        self.assertTrue(wait_script.is_file(), f"missing {wait_script}")
        self.assertIn("--repo", wait_cmd)
        self.assertEqual(wait_cmd[wait_cmd.index("--repo") + 1], "example/repo")
        self.assertIn("--run", wait_cmd)
        for rid in ("12341", "12342", "12343"):
            self.assertIn(rid, wait_cmd)

    def test_cli_rejects_nonfinite_batch_minutes_and_bad_timeout(self):
        for flag, value in (
            ("--batch-minutes", "nan"),
            ("--batch-minutes", "inf"),
            ("--timeout", "-1"),
            ("--timeout", "90000"),
        ):
            with self.subTest(flag=flag, value=value):
                done = subprocess.run(
                    [sys.executable, "-I", str(SCRIPT), "--ref", "her/demo", flag, value, "her/src/wake.rs"],
                    cwd=ROOT,
                    capture_output=True,
                    text=True,
                    encoding="utf-8",
                    check=False,
                )
                self.assertEqual(done.returncode, 2, done.stderr)

    def test_failed_dispatch_or_missing_url_stops_before_wait_and_propagates_wait_code(self):
        mod = load_module()
        specs = [mod.DispatchSpec("windows", "unit", "win-1")]

        calls: list[list[str]] = []
        err = io.StringIO()
        with contextlib.redirect_stderr(err):
            rc = mod.dispatch_and_wait(
                specs,
                ref="her/demo",
                runner=lambda cmd, _cwd: calls.append(list(cmd)) or subprocess.CompletedProcess(cmd, 1, stderr="auth error"),
                sleep=lambda _: None,
            )
        self.assertEqual(rc, 1)
        self.assertEqual(len(calls), 1)
        self.assertIn("failed to dispatch win-1", err.getvalue())

        calls.clear()
        err = io.StringIO()
        with contextlib.redirect_stderr(err):
            rc = mod.dispatch_and_wait(
                specs,
                ref="her/demo",
                runner=lambda cmd, _cwd: calls.append(list(cmd)) or subprocess.CompletedProcess(cmd, 0, stdout="queued\n"),
                sleep=lambda _: None,
            )
        self.assertEqual(rc, 1)
        self.assertIn("without a run URL", err.getvalue())

        def runner_wait_fail(cmd, _cwd):
            if cmd[0] == "gh":
                return subprocess.CompletedProcess(cmd, 0, stdout="https://github.com/bubbleofmoon/H.E.R./actions/runs/54321\n")
            return subprocess.CompletedProcess(cmd, 3, stdout="CI cancelled\n")

        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            rc = mod.dispatch_and_wait(specs, ref="her/demo", runner=runner_wait_fail, sleep=lambda _: None)
        self.assertEqual(rc, 3)

    def test_cli_forwards_unicode_wait_output_and_result_through_legacy_pipes(self):
        mod = load_module()
        for code in (0, 1, 3):
            with self.subTest(code=code):
                out, err = io.BytesIO(), io.BytesIO()
                dispatched = subprocess.CompletedProcess(["gh"], 0, "https://github.com/example/repo/actions/runs/123\n", "")
                waited = subprocess.CompletedProcess(["ci-wait"], code, "result \N{THINKING FACE}\n", "detail \N{WAVING HAND SIGN}\n")
                with (
                    io.TextIOWrapper(out, encoding="gbk", newline="\n") as stdout,
                    io.TextIOWrapper(err, encoding="gbk", newline="\n") as stderr,
                    contextlib.redirect_stdout(stdout),
                    contextlib.redirect_stderr(stderr),
                    patch.object(subprocess, "run", side_effect=[dispatched, waited]),
                ):
                    result = mod.main(["--ref", "her/demo", "her/tests/aux_mcp_e2e.rs"])
                    self.assertEqual(result, code)
                    stdout.flush()
                    stderr.flush()
                    self.assertTrue(out.getvalue().decode("utf-8").endswith(waited.stdout))
                    self.assertEqual(err.getvalue().decode("utf-8"), waited.stderr)

    def test_transient_dispatch_error_retries_with_backoff_and_stops_on_exhaustion(self):
        mod = load_module()
        specs = [mod.DispatchSpec("windows", "unit", "win-1")]

        attempts = 0
        sleeps: list[float] = []

        def flaky_runner(cmd, _cwd):
            nonlocal attempts
            if cmd[0] == "gh":
                attempts += 1
                if attempts == 1:
                    return subprocess.CompletedProcess(
                        cmd,
                        1,
                        stderr='Get "https://api.github.com/repos/example/repo/actions/workflows/quick.yml": net/http: TLS handshake timeout',
                    )
                return subprocess.CompletedProcess(
                    cmd,
                    0,
                    stdout="https://github.com/bubbleofmoon/H.E.R./actions/runs/67890\n",
                )
            return subprocess.CompletedProcess(cmd, 0, stdout="CI success\n")

        out = io.StringIO()
        err = io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            rc = mod.dispatch_and_wait(specs, ref="her/demo", runner=flaky_runner, sleep=sleeps.append)
        self.assertEqual(rc, 0)
        self.assertEqual(attempts, 2)
        self.assertEqual(sleeps, [2.0])
        self.assertIn("run=67890", out.getvalue())

        exhaust_attempts = 0
        exhaust_sleeps: list[float] = []

        def always_503(cmd, _cwd):
            nonlocal exhaust_attempts
            exhaust_attempts += 1
            return subprocess.CompletedProcess(cmd, 1, stderr="HTTP 503 Service Unavailable")

        err = io.StringIO()
        with contextlib.redirect_stderr(err):
            rc = mod.dispatch_and_wait(specs, ref="her/demo", runner=always_503, sleep=exhaust_sleeps.append)
        self.assertEqual(rc, 1)
        self.assertEqual(exhaust_attempts, 3)
        self.assertEqual(exhaust_sleeps, [2.0, 4.0])
        self.assertIn("failed to dispatch win-1", err.getvalue())


if __name__ == "__main__":
    unittest.main()
