#!/usr/bin/env python3
"""Unit and integration tests for scripts/gh-public.py and thin sh/ps1 launchers.

Run: python -I scripts/tests/test_gh_public_py.py
"""
from __future__ import annotations

import importlib.util
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
GUARD_PY = ROOT / "scripts" / "gh-public.py"
SH_LAUNCHER = ROOT / "scripts" / "gh-public.sh"
PS1_LAUNCHER = ROOT / "scripts" / "gh-public.ps1"
PUBLIC_REPO = "bubbleofmoon/" + "H.E.R."

CLEAN_BODY = "Clean body text for unit and launcher tests.\n"
DIRTY_BODY = "session " + "123456" + "789\n"
DIRTY_TITLE = "ticket " + "987654" + "321"
FLAG_SHAPED = "--body-file=" + "body.md"


def find_bash() -> str | None:
    if os.name != "nt":
        return shutil.which("bash") or shutil.which("sh")
    candidates = []
    git_exe = shutil.which("git")
    if git_exe:
        for parent in Path(git_exe).resolve().parents:
            candidates.append(parent / "usr" / "bin" / "bash.exe")
    for env_var, default in (("ProgramFiles", r"C:\Program Files"), ("ProgramFiles(x86)", r"C:\Program Files (x86)")):
        base = Path(os.environ.get(env_var, default))
        candidates.append(base / "Git" / "usr" / "bin" / "bash.exe")
    for candidate in candidates:
        if candidate.is_file():
            return str(candidate)
    for name in ("bash", "sh"):
        found = shutil.which(name)
        if found:
            lowered = found.replace("/", "\\").lower()
            if "\\windows\\system32\\" not in lowered and "\\windowsapps\\" not in lowered:
                return found
    return None


BASH = find_bash()
POWERSHELL = shutil.which("pwsh") or shutil.which("powershell") or shutil.which("powershell.exe")


def gitleaks() -> str | None:
    override = os.environ.get("HER_GITLEAKS")
    if override and Path(override).is_file():
        return override
    return shutil.which("gitleaks")


REQUIRES_SCANNER = unittest.skipUnless(
    gitleaks(), "gitleaks not found: set HER_GITLEAKS or run scripts/ci/install-gitleaks.py"
)


def load_guard():
    if not GUARD_PY.is_file():
        raise AssertionError(f"missing {GUARD_PY}")
    spec = importlib.util.spec_from_file_location("gh_public", GUARD_PY)
    assert spec is not None and spec.loader is not None, f"cannot load {GUARD_PY}"
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


def make_gh_stub_dir(tmp: Path) -> tuple[Path, Path]:
    bin_dir = tmp / "bin"
    bin_dir.mkdir()
    mark = tmp / "gh-invoked.txt"
    (bin_dir / "gh").write_text(
        '#!/usr/bin/env bash\nprintf "%s\\n" "$@" > "$GH_STUB_MARK"\nexit ${GH_STUB_EXIT:-0}\n',
        encoding="utf-8",
    )
    (bin_dir / "gh").chmod(0o755)
    if os.name == "nt":
        # Echo argv safely line-by-line via python inside gh.cmd so embedded quotes survive intact.
        helper = tmp / "record_argv.py"
        helper.write_text(
            "import os, pathlib, sys\n"
            "pathlib.Path(os.environ['GH_STUB_MARK']).write_text('\\n'.join(sys.argv[1:]) + '\\n', encoding='utf-8')\n"
            "sys.exit(int(os.environ.get('GH_STUB_EXIT', '0')))\n",
            encoding="utf-8",
        )
        (bin_dir / "gh.cmd").write_text(
            f'@echo off\r\n"{sys.executable}" -I "{helper}" %*\r\n',
            encoding="utf-8",
        )
    return bin_dir, mark


