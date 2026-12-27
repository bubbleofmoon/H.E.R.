#!/usr/bin/env python3
"""Tests for scripts/ci/ci_suite.py and the run-tests.py options that use it (known red, shard, only, filter).

Unit cases import ci_suite. End-to-end cases (Linux only) run scripts/ci/run-tests.py with a fake
`cargo` first on PATH: a POSIX shell script that prints libtest-style lines, exits 0 or 101 for the
target named by FAKE_FAIL_TARGET, never builds anything and appends its arguments to FAKE_CARGO_LOG.
Cases that check classification select targets with --only, so the scripts target (real test
scripts) never runs; the shard case runs the full list, where the scripts target fails at once
because the fake build leaves no binaries.
Run: python -I scripts/tests/test_ci_suite.py
"""
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import re
import runpy
import shutil
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parent.parent.parent
sys.path.insert(0, str(ROOT / 'scripts' / 'ci'))
import ci_suite  # noqa: E402

RUN_TESTS = ROOT / 'scripts' / 'ci' / 'run-tests.py'
FAKE_CARGO = '''#!/bin/sh
if [ -n "$FAKE_CARGO_LOG" ]; then printf '%s\\n' "$*" >> "$FAKE_CARGO_LOG"; fi
if [ "$1" = build ]; then exit 0; fi
target=unit
previous=
for argument in "$@"; do
  if [ "$previous" = --test ]; then target=$argument; fi
  previous=$argument
done
if [ "$target" = "$FAKE_FAIL_TARGET" ]; then
  if [ -z "$FAKE_FAIL_TEST" ]; then exit 101; fi
  echo "test ok_one ... ok"
  echo "test $FAKE_FAIL_TEST ... FAILED"
  echo "failures:"
  echo "    $FAKE_FAIL_TEST"
  echo "test result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s"
  exit 101
fi
if [ -n "$FAKE_NO_MATCH" ]; then
  echo "test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 3 filtered out; finished in 0.01s"
  exit 0
fi
echo "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s"
exit 0
'''
LIST_HEADER = '# Known red for the fake run.\n'


class DshContractRetired(unittest.TestCase):
    def test_dsh_contract_script_and_target_are_retired(self):
        self.assertFalse((ROOT / 'scripts/ci/dsh-contract.py').exists())
        self.assertFalse((ROOT / 'her/dsh-contract-versions.txt').exists())
        self.assertNotIn('dsh_contract', (ROOT / 'scripts/ci/run-tests.py').read_text(encoding='utf-8'))


class KnownRedList(unittest.TestCase):
    def test_parses_entries_and_ignores_comments_and_blank_lines(self):
        entries = ci_suite.parse_known_red('# note\n\nlinux harness_e2e boom #40\nany unit x #1\n')
        self.assertEqual(entries, [
            {'os': 'linux', 'target': 'harness_e2e', 'test': 'boom', 'ticket': '#40'},
            {'os': 'any', 'target': 'unit', 'test': 'x', 'ticket': '#1'},
        ])

    def test_rejects_malformed_lines(self):
        for line in ('linux harness_e2e boom',
                     'mac harness_e2e boom #40',
                     'linux harness_e2e boom 40',
                     'linux harness_e2e boom #0',
                     'linux harness_e2e boom #x',
                     'linux harness_e2e * #40'):
            with self.subTest(line=line):
                with self.assertRaises(ci_suite.ListError):
                    ci_suite.parse_known_red(line + '\n')

    def test_for_os_keeps_host_and_any(self):
        entries = ci_suite.parse_known_red('linux a t #1\nwindows b t #2\nany c t #3\n')
        kept = ci_suite.for_os(entries, 'linux')
        self.assertEqual([entry['target'] for entry in kept], ['a', 'c'])


