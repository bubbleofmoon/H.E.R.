#!/usr/bin/env python3
"""Tests for scripts/lockfile-exceptions.py.

Run: python -I scripts/tests/test_lockfile_exceptions.py
"""
from __future__ import annotations

import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parent.parent.parent
SCRIPT = ROOT / 'scripts' / 'lockfile-exceptions.py'
SCAN_PUBLIC = ROOT / 'scripts' / 'scan-public.py'


def run_helper(root: Path, *args: str) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [sys.executable, '-I', str(SCRIPT), '--root', str(root), *args],
        cwd=root,
        capture_output=True,
        text=True,
        encoding='utf-8',
    )


class LockfileExceptionsTests(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp(prefix='lockfile-exc-'))
        self.addCleanup(shutil.rmtree, self.tmp, ignore_errors=True)
        (self.tmp / '.gitleaks.toml').write_text('title = "test"\n', encoding='utf-8')
        (self.tmp / '.public-scan.json').write_bytes(
            b'{\r\n  "numeric_exceptions": [],\r\n  "path_exceptions": []\r\n}\r\n',
        )

    def test_cargo_and_npm_checksum_lines_emit_and_write_idempotently(self):
        (self.tmp / 'her').mkdir()
        (self.tmp / 'her-ui').mkdir()
        d_a = '1234' + '5678'
        d_b = '9988' + '7766'
        d_c = '0011' + '2233'
        d_d = '4455' + '6677'
        d_e = '8899' + '00'
        d_f = '123' + '4567'
        d_g = '98765' + '4321'
        (self.tmp / 'her' / 'Cargo.lock').write_text(
            '[[package]]\n'
            'name = "demo"\n'
            f'version = "{d_a}.0.0"\n'
            f'checksum = "aa{d_a}bb{d_b}cc{d_c}{d_d}{d_e}aabbccddeeff{d_c}"\n',
            encoding='utf-8',
        )
        (self.tmp / 'her-ui' / 'package-lock.json').write_text(
            '{\n'
            '  "packages": {\n'
            '    "node_modules/demo": {\n'
            f'      "resolved": "https://example.invalid/demo-{d_f}.tgz",\n'
            f'      "integrity": "sha512-AbC{d_a}Def+GhI{d_g}JkL=="\n'
            '    }\n'
            '  }\n'
            '}\n',
            encoding='utf-8',
        )

        dry = run_helper(self.tmp, 'her/Cargo.lock', 'her-ui/package-lock.json')
        self.assertEqual(dry.returncode, 0, dry.stdout + dry.stderr)
        entries = json.loads(dry.stdout)
        # Only the checksum= and "integrity": lines qualify; version= and resolved= must not be included.
        self.assertEqual([e['path'] for e in entries], [
            'her/Cargo.lock',
            'her/Cargo.lock',
            'her/Cargo.lock',
            'her/Cargo.lock',
            'her-ui/package-lock.json',
            'her-ui/package-lock.json',
        ])
        self.assertEqual(entries[0]['value'], '-'.join(d_a))
        self.assertEqual(entries[1]['value'], '-'.join(d_b))
        self.assertEqual(entries[2]['value'], '-'.join(d_c + d_d + d_e))
        self.assertEqual(entries[3]['value'], '-'.join(d_c))
        self.assertEqual(entries[4]['value'], '-'.join(d_a))
        self.assertEqual(entries[5]['value'], '-'.join(d_g))
        for entry in entries:
            self.assertNotIn(f'aa{d_a}bb', dry.stdout)

        written = run_helper(self.tmp, '--write', 'her/Cargo.lock', 'her-ui/package-lock.json')
        self.assertEqual(written.returncode, 0, written.stdout + written.stderr)
        raw_cfg = (self.tmp / '.public-scan.json').read_bytes()
        self.assertIn(b'\r\n', raw_cfg)
        cfg = json.loads(raw_cfg.decode('utf-8'))
        self.assertEqual(len(cfg['numeric_exceptions']), 6)

        rerun = run_helper(self.tmp, '--write', 'her/Cargo.lock', 'her-ui/package-lock.json')
        self.assertEqual(rerun.returncode, 0, rerun.stdout + rerun.stderr)
        self.assertEqual(json.loads(rerun.stdout), [])
        self.assertEqual(len(json.loads((self.tmp / '.public-scan.json').read_text(encoding='utf-8'))['numeric_exceptions']), 6)

        # Verify scan-public.py accepts the generated exceptions for the checksum/integrity lines.
        if shutil.which('gitleaks') or os.environ.get('HER_GITLEAKS'):
            scan = subprocess.run(
                [sys.executable, '-I', str(SCAN_PUBLIC), '--root', str(self.tmp)],
                capture_output=True, text=True, encoding='utf-8',
            )
            # Non-checksum lines (version / resolved) remain flagged, checksum lines are reviewed (6 reviewed).
            self.assertIn('6 reviewed digit runs', scan.stdout)
            self.assertNotIn('her/Cargo.lock:4', scan.stdout)
            self.assertNotIn('her-ui/package-lock.json:5', scan.stdout)

    def test_rejects_non_lockfile_path(self):
        (self.tmp / 'notes.md').write_text('1234' + '5678\n', encoding='utf-8')
        res = run_helper(self.tmp, 'notes.md')
        self.assertEqual(res.returncode, 2)
        self.assertIn('unsupported path', res.stderr)


if __name__ == '__main__':
    unittest.main(verbosity=2)
