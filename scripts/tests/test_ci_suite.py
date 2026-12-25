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
import importlib.util
import json
import os
from pathlib import Path
import re
import runpy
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
        def plan(*args):
            with (tempfile.TemporaryDirectory() as tmp,
                  patch('sys.argv', [str(RUN_TESTS), '--evidence', tmp, *args]),
                  patch('sys.path', sys.path.copy()), patch('sys.stdout'), patch('sys.stderr'),
                  patch.dict(os.environ, GITHUB_STEP_SUMMARY=''), patch('sys.platform', 'win32'),
                  patch.object(ci_suite, 'os') as host,
                  patch('subprocess.check_output', return_value='fixture'),
                  patch('subprocess.run', return_value=subprocess.CompletedProcess([], 0)) as cargo,
                  self.assertRaises(SystemExit) as done):
                host.name = 'nt'
                runpy.run_path(str(RUN_TESTS), run_name='__main__')
            self.assertEqual(done.exception.code, 0)
            return [call.args[0] for call in cargo.call_args_list]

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
        return subprocess.run([sys.executable, '-I', str(RUN_TESTS), '--evidence', str(self.tmp / 'ev'), *extra, *args],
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