class FailedTests(unittest.TestCase):
    SUMMARY_2 = 'test result: FAILED. 3 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s'

    def test_footer_accounts_for_interleaved_output(self):
        lines = ['test mod_a::first ... fixture', 'FAILED', 'test b ... FAILED',
                 'failures:', '', '---- mod_a::first stdout ----', 'test b ... ok', '',
                 'failures:', '    b', '    mod_a::first', '', self.SUMMARY_2, '']
        self.assertEqual(ci_suite.failed_tests(lines), ['b', 'mod_a::first'])

    def test_empty_diagnostic_section_preserves_only_a_complete_failure_footer(self):
        inline = ['test a ... FAILED', 'test b ... FAILED']
        footer = ['failures:', '    a', '    b', '', self.SUMMARY_2]
        report = ['failures:', '', *footer]
        for progress in [inline, ['test a ... fixture', 'FAILED', inline[1]],
                         ['test a ... fixture', 'FAILED', 'test b ... fixture', 'FAILED']]:
            with self.subTest(progress=progress):
                lines = '\r\n'.join([*progress, *report]).splitlines()
                names = ci_suite.failed_tests(lines)
                self.assertEqual(names, ['a', 'b'])
                self.assertEqual(ci_suite.tests_run(lines), 5)
                self.assertEqual(ci_suite.classify('unit', 101, names, []), ([], ['a', 'b']))

        for gap in [[], [' '], ['\t'], ['', ''], ['noise'], ['', 'failures:', ''], ['    a', '    b']]:
            with self.subTest(gap=gap):
                self.assertIsNone(ci_suite.failed_tests([*inline, 'failures:', *gap, *footer]))
        for rows in [
            [*inline, 'failures:', '', 'failures:', self.SUMMARY_2],
            ['failures:', '', 'failures:', '    a', '    a', self.SUMMARY_2],
            ['failures:', '', 'failures:', '    a', '    bad/name', self.SUMMARY_2],
            ['test a ... ok', *report], ['test other ... FAILED', *report],
            report[:-1], [*report, self.SUMMARY_2], [*report[:-1], self.SUMMARY_2.replace('2 failed', '3 failed')],
        ]:
            with self.subTest(rows=rows):
                self.assertIsNone(ci_suite.failed_tests(rows))
        self.assertIsNone(ci_suite.failed_tests(report, ["process didn't exit successfully: fixture (signal: 11)"]))

    def test_captured_diagnostics_are_not_footers_or_summary_counts(self):
        prefix = ['test a ... fixture', 'FAILED', 'test b ... FAILED', 'failures:', '', '---- a stdout ----']
        footer = ['failures:', '    a', '    b', '', self.SUMMARY_2, '']
        capture = ['    failures: [],', 'failures:', 'test result: fixture', 'test a ... ok',
                   self.SUMMARY_2.replace('FAILED', 'ok').replace('2 failed', '0 failed')]
        lines = [*prefix, *capture, '', *footer]
        self.assertEqual(ci_suite.failed_tests(lines), ['a', 'b'])
        self.assertEqual(ci_suite.tests_run(lines), 5)
        for body in [footer, footer[:3]]:
            with self.subTest(body=body):
                self.assertIsNone(ci_suite.failed_tests([*prefix, *body, *footer]))
        self.assertIsNone(ci_suite.failed_tests([*prefix, *capture, *footer[:-3]]))

    def test_ambiguous_names_and_incomplete_logs_are_unresolved(self):
        footer = ['failures:', '    a', '    b']
        failed = [*footer, self.SUMMARY_2]
        inline = ['test a ... FAILED', 'test b ... FAILED']
        for rows in [
            [*inline, 'failures:', self.SUMMARY_2],
            [*inline, *footer, self.SUMMARY_2.split(' ignored')[0]],
            [*inline, 'failures:', '    a', '    a', self.SUMMARY_2],
            [*inline, 'failures:', '    a', 'noise', '    b', self.SUMMARY_2],
            [*footer, *failed], [*failed, 'trailing'], [*failed, *failed],
            ['test b - should panic ... ok', *failed],
            ['test b ... ignored, helper', *failed],
            ['test c - should panic ... FAILED', *failed],
            [*failed, self.SUMMARY_2.replace('FAILED', 'ok')],
            [*failed, 'test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s'],
        ]:
            with self.subTest(rows=rows):
                self.assertIsNone(ci_suite.failed_tests(rows))
        for unsafe in ['path/to/value', 'token-like', 'name' + '1' * 7, ' extra_space', 'bad:colon']:
            with self.subTest(unsafe=unsafe):
                self.assertIsNone(ci_suite.failed_tests(['failures:', '    a', '    ' + unsafe, self.SUMMARY_2]))
                self.assertIsNone(ci_suite.failed_tests(['test a ... FAILED', f'test {unsafe} ... FAILED', self.SUMMARY_2]))
        self.assertEqual(ci_suite.failed_tests(['test a - should panic ... FAILED', inline[1], self.SUMMARY_2]),
                         ['a', 'b'])

    def test_truncated_harness_and_malformed_footer_cannot_fall_back_to_inline(self):
        lines = ['test a ... FAILED', 'test b ... FAILED']
        for prefix in [['running 6 tests', *lines], [*lines, 'failures: '],
                       [*lines, 'failures:', '---- a stdout ----', '    a', '    b']]:
            with self.subTest(prefix=prefix):
                self.assertIsNone(ci_suite.failed_tests([*prefix, self.SUMMARY_2]))

    def test_inline_evidence_may_be_partial_but_cannot_contradict_the_summary(self):
        summary = self.SUMMARY_2.replace('3 passed', '1 passed').replace('0 ignored', '1 ignored')
        failed = ['failures:', '    a', '    b', summary]
        self.assertEqual(ci_suite.failed_tests(['running 4 tests', 'test c ... ok', *failed]), ['a', 'b'])
        for prefix in [
            ['test c ... ok', 'test d ... ok'],
            ['test c ... ignored', 'test d ... ignored, helper'],
            ['test c - should panic ... ok', 'test c ... ignored'],
            ['running many tests'], ['running -1 test'], ['running 4 tests', 'running 4 tests'],
            ['running ' + '9' * 5000 + ' tests'],
        ]:
            with self.subTest(prefix=prefix[0][:32]):
                self.assertIsNone(ci_suite.failed_tests([*prefix, *failed]))
        huge = summary.replace('1 passed', '9' * 5000 + ' passed')
        self.assertIsNone(ci_suite.failed_tests([*failed[:-1], huge]))
        self.assertEqual(ci_suite.tests_run([huge]), 0)

    def test_names_failures_matching_the_summary(self):
        lines = ['test a ... FAILED', 'test b ... FAILED', self.SUMMARY_2]
        self.assertEqual(ci_suite.failed_tests(lines), ['a', 'b'])

    def test_count_mismatch_is_not_accounted(self):
        lines = ['test a ... FAILED', 'test b ... FAILED', self.SUMMARY_2.replace('2 failed', '3 failed')]
        self.assertIsNone(ci_suite.failed_tests(lines))

    def test_missing_summary_is_not_accounted(self):
        self.assertIsNone(ci_suite.failed_tests(['test a ... FAILED']))

    def test_crlf_text_parses(self):
        text = 'test a ... FAILED\r\ntest b ... FAILED\r\n' + self.SUMMARY_2 + '\r\n'
        self.assertEqual(ci_suite.failed_tests(text.splitlines()), ['a', 'b'])