class ParseArgsUnitTests(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp(prefix="gh-public-unit-"))
        self.addCleanup(shutil.rmtree, self.tmp, ignore_errors=True)
        self.body = self.tmp / "body.md"
        self.body.write_text(CLEAN_BODY, encoding="utf-8")
        self.other = self.tmp / "other.md"
        self.other.write_text(DIRTY_BODY, encoding="utf-8")
        self.subdir = self.tmp / "dir"
        self.subdir.mkdir()

    def assert_refusal(self, argv, *, allow_multiline, expected_kind, expected_pos=None):
        mod = load_guard()
        with self.assertRaises(mod.Refusal) as ctx:
            mod.parse_args(argv, allow_multiline=allow_multiline)
        self.assertEqual(ctx.exception.kind, expected_kind)
        if expected_pos is not None:
            self.assertEqual(ctx.exception.position, expected_pos)

    def test_empty_args_refuses_usage(self):
        self.assert_refusal([], allow_multiline=True, expected_kind="usage", expected_pos=0)

    def test_body_file_rules_and_two_spellings(self):
        mod = load_guard()
        cwd_saved = os.getcwd()
        os.chdir(self.tmp)
        self.addCleanup(os.chdir, cwd_saved)

        parsed = mod.parse_args(
            ["--body-file", "body.md", "issue", "comment", "166", "-R", PUBLIC_REPO, f"--body-file={self.body}"],
            allow_multiline=True,
        )
        self.assertEqual(Path(parsed.body).resolve(), self.body.resolve())
        self.assertEqual(parsed.body_position, 8)

        self.assert_refusal(
            ["--body-file", "-", "issue", "comment", "166", "-R", PUBLIC_REPO],
            allow_multiline=True,
            expected_kind="body-source",
            expected_pos=2,
        )
        self.assert_refusal(
            ["--body-file", str(self.subdir), "issue", "comment", "166", "-R", PUBLIC_REPO],
            allow_multiline=True,
            expected_kind="missing-file",
            expected_pos=2,
        )
        self.assert_refusal(
            ["--body-file", str(self.body), "--body-file", str(self.other), "issue", "comment", "166", "-R", PUBLIC_REPO],
            allow_multiline=True,
            expected_kind="body-file-mismatch",
            expected_pos=4,
        )
        self.assert_refusal(
            ["issue", "comment", "166", "-R", PUBLIC_REPO],
            allow_multiline=True,
            expected_kind="missing-body-file",
            expected_pos=0,
        )

    def test_repo_selectors_and_urls(self):
        mod = load_guard()
        for sel in (
            ["--repo", PUBLIC_REPO],
            [f"--repo={PUBLIC_REPO}"],
            ["-R", PUBLIC_REPO],
            [f"-R={PUBLIC_REPO}"],
            [f"-R{PUBLIC_REPO}"],
        ):
            parsed = mod.parse_args(
                ["--body-file", str(self.body), "issue", "comment", "166", *sel],
                allow_multiline=True,
            )
            self.assertEqual(parsed.number, "166")

        self.assert_refusal(
            ["--body-file", str(self.body), "issue", "comment", "https://github.com/someone/other/issues/1", "-R", PUBLIC_REPO],
            allow_multiline=True,
            expected_kind="repository-url",
            expected_pos=5,
        )
        self.assert_refusal(
            [
                "--body-file",
                str(self.body),
                "issue",
                "comment",
                f"https://github.com/{PUBLIC_REPO}/issues/1",
                "-R",
                PUBLIC_REPO,
            ],
            allow_multiline=True,
            expected_kind="unsupported-argument",
            expected_pos=5,
        )

    def test_title_label_multiline_and_flag_shaped_values(self):
        mod = load_guard()
        self.assert_refusal(
            ["--body-file", str(self.body), "issue", "create", "-R", PUBLIC_REPO, "--title", ""],
            allow_multiline=True,
            expected_kind="unsupported-argument",
            expected_pos=8,
        )
        self.assert_refusal(
            ["--body-file", str(self.body), "issue", "create", "-R", PUBLIC_REPO, "--title", "one", "--title", "two"],
            allow_multiline=True,
            expected_kind="unsupported-argument",
            expected_pos=9,
        )
        self.assert_refusal(
            ["--body-file", str(self.body), "issue", "create", "-R", PUBLIC_REPO, "--label", ""],
            allow_multiline=True,
            expected_kind="unsupported-argument",
            expected_pos=8,
        )
        multiline_argv = [
            "--body-file",
            str(self.body),
            "issue",
            "create",
            "-R",
            PUBLIC_REPO,
            "--title",
            "line1\nline2",
            "--label",
            "lab1\nlab2",
        ]
        parsed = mod.parse_args(multiline_argv, allow_multiline=True)
        self.assertEqual(
            parsed.fields,
            (mod.FieldValue("title", 8, "line1\nline2"), mod.FieldValue("label", 10, "lab1\nlab2")),
        )
        self.assert_refusal(multiline_argv, allow_multiline=False, expected_kind="unsupported-argument", expected_pos=8)

        flag_parsed = mod.parse_args(
            ["--body-file", str(self.body), "issue", "create", "-R", PUBLIC_REPO, "--title", FLAG_SHAPED],
            allow_multiline=False,
        )
        self.assertEqual(flag_parsed.fields, (mod.FieldValue("title", 8, FLAG_SHAPED),))

    def test_draft_pr_edit_create_and_ascii_digits(self):
        mod = load_guard()
        parsed_draft = mod.parse_args(
            ["--body-file", str(self.body), "pr", "create", "-R", PUBLIC_REPO, "--title", "t", "--draft"],
            allow_multiline=True,
        )
        self.assertTrue(parsed_draft.draft)
        self.assert_refusal(
            ["--body-file", str(self.body), "issue", "create", "-R", PUBLIC_REPO, "--title", "t", "--draft"],
            allow_multiline=True,
            expected_kind="unsupported-argument",
            expected_pos=0,
        )
        self.assert_refusal(
            ["--body-file", str(self.body), "pr", "edit", "42", "-R", PUBLIC_REPO, "--label", "linux"],
            allow_multiline=True,
            expected_kind="unsupported-argument",
            expected_pos=0,
        )
        self.assert_refusal(
            ["--body-file", str(self.body), "pr", "edit", "42", "-R", PUBLIC_REPO, "--draft"],
            allow_multiline=True,
            expected_kind="unsupported-argument",
            expected_pos=0,
        )
        self.assert_refusal(
            ["--body-file", str(self.body), "pr", "edit", "-R", PUBLIC_REPO],
            allow_multiline=True,
            expected_kind="unsupported-argument",
            expected_pos=0,
        )
        parsed_edit = mod.parse_args(
            ["--body-file", str(self.body), "pr", "edit", "42", "-R", PUBLIC_REPO],
            allow_multiline=True,
        )
        self.assertEqual((parsed_edit.command_word, parsed_edit.subcommand, parsed_edit.number), ("pr", "edit", "42"))
        self.assert_refusal(
            ["--body-file", str(self.body), "issue", "create", "-R", PUBLIC_REPO],
            allow_multiline=True,
            expected_kind="missing-title",
            expected_pos=0,
        )
        self.assert_refusal(
            ["--body-file", str(self.body), "issue", "create", "99", "-R", PUBLIC_REPO, "--title", "t"],
            allow_multiline=True,
            expected_kind="unsupported-argument",
            expected_pos=0,
        )
        self.assert_refusal(
            ["--body-file", str(self.body), "issue", "comment", "\u0661\u0662\u0663", "-R", PUBLIC_REPO],
            allow_multiline=True,
            expected_kind="unsupported-argument",
            expected_pos=5,
        )


