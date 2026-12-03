#!/usr/bin/env python3
"""Tests for the tracked-file mode check in scripts/check-repo.py.

Each case builds a throwaway git repository in a temporary directory, copies check-repo.py
into it, stages one hook script with a chosen git mode (set through the index, so the result
does not depend on the host's filesystem) and runs the copy. The assertions are about the exit
code and the mode finding line. Run: python -I scripts/tests/test_check_repo.py
"""
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

ROOT = Path(__file__).resolve().parent.parent.parent
CHECK = ROOT / 'scripts' / 'check-repo.py'
GIT_ENV = {
    'GIT_CONFIG_NOSYSTEM': '1', 'GIT_TERMINAL_PROMPT': '0',
    'GIT_AUTHOR_NAME': 'Check Test', 'GIT_AUTHOR_EMAIL': 'check.test@example.invalid',
    'GIT_COMMITTER_NAME': 'Check Test', 'GIT_COMMITTER_EMAIL': 'check.test@example.invalid',
}


class FileModeCheck(unittest.TestCase):
    def setUp(self):
        self.repo = Path(tempfile.mkdtemp(prefix='check-repo-test-'))
        self.addCleanup(shutil.rmtree, self.repo, ignore_errors=True)
        self.git('init', '-q')
        (self.repo / 'scripts').mkdir()
        shutil.copyfile(CHECK, self.repo / 'scripts' / 'check-repo.py')

    def git(self, *args):
        env = {k: v for k, v in os.environ.items() if not k.startswith('GIT_')}
        env.update(GIT_ENV)
        subprocess.run(['git', *args], cwd=self.repo, env=env, check=True, capture_output=True)

    def stage_hook(self, mode_flag):
        hook = self.repo / '.githooks' / 'pre-push'
        hook.parent.mkdir(parents=True, exist_ok=True)
        hook.write_text('#!/usr/bin/env bash\nexit 0\n', encoding='utf-8', newline='\n')
        self.git('add', '.githooks/pre-push')
        self.git('update-index', f'--chmod={mode_flag}', '.githooks/pre-push')

    def run_check(self):
        env = {k: v for k, v in os.environ.items() if not k.startswith('GIT_')}   # the fixture's repository only
        return subprocess.run([sys.executable, '-I', str(self.repo / 'scripts' / 'check-repo.py')],
                              cwd=self.repo, capture_output=True, text=True, env=env)

    def test_non_executable_hook_fails(self):
        self.stage_hook('-x')
        result = self.run_check()
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn('mode: .githooks/pre-push is 100644, expected 100755', result.stdout)

    def test_executable_hook_passes(self):
        self.stage_hook('+x')
        result = self.run_check()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertNotIn('mode:', result.stdout)

    def test_inherited_git_variables_do_not_point_the_check_at_another_repository(self):
        # A decoy repository holds the bad mode; the fixture holds the good one. The inherited
        # variables must not make the check read the decoy's index.
        decoy = Path(tempfile.mkdtemp(prefix='check-repo-decoy-'))
        self.addCleanup(shutil.rmtree, decoy, ignore_errors=True)
        env = {k: v for k, v in os.environ.items() if not k.startswith('GIT_')}
        env.update(GIT_ENV)

        def decoy_git(*args):
            subprocess.run(['git', '-C', str(decoy), *args], env=env, check=True, capture_output=True)
        decoy_git('init', '-q')
        (decoy / '.githooks').mkdir()
        (decoy / '.githooks' / 'pre-push').write_text('#!/usr/bin/env bash\nexit 0\n', encoding='utf-8', newline='\n')
        decoy_git('add', '.githooks/pre-push')
        decoy_git('update-index', '--chmod=-x', '.githooks/pre-push')
        self.stage_hook('+x')
        inherited = {'GIT_DIR': str(decoy / '.git'), 'GIT_WORK_TREE': str(decoy),
                     'GIT_INDEX_FILE': str(decoy / '.git' / 'index')}
        with mock.patch.dict(os.environ, inherited):
            result = self.run_check()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertNotIn('mode:', result.stdout)