class WindowsSlotEnvironment(unittest.TestCase):
    def test_replaces_caller_git_and_powershell_environment(self):
        source = {
            'USERPROFILE': r'C:\Profiles\fixture',
            'PROGRAMFILES': r'D:\Applications',
            'SYSTEMROOT': r'D:\Windows',
            'PSMODULEPATH': r'D:\PowerShell\7\Modules;D:\runtime\Modules',
            'GIT_CONFIG_COUNT': '2',
            'GIT_CONFIG_KEY_0': 'credential.helper',
            'git_config_value_0': 'fixture',
            'CARGO_TARGET_DIR': r'D:\targets',
            'HER_TEST_BLOCK_PUBLIC_HOSTS': '1',
        }

        child = ci_suite.windows_slot_environment(source)

        self.assertEqual(child['PSModulePath'], ';'.join([
            r'C:\Profiles\fixture\Documents\WindowsPowerShell\Modules',
            r'D:\Applications\WindowsPowerShell\Modules',
            r'D:\Windows\System32\WindowsPowerShell\v1.0\Modules',
        ]))
        self.assertFalse(any(key.upper().startswith('GIT_CONFIG_') for key in child))
        self.assertEqual(child['CARGO_TARGET_DIR'], r'D:\targets')
        self.assertEqual(child['HER_TEST_BLOCK_PUBLIC_HOSTS'], '1')
        self.assertEqual(source['GIT_CONFIG_COUNT'], '2', 'caller environment must remain unchanged')

    def test_does_not_require_a_caller_psmodulepath(self):
        child = ci_suite.windows_slot_environment({'USERPROFILE': r'C:\Profiles\fixture'})
        self.assertTrue(child['PSModulePath'].startswith(
            r'C:\Profiles\fixture\Documents\WindowsPowerShell\Modules;'))
        self.assertTrue(child['PSModulePath'].endswith(
            r'C:\Windows\System32\WindowsPowerShell\v1.0\Modules'))

    def test_runner_applies_isolation_before_building_the_slot_environment(self):
        source = {
            'USERPROFILE': r'C:\Profiles\fixture',
            'PSMODULEPATH': r'C:\Program Files\PowerShell\7\Modules',
            'GIT_CONFIG_COUNT': '1',
            'HER_TEST_BLOCK_PUBLIC_HOSTS': '0',
        }
        evidence = Path('evidence')
        repo = Path('workspace/repo')
        env, slot = ci_suite.run_tests_environment(
            source,
            evidence=evidence,
            repo=repo,
            actual_username='fixture',
        )
        expected = {
            'CARGO_TARGET_DIR': str(repo.parent / 'her-ci-target'),
            'HER_INSTALL_ROOT': str(evidence / 'unused-install-root'),
            'HER_TASK_SCHEDULER_FILE': str(evidence / 'task-scheduler.xml'),
            'HER_TEST_BLOCK_PUBLIC_HOSTS': '1',
            'USERNAME': 'fixture',
        }
        for key, value in expected.items():
            with self.subTest(environment='base', key=key):
                self.assertEqual(env[key], value)
            with self.subTest(environment='slot', key=key):
                self.assertEqual(slot[key], value)
        self.assertFalse(any(key.upper().startswith('GIT_CONFIG_') for key in slot))
        self.assertNotIn('PSMODULEPATH', slot)
        self.assertIn('PSModulePath', slot)


class Classify(unittest.TestCase):
    def entries(self, text):
        return ci_suite.parse_known_red(text)

    def test_exit_zero_has_no_findings(self):
        self.assertEqual(ci_suite.classify('t', 0, None, []), ([], []))

    def test_all_listed_is_known(self):
        known, unknown = ci_suite.classify('t', 101, ['a', 'b'], self.entries('linux t a #1\nlinux t b #2\n'))
        self.assertEqual([(test, entry['ticket']) for test, entry in known], [('a', '#1'), ('b', '#2')])
        self.assertEqual(unknown, [])

    def test_one_unlisted_is_unknown(self):
        known, unknown = ci_suite.classify('t', 101, ['a', 'b'], self.entries('linux t a #1\n'))
        self.assertEqual([test for test, _ in known], ['a'])
        self.assertEqual(unknown, ['b'])

    def test_crash_without_names_is_unknown(self):
        self.assertEqual(ci_suite.classify('t', 101, None, self.entries('linux t a #1\n')), ([], ['<exit 101>']))

    def test_named_failures_with_an_abnormal_exit_are_unknown(self):
        self.assertEqual(ci_suite.classify('t', 3, ['a'], self.entries('linux t a #1\n')), ([], ['<exit 3>']))

    def test_entries_for_other_targets_are_ignored(self):
        self.assertEqual(ci_suite.classify('t', 101, ['a'], self.entries('linux other a #1\n')), ([], ['a']))