class ResolveGhCommandTests(unittest.TestCase):
    @unittest.skipUnless(os.name == "nt" and BASH, "needs Windows and bash")
    def test_windows_prefers_bash_stub_for_sh_and_cmd_for_ps1_before_later_exe(self):
        mod = load_guard()
        tmp = Path(tempfile.mkdtemp(prefix="gh-public-resolve-"))
        self.addCleanup(shutil.rmtree, tmp, ignore_errors=True)
        first = tmp / "first"
        later = tmp / "later"
        first.mkdir()
        later.mkdir()
        (first / "gh").write_text("#!/usr/bin/env bash\nexit 0\n", encoding="utf-8")
        (first / "gh.cmd").write_text("@echo off\r\nexit /b 0\r\n", encoding="utf-8")
        (later / "gh.exe").write_text("", encoding="utf-8")
        bash_dir = str(Path(BASH).parent)
        path_env = os.pathsep.join([str(first), str(later), bash_dir])

        sh_cmd = mod.resolve_gh_command("sh", path_env)
        self.assertIsNotNone(sh_cmd)
        self.assertEqual(len(sh_cmd), 2)
        self.assertEqual(Path(sh_cmd[1]), first / "gh")

        ps1_cmd = mod.resolve_gh_command("ps1", path_env)
        self.assertEqual(ps1_cmd, [str(first / "gh.cmd")])

    @unittest.skipUnless(os.name != "nt", "POSIX path check")
    def test_posix_resolves_gh_on_path(self):
        mod = load_guard()
        tmp = Path(tempfile.mkdtemp(prefix="gh-public-posix-resolve-"))
        self.addCleanup(shutil.rmtree, tmp, ignore_errors=True)
        bin_dir = tmp / "bin"
        bin_dir.mkdir()
        fake = bin_dir / "gh"
        fake.write_text("#!/usr/bin/env sh\nexit 0\n", encoding="utf-8")
        fake.chmod(0o755)
        self.assertEqual(mod.resolve_gh_command("sh", str(bin_dir)), [str(fake)])