class EolParityCheck(unittest.TestCase):
    def setUp(self):
        self.repo = Path(tempfile.mkdtemp(prefix='check-repo-eol-'))
        self.addCleanup(shutil.rmtree, self.repo, ignore_errors=True)
        self.env = {k: v for k, v in os.environ.items() if not k.startswith('GIT_')}
        self.env.update(GIT_ENV)
        self.git('init', '-q')
        self.git('config', 'core.autocrlf', 'false')
        (self.repo / 'scripts').mkdir()
        shutil.copyfile(CHECK, self.repo / 'scripts' / 'check-repo.py')
        (self.repo / 'a.md').write_bytes(b'# A\nline\n')
        (self.repo / 'b.rs').write_bytes(b'fn b() {}\r\n')
        self.git('add', 'scripts/check-repo.py', 'a.md', 'b.rs')
        self.git('commit', '-qm', 'base')

    def git(self, *args):
        subprocess.run(['git', *args], cwd=self.repo, env=self.env, check=True, capture_output=True)

    def run_eol(self, base='HEAD'):
        return subprocess.run(
            [sys.executable, '-I', str(self.repo / 'scripts' / 'check-repo.py'), '--eol-base', base],
            cwd=self.repo, capture_output=True, text=True, env=self.env,
        )

    def test_eol_parity_catches_drift_and_allows_matching_edits(self):
        ok = self.run_eol()
        self.assertEqual(ok.returncode, 0, ok.stdout + ok.stderr)
        self.assertIn('EOL-parity scan: 0 findings', ok.stdout)

        (self.repo / 'a.md').write_bytes(b'# A\r\nchanged\r\n')
        bad = self.run_eol()
        self.assertEqual(bad.returncode, 1, bad.stdout + bad.stderr)
        self.assertIn('eol: a.md changed from LF to CRLF', bad.stdout)
        self.assertIn('EOL-parity scan: 1 findings', bad.stdout)

        (self.repo / 'a.md').write_bytes(b'# A\nfixed\n')
        (self.repo / 'b.rs').write_bytes(b'fn b() { let _ = 1; }\r\n')
        clean = self.run_eol()
        self.assertEqual(clean.returncode, 0, clean.stdout + clean.stderr)
        self.assertIn('EOL-parity scan: 0 findings', clean.stdout)

    def test_eol_parity_uses_merge_base_when_base_branch_advances(self):
        default = subprocess.check_output(
            ['git', 'rev-parse', '--abbrev-ref', 'HEAD'],
            cwd=self.repo, env=self.env, text=True,
        ).strip()
        self.git('checkout', '-qb', 'feature')
        self.git('checkout', '-q', default)
        (self.repo / 'b.rs').write_bytes(b'fn b() {}\n')
        self.git('add', 'b.rs')
        self.git('commit', '-qm', 'advance-base')
        self.git('checkout', '-q', 'feature')

        res = self.run_eol(default)
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
        self.assertIn('EOL-parity scan: 0 findings', res.stdout)

    def test_eol_parity_respects_autocrlf_checkout_without_hiding_eol_lf_drift(self):
        self.git('config', 'core.autocrlf', 'true')
        (self.repo / '.gitattributes').write_bytes(b'*.md text eol=lf\n')
        (self.repo / 'c.rs').write_bytes(b'fn c() {}\n')
        self.git('add', '.gitattributes', 'c.rs')
        self.git('commit', '-qm', 'attrs-and-rust')

        (self.repo / 'c.rs').write_bytes(b'fn c() { let _ = 1; }\r\n')
        ok = self.run_eol()
        self.assertEqual(ok.returncode, 0, ok.stdout + ok.stderr)
        self.assertIn('EOL-parity scan: 0 findings', ok.stdout)

        (self.repo / 'a.md').write_bytes(b'# A\r\nchanged\r\n')
        bad = self.run_eol()
        self.assertEqual(bad.returncode, 1, bad.stdout + bad.stderr)
        self.assertIn('eol: a.md changed from LF to CRLF', bad.stdout)