class Shard(unittest.TestCase):
    def test_parse_shard_accepts_k_of_n(self):
        self.assertEqual(ci_suite.parse_shard('2/5'), (2, 5))

    def test_parse_shard_rejects_bad_specs(self):
        for spec in ('0/5', '6/5', '1-5', ''):
            with self.subTest(spec=spec):
                with self.assertRaises(ValueError):
                    ci_suite.parse_shard(spec)

    def test_parts_are_disjoint_complete_ordered_and_deterministic(self):
        items = list(ci_suite.WEIGHTS) + ['x1', 'x2', 'x3']
        parts = [ci_suite.shard(items, k, 5) for k in range(1, 6)]
        self.assertEqual(sorted(sum(parts, [])), sorted(items))
        for part in parts:
            self.assertEqual(part, [item for item in items if item in part])
        self.assertEqual(parts, [ci_suite.shard(items, k, 5) for k in range(1, 6)])

    def test_windows_shard_leaves_room_for_serial_unit_suite(self):
        targets = [(name, 'test') for name in ci_suite.WEIGHTS]
        targets += [(f'light{i}', 'test') for i in range(25)]

        def groups(host):
            with patch('os.name', host):
                return [ci_suite.shard(targets, k, 5, key=lambda c: c[0]) for k in range(1, 6)]

        windows = groups('nt')
        self.assertEqual(windows[0], [('unit', 'test')])
        self.assertEqual(sorted(sum(windows, [])), sorted(targets))
        for part in windows:
            self.assertEqual(part, [cmd for cmd in targets if cmd in part])
        self.assertGreater(len(groups('posix')[0]), 1)

    def test_windows_runner_splits_only_the_serial_unit_command(self):
        real_run = subprocess.run

        def plan(*args):
            calls = []

            def fake_cargo(cmd, **kwargs):
                if cmd[0] != 'cargo':
                    return real_run(cmd, **kwargs)
                calls.append(cmd)
                return subprocess.CompletedProcess(cmd, 0)

            with (tempfile.TemporaryDirectory() as tmp,
                  patch('sys.argv', [str(RUN_TESTS), '--evidence', tmp, *args]),
                  patch('sys.path', sys.path.copy()), patch('sys.stdout'), patch('sys.stderr'),
                  patch.dict(os.environ, GITHUB_STEP_SUMMARY=''), patch('sys.platform', 'win32'),
                  patch.object(ci_suite, 'os') as host,
                  patch('subprocess.check_output', return_value='fixture'),
                  patch('subprocess.run', side_effect=fake_cargo),
                  self.assertRaises(SystemExit) as done):
                host.name = 'nt'
                runpy.run_path(str(RUN_TESTS), run_name='__main__')
            self.assertEqual(done.exception.code, 0)
            return calls

        build, unit, *other = plan()
        self.assertEqual(unit, 'cargo test --locked --features parity-clock --bin her -- --test-threads=1'.split())
        groups = [plan('--shard', f'{k}/5') for k in range(1, 6)]
        self.assertEqual(groups[0], [build, [*unit, '--skip', 'console::', '--skip', 'harness::']])
        self.assertEqual(groups[1][1], [*unit, 'console::', 'harness::'])
        self.assertTrue(all(group[0] == build for group in groups))
        remaining = groups[1][2:] + [cmd for group in groups[2:] for cmd in group[1:]]
        self.assertCountEqual(remaining, other)

    def test_filtered_linux_and_other_shard_counts_keep_original_commands(self):
        build = ('build', 'build --bins')
        for host, count, filtered in [('nt', 5, True), ('nt', 1, False), ('nt', 3, False), ('posix', 5, False)]:
            with self.subTest(host=host, count=count, filtered=filtered), patch('os.name', host):
                targets = [('unit', 'test example --' if filtered else 'test --'), ('herupdate', 'test')]
                for k in range(1, count + 1):
                    group = ci_suite.shard_commands([build, *targets], k, count, filtered=filtered)
                    self.assertEqual(group, [build, *ci_suite.shard(targets, k, count, key=lambda c: c[0])])

    def test_unit_weight_is_18_for_solo_windows_quick_batch(self):
        self.assertEqual(ci_suite.WEIGHTS['unit'], 18)


