#!/usr/bin/env python3
"""Tests for scripts/ci/summarize-failed-run.py.

Run: python -I scripts/tests/test_summarize_failed_run.py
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
SCRIPT = ROOT / "scripts" / "ci" / "summarize-failed-run.py"


def load_module():
    spec = importlib.util.spec_from_file_location("summarize_failed_run", SCRIPT)
    assert spec is not None and spec.loader is not None, f"missing {SCRIPT}"
    mod = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = mod
    spec.loader.exec_module(mod)
    return mod


SAMPLE_LOG = """\
tests (ubuntu-24.04, shard 3/5)\tUNKNOWN STEP\t2026-12-02T18:31:05.388Z Current runner version: '2.338.2'
tests (ubuntu-24.04, shard 3/5)\tUNKNOWN STEP\t2026-12-02T18:31:05.391Z ##[group]Runner Image Provisioner
tests (ubuntu-24.04, shard 3/5)\tUNKNOWN STEP\t2026-12-02T18:31:05.394Z Cache mode: write
tests (ubuntu-24.04, shard 3/5)\tUNKNOWN STEP\t2026-12-02T18:43:49.095Z unit: test result: FAILED. 2385 passed; 1 failed; 7 ignored; 0 measured; 0 filtered out; finished in 553.34s
tests (ubuntu-24.04, shard 3/5)\tUNKNOWN STEP\t2026-12-02T18:43:49.102Z thread 'turn_engine::tests::demo' (7218) panicked at src/turn_engine.rs:7708:9:
tests (ubuntu-24.04, shard 3/5)\tUNKNOWN STEP\t2026-12-02T18:43:49.103Z assertion `left == right` failed: pinned CLI wake must read blacklist once
tests (ubuntu-24.04, shard 3/5)\tUNKNOWN STEP\t2026-12-02T18:43:49.104Z   left: 2
tests (ubuntu-24.04, shard 3/5)\tUNKNOWN STEP\t2026-12-02T18:43:49.105Z  right: 1
tests (ubuntu-24.04, shard 3/5)\tUNKNOWN STEP\t2026-12-02T18:47:33.103Z UNLISTED FAILURES (1):
tests (ubuntu-24.04, shard 3/5)\tUNKNOWN STEP\t2026-12-02T18:47:33.104Z   unit::turn_engine::tests::demo
tests (ubuntu-24.04, shard 3/5)\tUNKNOWN STEP\t2026-12-02T18:47:33.105Z Completed 10 commands; failures: unit
tests (ubuntu-24.04, shard 5/5)\tUNKNOWN STEP\t2026-12-02T18:47:48.995Z Uploaded bytes 65536
tests (ubuntu-24.04, shard 5/5)\tUNKNOWN STEP\t2026-12-02T18:47:58.381Z Artifact ci-evidence has been uploaded!
tests (ubuntu-24.04, shard 5/5)\tUNKNOWN STEP\t2026-12-02T18:47:44.438Z Completed 12 commands; failures: console_runtime_routes
checks-gate\tVerify required checks\t2026-12-02T18:48:05.350Z   echo "FAIL: tests job did not succeed ($TESTS_RESULT)" >&2
checks-gate\tVerify required checks\t2026-12-02T18:48:05.458Z FAIL: tests job did not succeed (failure)
checks-gate\tVerify required checks\t2026-12-02T18:48:05.460Z ##[error]Process completed with exit code 1.
"""


class SummarizeFailedRunTests(unittest.TestCase):
    def test_summarize_strips_runner_noise_and_keeps_panics_and_unlisted(self):
        mod = load_module()
        summary = mod.summarize_log(SAMPLE_LOG, max_lines=100)
        self.assertIn("=== tests (ubuntu-24.04, shard 3/5) ===", summary)
        self.assertIn("unit: test result: FAILED.", summary)
        self.assertIn("panicked at src/turn_engine.rs:7708:9:", summary)
        self.assertIn("pinned CLI wake must read blacklist once", summary)
        self.assertIn("left: 2", summary)
        self.assertIn("right: 1", summary)
        self.assertIn("UNLISTED FAILURES (1):", summary)
        self.assertIn("  unit::turn_engine::tests::demo", summary)
        self.assertIn("FAIL: tests job did not succeed (failure)", summary)
        self.assertNotIn("Current runner version", summary)
        self.assertNotIn("Uploaded bytes", summary)
        self.assertNotIn('echo "FAIL:', summary)
        self.assertNotIn("UNKNOWN STEP", summary)

    def test_truncation_and_cli_log_file_and_validation(self):
        mod = load_module()
        truncated = mod.summarize_log(SAMPLE_LOG, max_lines=5)
        self.assertIn("... (truncated to 5 lines;", truncated)
        self.assertLessEqual(len(truncated.splitlines()), 5)

        tmp = Path(tempfile.mkdtemp(prefix="summarize-log-"))
        self.addCleanup(shutil.rmtree, tmp, ignore_errors=True)
        log_path = tmp / "failed.log"
        log_path.write_text(SAMPLE_LOG, encoding="utf-8")

        done = subprocess.run(
            [sys.executable, "-I", str(SCRIPT), "--log-file", str(log_path)],
            cwd=ROOT,
            capture_output=True,
            text=True,
            encoding="utf-8",
            check=False,
        )
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertIn("UNLISTED FAILURES (1):", done.stdout)

        bad = subprocess.run(
            [sys.executable, "-I", str(SCRIPT)],
            cwd=ROOT,
            capture_output=True,
            text=True,
            encoding="utf-8",
            check=False,
        )
        self.assertEqual(bad.returncode, 2)

    def test_words_starting_with_fi_do_not_drop_panics_while_shell_if_fi_stripped(self):
        mod = load_module()
        log_text = "\n".join(
            [
                "tests\tUNKNOWN STEP\t2026-12-02T18:43:49.100Z   if [ -z \"$X\" ]; then",
                "tests\tUNKNOWN STEP\t2026-12-02T18:43:49.101Z   fi",
                "tests\tUNKNOWN STEP\t2026-12-02T18:43:49.102Z thread 'case' panicked at src/x.rs:10:5:",
                "tests\tUNKNOWN STEP\t2026-12-02T18:43:49.103Z fixture setup mismatch",
                "tests\tUNKNOWN STEP\t2026-12-02T18:43:49.104Z file must exist",
                "tests\tUNKNOWN STEP\t2026-12-02T18:43:49.105Z field mismatch",
                "tests\tUNKNOWN STEP\t2026-12-02T18:43:49.106Z finished before ready",
                "tests\tUNKNOWN STEP\t2026-12-02T18:43:49.107Z   left: 1",
                "tests\tUNKNOWN STEP\t2026-12-02T18:43:49.108Z  right: 2",
            ]
        )
        summary = mod.summarize_log(log_text, max_lines=50)
        for kept in ("fixture setup mismatch", "file must exist", "field mismatch", "finished before ready", "left: 1", "right: 2"):
            self.assertIn(kept, summary)
        self.assertNotIn("if [", summary)
        self.assertFalse(any(ln.strip() == "fi" for ln in summary.splitlines()))

    def test_jobs_flag_calls_gh_json_and_formats_job_lines(self):
        import json

        mod = load_module()
        calls: list[list[str]] = []
        payload = {
            "status": "completed",
            "conclusion": "failure",
            "jobs": [
                {
                    "name": "scans (ubuntu-24.04)",
                    "status": "completed",
                    "conclusion": "success",
                    "startedAt": "2026-12-02T18:30:00Z",
                    "completedAt": "2026-12-02T18:31:05Z",
                },
                {
                    "name": "tests (ubuntu-24.04, shard 3/5)",
                    "status": "completed",
                    "conclusion": "failure",
                    "startedAt": "2026-12-02T18:30:00Z",
                    "completedAt": "2026-12-02T18:45:12Z",
                },
                {
                    "name": "checks-gate",
                    "status": "in_progress",
                    "conclusion": None,
                    "startedAt": "2026-12-02T18:45:13Z",
                    "completedAt": None,
                },
                {
                    "name": "queued-job",
                    "status": "queued",
                    "conclusion": None,
                    "startedAt": None,
                    "completedAt": None,
                },
            ],
        }

        def fake_runner(cmd):
            calls.append(list(cmd))
            return subprocess.CompletedProcess(cmd, 0, stdout=json.dumps(payload), stderr="")

        rc, out = mod.load_and_summarize(run_id="98765", repo="example/repo", jobs=True, runner=fake_runner)
        self.assertEqual(rc, 0)
        self.assertEqual(
            calls,
            [["gh", "run", "view", "98765", "-R", "example/repo", "--json", "status,conclusion,jobs"]],
        )
        self.assertEqual(
            out.splitlines(),
            [
                "run: completed (failure)",
                "scans (ubuntu-24.04): completed (success, 1m05s)",
                "tests (ubuntu-24.04, shard 3/5): completed (failure, 15m12s)",
                "checks-gate: in_progress (-, running)",
                "queued-job: queued (-, -)",
            ],
        )

        rc_bad, err_bad = mod.load_and_summarize(
            run_id="98765",
            jobs=True,
            runner=lambda cmd: subprocess.CompletedProcess(cmd, 0, stdout="{bad-json", stderr=""),
        )
        self.assertEqual(rc_bad, 1)
        self.assertIn("invalid JSON", err_bad)

        tmp = Path(tempfile.mkdtemp(prefix="summarize-jobs-"))
        self.addCleanup(shutil.rmtree, tmp, ignore_errors=True)
        log_path = tmp / "dummy.log"
        log_path.write_text("x\n", encoding="utf-8")
        conflict = subprocess.run(
            [sys.executable, "-I", str(SCRIPT), "--jobs", "--log-file", str(log_path)],
            cwd=ROOT,
            capture_output=True,
            text=True,
            encoding="utf-8",
            check=False,
        )
        self.assertEqual(conflict.returncode, 2)

    def test_main_reconfigures_narrow_console_streams_to_utf8_for_emoji_logs(self):
        import contextlib
        import io

        mod = load_module()
        tmp = Path(tempfile.mkdtemp(prefix="summarize-utf8-"))
        self.addCleanup(shutil.rmtree, tmp, ignore_errors=True)
        log_path = tmp / "emoji.log"
        log_path.write_text(
            '2026-12-04T06:20:00Z thread \'x\' panicked at a.rs:1:1:\n'
            '2026-12-04T06:20:00Z   got [("group:1", "\U0001f914 收到，正在思考…")]\n',
            encoding="utf-8",
        )
        raw_out = io.BytesIO()
        raw_err = io.BytesIO()
        narrow_out = io.TextIOWrapper(raw_out, encoding="ascii", errors="strict")
        narrow_err = io.TextIOWrapper(raw_err, encoding="ascii", errors="strict")
        with contextlib.redirect_stdout(narrow_out), contextlib.redirect_stderr(narrow_err):
            rc = mod.main(["--log-file", str(log_path)])
        narrow_out.flush()
        narrow_err.flush()
        self.assertEqual(rc, 0)
        rendered = raw_out.getvalue().decode("utf-8")
        self.assertIn("\U0001f914 收到，正在思考…", rendered)


if __name__ == "__main__":
    unittest.main()