class PlaywrightWaitCheck(unittest.TestCase):
    def setUp(self):
        self.repo = Path(tempfile.mkdtemp(prefix='check-repo-wait-'))
        self.addCleanup(shutil.rmtree, self.repo, ignore_errors=True)
        (self.repo / 'scripts').mkdir()
        shutil.copyfile(CHECK, self.repo / 'scripts' / 'check-repo.py')
        self.ui_dir = self.repo / 'her' / 'tests' / 'ui'
        self.ui_dir.mkdir(parents=True)

    def run_check(self):
        env = {k: v for k, v in os.environ.items() if not k.startswith('GIT_')}
        return subprocess.run(
            [sys.executable, '-I', str(self.repo / 'scripts' / 'check-repo.py')],
            cwd=self.repo, capture_output=True, text=True, env=env,
        )

    def test_rejects_wait_for_timeout_and_allows_comments(self):
        (self.ui_dir / 'clean.mjs').write_text(
            '// page.waitForTimeout(50)\nawait page.waitForSelector("#ok");\n',
            encoding='utf-8',
        )
        ok = self.run_check()
        self.assertEqual(ok.returncode, 0, ok.stdout + ok.stderr)
        self.assertIn('Playwright wait-timeout scan: 0 findings', ok.stdout)

        (self.ui_dir / 'bad.mjs').write_text(
            'export async function bad(page) {\n  await page.waitForTimeout(250);\n}\n',
            encoding='utf-8',
        )
        bad = self.run_check()
        self.assertEqual(bad.returncode, 1, bad.stdout + bad.stderr)
        self.assertIn('playwright-wait: her/tests/ui/bad.mjs:2:', bad.stdout)


class AdrPrefixCheck(unittest.TestCase):
    def setUp(self):
        self.repo = Path(tempfile.mkdtemp(prefix='check-repo-adr-'))
        self.addCleanup(shutil.rmtree, self.repo, ignore_errors=True)
        self.env = {k: v for k, v in os.environ.items() if not k.startswith('GIT_')}
        self.env.update(GIT_ENV)
        subprocess.run(['git', 'init', '-q'], cwd=self.repo, env=self.env, check=True, capture_output=True)
        (self.repo / 'scripts').mkdir()
        shutil.copyfile(CHECK, self.repo / 'scripts' / 'check-repo.py')
        self.adr_dir = self.repo / 'docs' / 'adr'
        self.adr_dir.mkdir(parents=True)

    def git(self, *args):
        subprocess.run(['git', *args], cwd=self.repo, env=self.env, check=True, capture_output=True)

    def run_check(self, *args):
        return subprocess.run(
            [sys.executable, '-I', str(self.repo / 'scripts' / 'check-repo.py'), *args],
            cwd=self.repo, capture_output=True, text=True, env=self.env,
        )

    def test_unique_adr_prefixes_pass(self):
        (self.adr_dir / '0001-first.md').write_text('# First\n', encoding='utf-8')
        (self.adr_dir / '0012-second.md').write_text('# Second\n', encoding='utf-8')
        (self.adr_dir / 'README.md').write_text('# Notes\n', encoding='utf-8')
        res = self.run_check()
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
        self.assertIn('ADR-prefix scan: 0 findings', res.stdout)

    def test_duplicate_adr_prefix_fails_in_tree_and_staged_modes(self):
        (self.adr_dir / '0012-console-ui.md').write_text('# Console UI\n', encoding='utf-8')
        (self.adr_dir / '0012-playbook.md').write_text('# Playbook\n', encoding='utf-8')
        tree_res = self.run_check()
        self.assertEqual(tree_res.returncode, 1, tree_res.stdout + tree_res.stderr)
        self.assertIn('adr-prefix: duplicate ADR number 0012:', tree_res.stdout)
        self.assertIn('ADR-prefix scan: 1 findings', tree_res.stdout)

        self.git('add', 'docs/adr/0012-console-ui.md')
        self.git('commit', '-qm', 'base')
        self.git('add', 'docs/adr/0012-playbook.md')
        staged_res = self.run_check('--staged')
        self.assertEqual(staged_res.returncode, 1, staged_res.stdout + staged_res.stderr)
        self.assertIn('adr-prefix: duplicate ADR number 0012:', staged_res.stdout)


if __name__ == '__main__':
    unittest.main(verbosity=2)