@unittest.skipIf(os.name == 'nt', 'the fake cargo is a POSIX shell script')
class RunTests(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.tmp = Path(self._tmp.name)
        self.bin = self.tmp / 'bin'
        self.bin.mkdir()
        cargo = self.bin / 'cargo'
        cargo.write_text(FAKE_CARGO, encoding='utf-8')
        os.chmod(cargo, 0o755)
        self.cargo_log = self.tmp / 'cargo.log'

    def tearDown(self):
        self._tmp.cleanup()

    def run_tests(self, *args, known=None, fail_target='harness_e2e', fail_test='boom', no_match=False):
        env = {key: value for key, value in os.environ.items() if key not in ('GITHUB_ACTIONS', 'GITHUB_STEP_SUMMARY')}
        env.update(PATH=str(self.bin) + os.pathsep + os.environ.get('PATH', ''),
                   FAKE_FAIL_TARGET=fail_target, FAKE_FAIL_TEST=fail_test, FAKE_NO_MATCH='1' if no_match else '',
                   FAKE_CARGO_LOG=str(self.cargo_log), CARGO_TARGET_DIR=str(self.tmp / 'target'))
        extra = []
        if known is not None:
            known_file = self.tmp / 'known-red.txt'
            known_file.write_text(LIST_HEADER + known, encoding='utf-8')
            extra = ['--known-red', str(known_file)]
        return subprocess.run([sys.executable, '-I', str(RUN_TESTS), '--evidence', tempfile.mkdtemp(dir=self.tmp), *extra, *args],
                              env=env, cwd=str(ROOT), capture_output=True, text=True, encoding='utf-8',
                              errors='replace', timeout=600)

    @staticmethod
    def run_names(output):
        return re.findall(r'^RUN (\S+):', output, re.M)

    def test_listed_failure_is_known_red_and_passes(self):
        result = self.run_tests('--only', 'harness_e2e', known='linux harness_e2e boom #40\n')
        out = result.stdout
        self.assertEqual(result.returncode, 0, out + result.stderr)
        self.assertIn('KNOWN RED (1', out)
        self.assertIn('harness_e2e::boom #40', out)
        self.assertIn('UNLISTED FAILURES (0)', out)

    def test_now_passing_names_only_listed_tests_seen_passing(self):
        result = self.run_tests('--only', 'harness_e2e', known='linux harness_e2e ok_one #40\nlinux harness_e2e other #41\n')
        out = result.stdout
        self.assertEqual(result.returncode, 1, out + result.stderr)
        self.assertIn('UNLISTED FAILURES (1', out)
        self.assertIn('harness_e2e::boom', out)
        now_passing = out[out.index('KNOWN RED NOW PASSING'):out.index('UNLISTED FAILURES')]
        self.assertIn('harness_e2e::ok_one #40', now_passing)
        self.assertNotIn('other', now_passing)

    def test_now_passing_is_empty_when_the_target_crashed(self):
        result = self.run_tests('--only', 'harness_e2e', known='linux harness_e2e ok_one #40\n', fail_test='')
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn('KNOWN RED NOW PASSING (0)', result.stdout)

    def test_failure_without_known_red_list_fails(self):
        result = self.run_tests('--only', 'harness_e2e')
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)

    def test_crash_is_never_known(self):
        result = self.run_tests('--only', 'harness_e2e', known='linux harness_e2e boom #40\n', fail_test='')
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn('harness_e2e::<exit 101>', result.stdout)

    def test_malformed_known_red_list_exits_2_before_any_run(self):
        result = self.run_tests('--only', 'harness_e2e', known='linux harness_e2e boom\n')
        self.assertEqual(result.returncode, 2, result.stdout + result.stderr)
        self.assertIn('KNOWN-RED LIST ERROR', result.stdout)
        self.assertNotIn('RUN ', result.stdout)

    def test_only_runs_build_and_the_named_target(self):
        result = self.run_tests('--only', 'harness_e2e')
        self.assertEqual(self.run_names(result.stdout), ['build', 'harness_e2e'], result.stdout + result.stderr)

    def test_herupdate_runs_the_binary_test_target(self):
        result = self.run_tests('--only', 'herupdate')
        out = result.stdout + result.stderr
        self.assertEqual(result.returncode, 0, out)
        self.assertEqual(self.run_names(result.stdout), ['build', 'herupdate'], out)
        self.assertIn('--bin herupdate -- --test-threads=1', self.cargo_log.read_text())

    def test_control_stop_runs_the_example_tests(self):
        result = self.run_tests('--only', 'control_stop')
        out = result.stdout + result.stderr
        self.assertEqual(result.returncode, 0, out)
        self.assertEqual(self.run_names(result.stdout), ['build', 'control_stop'], out)
        self.assertEqual(self.cargo_log.read_text(encoding='utf-8').splitlines(), [
            'build --locked --features parity-clock --bins',
            'test --locked --features parity-clock --example control_stop -- --test-threads=1',
        ])

    def test_only_unknown_name_exits_2_listing_valid_names(self):
        result = self.run_tests('--only', 'nope')
        self.assertEqual(result.returncode, 2)
        self.assertIn('nope', result.stdout + result.stderr)
        self.assertIn('harness_e2e', result.stdout + result.stderr)

    def test_only_with_shard_exits_2(self):
        result = self.run_tests('--only', 'harness_e2e', '--shard', '1/5')
        self.assertEqual(result.returncode, 2, result.stdout + result.stderr)

    def test_filter_reaches_the_cargo_invocation_before_the_separator(self):
        result = self.run_tests('--only', 'harness_e2e', '--filter', 'boom', fail_target='')
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn('--test harness_e2e boom --', self.cargo_log.read_text(encoding='utf-8'))

    def test_filter_on_the_scripts_target_exits_2(self):
        result = self.run_tests('--only', 'scripts', '--filter', 'boom')
        self.assertEqual(result.returncode, 2, result.stdout + result.stderr)

    def test_filter_matching_no_test_fails(self):
        result = self.run_tests('--only', 'harness_e2e', '--filter', 'nothing', fail_target='', no_match=True)
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn('--filter nothing: matched no tests', result.stdout)

    def test_empty_shard_is_an_error(self):
        result = self.run_tests('--only', 'harness_e2e', '--shard', '')
        self.assertEqual(result.returncode, 2, result.stdout + result.stderr)

    def test_empty_only_is_an_error(self):
        self.assertEqual(self.run_tests('--only', '').returncode, 2)

    def test_shards_cover_every_target_once_and_always_build(self):
        full = self.run_names(self.run_tests(fail_target='', fail_test='').stdout)
        self.assertIn('scripts', full)
        expected = sorted(name for name in full if name != 'build')
        union = []
        for k in range(1, 6):
            names = self.run_names(self.run_tests('--shard', f'{k}/5', fail_target='', fail_test='').stdout)
            self.assertEqual(names[0], 'build', f'shard {k}/5')
            union.extend(name for name in names if name != 'build')
        self.assertEqual(sorted(union), expected)