class LauncherAndEndToEndTests(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp(prefix="gh-public-e2e-"))
        self.addCleanup(shutil.rmtree, self.tmp, ignore_errors=True)
        self.bin_dir, self.mark = make_gh_stub_dir(self.tmp)
        self.body = self.tmp / "body.md"
        self.body.write_text(CLEAN_BODY, encoding="utf-8")
        self.dirty = self.tmp / "dirty.md"
        self.dirty.write_text(DIRTY_BODY, encoding="utf-8")
        self.env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
        self.env["GH_STUB_MARK"] = str(self.mark)
        self.env["PATH"] = str(self.bin_dir) + os.pathsep + self.env.get("PATH", "")
        if gitleaks():
            self.env["HER_GITLEAKS"] = gitleaks()

    def test_launchers_are_thin_delegates_to_gh_public_py(self):
        sh_text = SH_LAUNCHER.read_text(encoding="utf-8")
        ps1_text = PS1_LAUNCHER.read_text(encoding="utf-8")
        self.assertIn("gh-public.py", sh_text)
        self.assertIn("gh-public.py", ps1_text)
        self.assertNotIn("--body-file=", sh_text)
        self.assertNotIn("--body-file=", ps1_text)

    @unittest.skipUnless(POWERSHELL, "needs PowerShell")
    def test_ps1_preserves_empty_string_argument_and_never_shifts_flags(self):
        self.mark.unlink(missing_ok=True)
        done = subprocess.run(
            [
                POWERSHELL,
                "-NoProfile",
                "-ExecutionPolicy",
                "Bypass",
                "-File",
                str(PS1_LAUNCHER),
                "pr",
                "create",
                "--body-file",
                str(self.body),
                "--repo",
                PUBLIC_REPO,
                "--title",
                "",
                "--draft",
            ],
            cwd=str(self.tmp),
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            env=self.env,
            timeout=120,
        )
        out = (done.stdout or "") + (done.stderr or "")
        self.assertEqual(done.returncode, 2, out)
        self.assertIn("refusal=unsupported-argument argument-position=8", out)
        self.assertFalse(self.mark.exists(), f"gh was invoked: {out}")

    @unittest.skipUnless(POWERSHELL, "needs PowerShell")
    @REQUIRES_SCANNER
    def test_ps1_preserves_embedded_quotes_in_title(self):
        self.mark.unlink(missing_ok=True)
        quoted_title = 'say "hello" world'
        done = subprocess.run(
            [
                POWERSHELL,
                "-NoProfile",
                "-ExecutionPolicy",
                "Bypass",
                "-File",
                str(PS1_LAUNCHER),
                "--body-file",
                str(self.body),
                "issue",
                "create",
                "--repo",
                PUBLIC_REPO,
                "--title",
                quoted_title,
            ],
            cwd=str(self.tmp),
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            env=self.env,
            timeout=120,
        )
        out = (done.stdout or "") + (done.stderr or "")
        self.assertEqual(done.returncode, 0, out)
        self.assertTrue(self.mark.exists(), out)
        self.assertIn(quoted_title, self.mark.read_text(encoding="utf-8"))

    @REQUIRES_SCANNER
    def test_direct_py_end_to_end_clean_dirty_and_gh_failed(self):
        self.mark.unlink(missing_ok=True)
        clean = subprocess.run(
            [sys.executable, "-I", str(GUARD_PY), "--body-file", str(self.body), "issue", "comment", "166", "-R", PUBLIC_REPO],
            cwd=str(self.tmp),
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            env=self.env,
            timeout=120,
        )
        self.assertEqual(clean.returncode, 0, clean.stdout + clean.stderr)
        self.assertTrue(self.mark.exists())

        self.mark.unlink(missing_ok=True)
        dirty = subprocess.run(
            [sys.executable, "-I", str(GUARD_PY), "--body-file", str(self.dirty), "issue", "comment", "166", "-R", PUBLIC_REPO],
            cwd=str(self.tmp),
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            env=self.env,
            timeout=120,
        )
        dirty_out = dirty.stdout + dirty.stderr
        self.assertEqual(dirty.returncode, 1, dirty_out)
        self.assertIn("refusal=scan-findings", dirty_out)
        self.assertNotIn("123456" + "789", dirty_out)
        self.assertFalse(self.mark.exists())

        self.mark.unlink(missing_ok=True)
        fail_env = dict(self.env, GH_STUB_EXIT="1")
        gh_fail = subprocess.run(
            [sys.executable, "-I", str(GUARD_PY), "--body-file", str(self.body), "issue", "comment", "166", "-R", PUBLIC_REPO],
            cwd=str(self.tmp),
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            env=fail_env,
            timeout=120,
        )
        self.assertEqual(gh_fail.returncode, 4, gh_fail.stdout + gh_fail.stderr)
        self.assertIn("refusal=gh-failed", gh_fail.stderr)

    def test_direct_py_missing_scanner_exits_3(self):
        self.mark.unlink(missing_ok=True)
        env = dict(self.env, HER_GITLEAKS=str(self.tmp / "missing-gitleaks"))
        done = subprocess.run(
            [sys.executable, "-I", str(GUARD_PY), "--body-file", str(self.body), "issue", "comment", "166", "-R", PUBLIC_REPO],
            cwd=str(self.tmp),
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            env=env,
            timeout=120,
        )
        self.assertEqual(done.returncode, 3, done.stdout + done.stderr)
        self.assertIn("refusal=scanner-missing", done.stderr)
        self.assertFalse(self.mark.exists())


if __name__ == "__main__":
    unittest.main(verbosity=2)