class LocalReceipts(unittest.TestCase):
    """Use real Git and both CLI entry points with only the build tool replaced."""

    OK = 'test result: ok. 2 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.01s'
    FAIL = ('test a ... fixture\nFAILED\nfailures:\n    a\n\n'
            'test result: FAILED. 1 passed; 1 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.01s')

    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.wt = self.root / 'branch tree'
        self.ci = self.wt / 'scripts/ci'
        self.ci.mkdir(parents=True)
        (self.wt / 'her/tests').mkdir(parents=True)
        (self.wt / 'her/tests/branch_only.rs').touch()
        (self.wt / 'her-memory').mkdir()
        for script in ('run-tests.py', 'ci_suite.py', 'suite_receipt.py'):
            shutil.copyfile(RUN_TESTS.with_name(script), self.ci / script)
        self.env = {k: v for k, v in os.environ.items() if not k.upper().startswith(('GIT_', 'GITHUB_'))}
        self.env.update(PYTHONUTF8='1', FIXTURE_OK=self.OK, PATH=str(self.root) + os.pathsep + self.env['PATH'])
        self.git('init', '-q')
        self.git('add', '.')
        self.git('-c', 'user.email=fixture@example.invalid', '-c', 'user.name=fixture',
                 'commit', '-q', '-m', 'fixture')
        self.runner = self.ci / 'run-tests.py'
        self.options = []
        if os.name == 'nt':
            self.runner = RUN_TESTS
            slot = self.root / 'slot.ps1'
            slot.write_text("""
param($Ticket, $WorkTree, $EvidenceDir, $RunName, $Cargo)
$ErrorActionPreference = 'Stop'
if ($RunName -eq 'branch_only') { Remove-Item -LiteralPath (Join-Path $WorkTree 'untracked') }
if ($RunName -eq 'herupdate') {
    $data = @{code=0;out=$env:FIXTURE_OK;err=''}
} elseif ($RunName -eq 'build') {
    $data = @{code=0;out='';err=''}
} else {
    $data = $env:FIXTURE_RESULT | ConvertFrom-Json
}
if ($RunName -eq 'unit' -and $env:FIXTURE_MISSING) { exit 1 }
$base = Join-Path $EvidenceDir $RunName
[IO.File]::WriteAllText("$base.stdout.log", [string]$data.out)
[IO.File]::WriteAllText("$base.stderr.log", [string]$data.err)
[IO.File]::WriteAllText("$base.exit.txt", [string]$data.code)
exit $data.code
""", encoding='utf-8')
            self.options = ['--slot-ticket', 'fixture', '--slot-worktree', str(self.wt), '--slot-script', str(slot)]
        else:
            cargo = self.root / 'cargo'
            cargo.write_text("""#!/usr/bin/env python3
import json, os, sys
if sys.argv[1] == 'build':
    sys.exit(0)
if 'herupdate' in sys.argv:
    print(os.environ['FIXTURE_OK'])
    sys.exit(0)
if os.environ.get('FIXTURE_MISSING'):
    os.unlink(os.environ['FIXTURE_MISSING'])
    sys.exit(1)
if 'branch_only' in sys.argv:
    os.unlink('../untracked')
row = json.loads(os.environ['FIXTURE_RESULT'])
print(row['out'])
print(row['err'], file=sys.stderr)
sys.exit(row['code'])
""", encoding='utf-8')
            cargo.chmod(0o755)

    def command(self, *cmd):
        return subprocess.run(cmd, cwd=self.wt, env=self.env, stdin=subprocess.DEVNULL, capture_output=True,
                              text=True, encoding='utf-8', timeout=45,
                              creationflags=subprocess.CREATE_NO_WINDOW if os.name == 'nt' else 0)

    def git(self, *args):
        result = self.command('git', *args)
        result.check_returncode()
        return result.stdout.strip()

    def suite(self, name, *args, targets='unit', out=OK, err='', code=0, expected=0):
        ev = self.root / name
        self.env['FIXTURE_RESULT'] = json.dumps(dict(code=code, out=out, err=err))
        result = self.command(sys.executable, '-I', '-B', str(self.runner), *self.options,
                              '--evidence', str(ev), '--only', targets, *args)
        self.assertEqual(result.returncode, expected, result.stdout + result.stderr)
        return ev

    def read(self, ev, file='results.json'):
        return json.loads((ev / file).read_bytes())

    def verify(self, *dirs, targets='unit', expected=0):
        result = self.command(sys.executable, '-I', '-B', str(RUN_TESTS.with_name('suite_receipt.py')),
                              '--only', targets, *map(str, dirs))
        self.assertEqual(result.returncode, expected, result.stderr + result.stdout)
        self.assertNotIn(str(self.root), result.stdout + result.stderr)
        self.assertNotIn('fixture', result.stdout + result.stderr)
        self.assertTrue(result.stdout, 'verifier did not produce an aggregate')
        return json.loads(result.stdout)

    def replace_receipt(self, ev, file, value):
        raw = value if isinstance(value, bytes) else json.dumps(value).encode()
        (ev / file).write_bytes(raw)
        if file != 'suite-complete.json':
            finish = self.read(ev, 'suite-complete.json')
            finish['digests'][file] = hashlib.sha256(raw).hexdigest()
            self.replace_receipt(ev, 'suite-complete.json', finish)

    def test_intermediate_crash_or_timeout_cannot_be_hidden_by_a_pass(self):
        first = self.suite('first', out=self.FAIL, code=101, expected=1)
        middle = self.suite('middle', out=self.FAIL, code=101, expected=1,
                            err="process didn't exit successfully: fixture (exit code: 3)")
        last = self.suite('last')
        self.verify(first, middle, last, expected=1)
        self.verify(first, last)
        (first / 'unit.timeout.txt').touch()
        self.verify(first, last, expected=1)

    def test_missing_modified_or_inconsistent_receipts_fail_closed(self):
        ev = self.suite('run')
        self.verify(ev)
        original = {path.name: path.read_bytes() for path in ev.iterdir()}
        for file in ['suite-start.json', 'suite-complete.json', 'results.json', 'unit.exit.txt',
                     'build.stdout.log', 'unit.stderr.log']:
            with self.subTest(missing=file):
                (ev / file).unlink()
                self.verify(ev, expected=1)
                (ev / file).write_bytes(original[file])
        (ev / 'unit.stderr.log').write_bytes(b'fixture')
        self.verify(ev, expected=1)
        (ev / 'unit.stderr.log').write_bytes(original['unit.stderr.log'])
        for file, raw in [
            ('unit.exit.txt', b'unknown'), ('unit.exit.txt', b'101'), ('unit.stdout.log', b''),
            ('unit.stdout.log', self.FAIL.encode()), ('unit.stdout.log', (self.OK + '\n' + self.OK).encode()),
            ('unit.stdout.log', self.OK.replace('0 filtered', '1 filtered').encode()),
            ('unit.stdout.log', self.OK.replace('2 passed', '0 passed').encode()),
            ('suite-start.json', b'{"filter": "fixture", ' + original['suite-start.json'][1:]),
            ('suite-start.json', b'{"extra": NaN, ' + original['suite-start.json'][1:]),
        ]:
            with self.subTest(file=file, raw=raw[:20]):
                self.replace_receipt(ev, file, raw)
                self.verify(ev, expected=1)
                self.replace_receipt(ev, file, original[file])
        build, unit = self.read(ev)
        for change in [dict(tests_run=True), dict(tests_run=1), dict(exit=False), dict(exit=101),
                       dict(command=unit['command'] + ' --skip a'), dict(invocation=unit['invocation'] + ['a']),
                       dict(known=['fixture']), dict(target='../fixture')]:
            with self.subTest(row=change):
                self.replace_receipt(ev, 'results.json', [build, dict(unit, **change)])
                self.verify(ev, expected=1)
        for rows in [[build, unit, unit], [dict(build, exit=1), unit], [unit], []]:
            with self.subTest(rows=rows):
                self.replace_receipt(ev, 'results.json', rows)
                self.verify(ev, expected=1)

    def test_ordered_provenance_and_strict_run_options(self):
        first, repeat = self.suite('first'), self.suite('repeat')
        self.verify(first, repeat)
        self.verify(first, first, expected=1)
        self.verify(repeat, first, expected=1)
        for targets in ('unit,unit', 'unit,', 'unit,build', 'scripts', 'scripts-snapshot'):
            with self.subTest(targets=targets):
                self.verify(first, targets=targets, expected=1)

        start = self.read(repeat, 'suite-start.json')
        end = self.read(repeat, 'suite-complete.json')
        prior = self.read(first, 'suite-start.json')
        for change in [
            dict(run_id=prior['run_id']), dict(started_at=prior['started_at']),
            dict(evidence=str(first)), dict(known_red=0), dict(known_red=True), dict(filter='a'),
            dict(shard='1/1'), dict(explicit_worktree=1), dict(host='fixture'),
            dict(source=dict(start['source'], clean=1)), dict(source=dict(start['source'], clean=False)),
            dict(source=dict(start['source'], commit=None)), dict(source=dict(start['source'], commit='a' * 40)),
            dict(source=dict(start['source'], worktree=str(self.root))),
        ]:
            with self.subTest(change=change):
                self.replace_receipt(repeat, 'suite-complete.json',
                                     dict(end, **{k: v for k, v in change.items() if k in ('run_id', 'source')}))
                self.replace_receipt(repeat, 'suite-start.json', dict(start, **change))
                self.verify(first, repeat, expected=1)
        self.replace_receipt(repeat, 'suite-start.json', start)
        for change in [dict(source=dict(start['source'], commit='b' * 40)), dict(suite_exit=False),
                       dict(suite_exit=1), dict(completed_at=prior['started_at'])]:
            with self.subTest(change=change):
                self.replace_receipt(repeat, 'suite-complete.json', dict(end, **change))
                self.verify(first, repeat, expected=1)

    def test_last_failure_reopens_only_a_consistent_target(self):
        passed = self.suite('passed')
        failed = self.suite('failed', out=self.FAIL, code=101, expected=1)
        drift = self.suite('drift', out=self.FAIL.replace('1 passed', '2 passed'), code=101, expected=1)
        self.assertEqual(self.verify(passed, failed, expected=1)['unresolved'], ['unit'])
        self.assertEqual(self.verify(passed, drift, expected=1), {'error': 'invalid suite evidence'})

    def test_intermediate_short_pass_is_invalid_even_when_the_last_run_fails(self):
        long_failure = dict(targets='memory_library', out=self.OK + '\n' + self.FAIL, code=101, expected=1)
        first = self.suite('first', **long_failure)
        middle = self.suite('middle', targets='memory_library')
        last = self.suite('last', **long_failure)
        self.assertEqual(self.verify(first, middle, last, targets='memory_library', expected=1),
                         {'error': 'invalid suite evidence'})

    def test_multi_binary_fail_fast_allows_only_matching_prefixes(self):
        empty = self.OK.replace('2 passed', '0 passed').replace('1 ignored', '0 ignored')

        def memory(name, *lines, code=0):
            return self.suite(name, targets='memory_library', out='\n'.join(lines),
                              code=code, expected=int(bool(code)))

        failed = memory('failed', self.OK, self.FAIL, code=101)
        short = memory('short', self.OK)
        drift = memory('drift', empty, self.OK, self.OK)
        full = memory('full', self.OK, self.OK, empty)
        self.assertEqual(self.read(failed)[1]['unknown'], ['a'])
        report = self.verify(failed, full, targets='memory_library')
        self.assertEqual((report['passed'], report['ignored']), (4, 2))
        for previous, current in [(failed, short), (failed, drift), (short, full)]:
            self.verify(previous, current, targets='memory_library', expected=1)

    def test_complete_subset_replaces_only_its_accounted_failure(self):
        first = self.suite('first', targets='herupdate,unit', out=self.FAIL, code=101, expected=1)
        before = {p: p.read_bytes() for p in first.iterdir()}
        repeat = self.suite('repeat')
        report = self.verify(first, repeat, targets='herupdate,unit')
        self.assertEqual(report['commit'], self.git('rev-parse', 'HEAD'))
        self.assertEqual(report['runs'][0]['targets']['unit']['failures'], ['a'])
        self.assertEqual(report['selected'], {'herupdate': 0, 'unit': 1})
        self.assertEqual((report['passed'], report['ignored'], report['unresolved']), (4, 2, []))
        self.assertEqual(before, {p: p.read_bytes() for p in first.iterdir()})
        self.assertEqual(self.verify(first, targets='unit,herupdate', expected=1)['unresolved'], ['unit'])

    def test_reservation_preserves_existing_evidence_before_launch(self):
        for i, artifact in enumerate(('suite-start.json', 'suite-complete.json', 'results.json', 'unit.stdout.log',
                                      'build.slot.txt', 'unit.build.log.err', 'unit.stale-slot-script.txt',
                                      'scripts-snapshot.stderr.log', 'script-bins')):
            with self.subTest(artifact=artifact):
                ev = self.root / str(i)
                ev.mkdir()
                path = ev / artifact
                path.write_bytes(b'prior')
                self.suite(str(i), expected=2)
                self.assertEqual(list(ev.iterdir()), [path])
                self.assertEqual(path.read_bytes(), b'prior')

    def test_completion_binds_files_and_records_missing_launcher_output(self):
        self.env['FIXTURE_MISSING'] = str(self.root / 'missing/unit.stdout.log')
        ev = self.suite('missing', expected=1)
        finish = self.read(ev, 'suite-complete.json')
        self.assertEqual(finish['suite_exit'], 1)
        self.assertIn('digests', finish)
        self.assertIsNone(finish['digests']['unit.stdout.log'])
        for name in ['suite-start.json', 'results.json', 'build.stdout.log', 'build.stderr.log', 'build.exit.txt']:
            self.assertEqual(finish['digests'][name], hashlib.sha256((ev / name).read_bytes()).hexdigest())

    def test_empty_slot_ticket_is_rejected_before_reservation(self):
        ev = self.root / 'invalid-slot'
        result = self.command(sys.executable, '-I', '-B', str(self.runner),
                              '--evidence', str(ev), '--slot-ticket', '', '--only', 'missing')
        self.assertEqual(result.returncode, 2)
        self.assertIn('--slot-ticket must', result.stderr)
        self.assertFalse(ev.exists())

    def test_status_failure_discards_partial_identity(self):
        # HEAD resolves, but Git cannot read the disposable fixture's index for status.
        (self.wt / '.git/index').write_bytes(b'invalid index')
        self.assertTrue(self.git('rev-parse', 'HEAD'))
        ev = self.suite('invalid-index')
        for file in ['suite-start.json', 'suite-complete.json']:
            self.assertEqual(self.read(ev, file)['source'],
                             dict(worktree=str(self.wt.resolve()), commit=None, clean=None))
        self.verify(ev, expected=1)

    def test_unavailable_git_preserves_diagnostics_but_never_qualifies(self):
        (self.wt / '.git').rename(self.root / 'metadata')
        ev = self.root / 'missing-git'
        self.env['FIXTURE_RESULT'] = json.dumps(dict(code=0, out=self.OK, err=''))
        result = self.command(sys.executable, '-I', '-B', str(self.runner), *self.options,
                              '--evidence', str(ev), '--only', 'unit')
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn('source identity unavailable', result.stderr)
        for file in ['suite-start.json', 'suite-complete.json']:
            self.assertEqual(self.read(ev, file)['source'],
                             dict(worktree=str(self.wt.resolve()), commit=None, clean=None))
        self.verify(ev, expected=1)

    def test_actual_checkout_recorded_before_and_after_the_suite(self):
        head = self.git('rev-parse', 'HEAD')
        self.env['GIT_DIR'] = str(self.root / 'wrong')
        (self.wt / 'untracked').touch()
        ev = self.suite('source', targets='branch_only')
        self.assertTrue((ev / 'suite-start.json').is_file(), 'missing source receipt')
        start = self.read(ev, 'suite-start.json')
        finish = self.read(ev, 'suite-complete.json')
        self.assertEqual(start['source'], dict(worktree=str(self.wt.resolve()), commit=head, clean=False))
        self.assertEqual(finish['source'], dict(start['source'], clean=True))
        self.assertEqual(finish['run_id'], start['run_id'])
        self.assertEqual(start['targets'], ['build', 'branch_only'])
        self.assertEqual(finish['suite_exit'], 0)
        self.assertNotIn('untracked', json.dumps(start))

    def test_only_libtest_stdout_counts_and_child_crashes_remain_unresolved(self):
        for i, (stderr, names) in enumerate([
            (self.OK + '\nerror: test failed, to rerun pass --bin her', ['a']),
            ("  process didn't exit successfully: fixture (signal: 11, SIGSEGV)", ['<exit 101>']),
            ("  process didn't exit successfully: fixture (exit code: 101)", ['a']),
            ("  process didn't exit successfully: fixture (exit status: 101)", ['a']),
            ("  process didn't exit successfully: fixture (exit status: 3)", ['<exit 101>']),
            ("  process didn't exit successfully: fixture (exit code: 3)", ['<exit 101>']),
            ('error: could not compile fixture', ['<exit 101>']),
        ]):
            with self.subTest(i=i):
                ev = self.suite(f'run{i}', out=self.FAIL, code=101, expected=1, err=stderr)
                row = self.read(ev)[1]
                self.assertEqual((row['tests_run'], row['unknown']), (2, names))


class Counts(unittest.TestCase):
    def test_passed_tests_names_only_ok_lines(self):
        self.assertEqual(ci_suite.passed_tests(['test a ... ok', 'test b ... FAILED', 'test c ... ignored']), {'a'})

    def test_tests_run_sums_passed_and_failed_over_every_summary(self):
        lines = ['test result: ok. 2 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s',
                 'test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s']
        self.assertEqual(ci_suite.tests_run(lines), 3)


class FetchBytesTests(unittest.TestCase):
    def test_retries_timeout_http_exception_and_connection_reset_with_capped_backoff(self):
        import http.client
        import urllib.error

        class _OkResp:
            def __init__(self, data):
                self._data = data

            def read(self):
                return self._data

            def __enter__(self):
                return self

            def __exit__(self, *_exc):
                return None

        calls = 0
        sleeps = []

        def flaky(url, timeout=60):
            nonlocal calls
            calls += 1
            if calls == 1:
                raise TimeoutError('timed out')
            if calls == 2:
                raise http.client.IncompleteRead(b'part')
            if calls == 3:
                raise ConnectionResetError('reset')
            if calls == 4:
                raise urllib.error.HTTPError(url, 503, 'unavailable', {}, None)
            if calls == 5:
                raise urllib.error.URLError('transient')
            return _OkResp(b'payload')

        got = ci_suite.fetch_bytes('https://example.invalid/x', opener=flaky, attempts=6, sleep=sleeps.append)
        self.assertEqual(got, b'payload')
        self.assertEqual(sleeps, [1.0, 2.0, 4.0, 8.0, 10.0])

    def test_rejects_bad_attempts_and_reraises_on_exhaustion(self):
        with self.assertRaises(ValueError):
            ci_suite.fetch_bytes('https://example.invalid/x', attempts=0)

        with self.assertRaises(TimeoutError):
            ci_suite.fetch_bytes(
                'https://example.invalid/x',
                opener=lambda url, timeout=60: (_ for _ in ()).throw(TimeoutError('slow')),
                attempts=2,
                sleep=lambda _: None,
            )


if __name__ == '__main__':
    unittest.main()
