#!/usr/bin/env python3
"""Fake-codex tests for scripts/codex-task (sh and ps1).

Receipts: each case runs a launcher against a fake `codex` that writes (or does not write) the report
named by `-o`, and reads the exit receipt. A run that produced no report must never read as a pass:
a missing or empty report gives `no-report`, a usage-limit message in the error log gives `quota`.
The sh cases put the fake first on PATH; the ps1 cases run under pwsh with APPDATA pointing at a
fake package folder that holds the fake as codex.exe. POSIX only: the fake is a shell script.
Run: python -I scripts/tests/test_codex_task.py
"""
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parent.parent.parent
SH = ROOT / 'scripts' / 'codex-task.sh'
PS1 = ROOT / 'scripts' / 'codex-task.ps1'
BASH = shutil.which('bash')
PWSH = shutil.which('pwsh')
POWERSHELL = shutil.which('powershell.exe') or shutil.which('powershell') or PWSH
POSIX = sys.platform != 'win32'
WINDOWS = sys.platform == 'win32'
LIMIT = "ERROR: You've hit your usage limit. Try again later."

FAKE = r'''#!/usr/bin/env bash
# Fake codex: FAKE_MODE chooses what the run leaves behind; FAKE_ARGS names a file that records the call.
if [ -n "${FAKE_ARGS:-}" ]; then
  {
    printf '%s\n' "$@"
    for v in GIT_CONFIG_COUNT GIT_CONFIG_KEY_0 GIT_CONFIG_VALUE_0 HER_GITLEAKS TMPDIR TEMP TMP; do
      echo "$v=${!v:-}"
    done
    echo "PWD=$PWD"
  } > "$FAKE_ARGS"
fi
report=""
workdir=""
adds=()
while [ $# -gt 0 ]; do
  if [ "$1" = "-o" ]; then report=$2; shift; fi
  if [ "$1" = "-C" ]; then workdir=$2; shift; fi
  if [ "$1" = "--add-dir" ]; then adds+=("$2"); shift; fi
  shift
done
cat > /dev/null
# A run that edits FAKE_PATH (default new.txt), commits it and pushes the branch, as the real run does.
edit() { f=${FAKE_PATH:-new.txt}; mkdir -p "$(dirname "$workdir/$f")"; echo changed >> "$workdir/$f"; }
commit() { git -C "$workdir" add -A && git -C "$workdir" commit -q -m "${1:-fake commit}"; }
push() { git -C "$workdir" push -q "$@" origin "$(git -C "$workdir" symbolic-ref --short HEAD)"; }
case "$FAKE_MODE" in
  commit-push) edit; commit; push; printf 'done\n' > "$report" ;;
  commit-push-digits) f=${FAKE_PATH:-new.txt}; echo "id $(seq -s '' 1 9)" >> "$workdir/$f"; commit; push; printf 'done\n' > "$report" ;;
  rename) git -C "$workdir" mv "$FAKE_PATH" "$FAKE_PATH.moved"; commit; push; printf 'done\n' > "$report" ;;
  delete) git -C "$workdir" rm -q "$FAKE_PATH"; commit; push; printf 'done\n' > "$report" ;;
  symlink) rm "$workdir/$FAKE_PATH"; ln -s /etc/hostname "$workdir/$FAKE_PATH"; commit; push; printf 'done\n' > "$report" ;;
  amend-force) git -C "$workdir" commit -q --amend --allow-empty -m amended; push --force; printf 'done\n' > "$report" ;;
  reset-force) git -C "$workdir" reset -q --hard HEAD~1; push --force; printf 'done\n' > "$report" ;;
  push-reset) edit; commit; push; git -C "$workdir" reset -q --hard HEAD~1; printf 'done\n' > "$report" ;;
  common-config) git -C "$workdir" config demo.key value; edit; commit; push; printf 'done\n' > "$report" ;;
  common-hook)
    hooks="$(git -C "$workdir" rev-parse --path-format=absolute --git-common-dir)/hooks"
    mkdir -p "$hooks"; echo x > "$hooks/post-commit"; edit; commit; push; printf 'done\n' > "$report" ;;
  worktree-config)
    git -C "$workdir" config --file "$(git -C "$workdir" rev-parse --absolute-git-dir)/config.worktree" demo.key value
    edit; commit; push; printf 'done\n' > "$report" ;;
  config-entry)
    git -C "$workdir" config --file "$FAKE_CONFIG_FILE" "$FAKE_CONFIG_KEY" "$FAKE_CONFIG_VALUE" || exit 1
    printf 'done\n' > "$report" ;;
  config-fail) git -C "$workdir" config demo.key value; printf 'half\n' > "$report"; exit 3 ;;
  commit-twice) edit; commit 'first'; echo more >> "$workdir/second.txt"; commit 'second'; push; printf 'done\n' > "$report" ;;
  commit-nopush) edit; commit; printf 'done\n' > "$report" ;;
  commit-push-dirty) edit; commit; push; echo stray > "$workdir/stray.txt"; printf 'done\n' > "$report" ;;
  dirty) edit; printf 'done\n' > "$report" ;;
  move-head) edit; commit; git -C "$workdir" checkout -q --detach; printf 'done\n' > "$report" ;;
  change-fail) edit; printf 'half done\n' > "$report"; exit 3 ;;
  change-quota) edit; echo "$FAKE_LIMIT" >&2; exit 1 ;;
  nochange) printf 'nothing to do\n' > "$report" ;;
  plan-dir) mkdir "${adds[0]}/plan.md"; printf 'planned\n' > "$report" ;;
  plan-hardlink) printf '# plan\n' > "${adds[0]}/other"; ln "${adds[0]}/other" "${adds[0]}/plan.md"; printf 'planned\n' > "$report" ;;
  plan) printf '# plan\nstep 1\n' > "${adds[0]}/plan.md"; printf 'planned\n' > "$report" ;;
  plan-fail) printf '# plan\n' > "${adds[0]}/plan.md"; printf 'half\n' > "$report"; exit 3 ;;
  plan-none) printf 'planned nothing\n' > "$report" ;;
  report) printf 'looks fine\nPASS\n' > "$report" ;;
  report-tokens) printf 'looks fine\nPASS\n' > "$report"; printf 'tokens used\n12,345\n' >&2 ;;
  report-fail) printf 'half done\n' > "$report"; exit 3 ;;
  report-limit) printf 'looks fine\n' > "$report"; echo "$FAKE_LIMIT" >&2 ;;
  empty) : > "$report" ;;
  quota) echo "$FAKE_LIMIT" >&2; exit 1 ;;
  quota-empty) : > "$report"; echo "$FAKE_LIMIT" >&2; exit 1 ;;
  crash) echo "boom" >&2; exit 2 ;;
esac
exit 0
'''


def clean_env():
    """This process's environment without any GIT_* variable, so no git call here reaches another repository."""
    return {k: v for k, v in os.environ.items() if not k.startswith('GIT_')}


def install_fake(out, windows):
    """Put the fake codex where the launcher finds it; returns the extra environment."""
    if windows:
        package = out / 'appdata' / 'npm' / 'node_modules' / '@openai' / 'codex' / 'node_modules' / '@openai' / \
            'codex-win32-x64' / 'vendor' / 'x86_64-pc-windows-msvc' / 'bin'
        package.mkdir(parents=True)
        fake = package / 'codex.exe'
        fake.write_text(FAKE, encoding='utf-8')
        fake.chmod(0o755)
        return {'APPDATA': str(out / 'appdata'), 'USERPROFILE': str(out / 'home')}
    bin_dir = out / 'bin'
    bin_dir.mkdir()
    fake = bin_dir / 'codex'
    fake.write_text(FAKE, encoding='utf-8')
    fake.chmod(0o755)
    return {'PATH': f'{bin_dir}{os.pathsep}{os.environ["PATH"]}'}


class Receipts:
    """Shared cases; a subclass supplies launch(mode, out) -> (return code, name, output)."""

    def run_case(self, mode):
        out = Path(tempfile.mkdtemp(prefix='codex-task-test-'))
        self.addCleanup(shutil.rmtree, out, ignore_errors=True)
        rc, name, said = self.launch(mode, out)
        exit_file = out / f'{name}.exit.txt'
        self.assertTrue(exit_file.is_file(), f'no exit receipt written: {said}')
        return rc, exit_file.read_text(encoding='ascii').strip(), out / f'{name}.report.md'

    def test_report_present_passes(self):
        rc, receipt, report = self.run_case('report')
        self.assertEqual((rc, receipt), (0, '0'))
        self.assertIn('PASS', report.read_text())

    def test_empty_report_is_no_report(self):
        rc, receipt, _ = self.run_case('empty')
        self.assertEqual(receipt, 'no-report')
        self.assertNotEqual(rc, 0)

    def test_missing_report_is_no_report(self):
        rc, receipt, _ = self.run_case('crash')
        self.assertEqual(receipt, 'no-report')
        self.assertNotEqual(rc, 0)

    def test_missing_report_with_exit_zero_is_no_report(self):
        rc, receipt, _ = self.run_case('none')
        self.assertEqual(receipt, 'no-report')
        self.assertNotEqual(rc, 0)

    def test_usage_limit_without_report_is_quota(self):
        rc, receipt, _ = self.run_case('quota')
        self.assertEqual(receipt, 'quota')
        self.assertNotEqual(rc, 0)

    def test_usage_limit_with_empty_report_is_quota(self):
        rc, receipt, _ = self.run_case('quota-empty')
        self.assertEqual(receipt, 'quota')
        self.assertNotEqual(rc, 0)

    def test_report_with_usage_limit_text_keeps_the_numeric_code(self):
        rc, receipt, _ = self.run_case('report-limit')
        self.assertEqual((rc, receipt), (0, '0'))

    def test_report_with_failing_exit_keeps_the_numeric_code(self):
        rc, receipt, _ = self.run_case('report-fail')
        self.assertEqual((rc, receipt), (3, '3'))

    def test_defaults_inherit_model_with_high_effort_and_read_only(self):
        out = Path(tempfile.mkdtemp(prefix='codex-task-test-'))
        self.addCleanup(shutil.rmtree, out, ignore_errors=True)
        prompt, work, env = prepare(out, 'report')
        env.update(FAKE_ARGS=str(out / 'args.txt'))
        done = self.launch_sandbox(out, prompt, work, env, None)
        self.assertEqual(done.returncode, 0, done.stderr)
        args = (out / 'args.txt').read_text().splitlines()
        self.assertNotIn('-m', args)
        self.assertNotIn('--model', args)
        self.assertIn('model_reasoning_effort="high"', args)
        self.assertEqual(args[args.index('-s') + 1], 'read-only')
        self.assertNotIn('--dangerously-bypass-approvals-and-sandbox', args)
        self.assertFalse(any('exclude_slash_tmp' in a for a in args))     # workspace-write settings only

    def test_model_and_effort_overrides_are_forwarded_and_recorded(self):
        out = Path(tempfile.mkdtemp(prefix='codex-task-test-'))
        self.addCleanup(shutil.rmtree, out, ignore_errors=True)
        prompt, work, env = prepare(out, 'report')
        script, ledger = install_fake_usage(out)
        env.update(FAKE_ARGS=str(out / 'args.txt'), HER_USAGE_SCRIPT=str(script), FAKE_USAGE_LEDGER=str(ledger))
        done = self.launch_sandbox(out, prompt, work, env, 'read-only', model='test-model', effort='medium')
        self.assertEqual(done.returncode, 0, done.stderr)
        args = (out / 'args.txt').read_text().splitlines()
        self.assertEqual(args[args.index('-m') + 1], 'test-model')
        self.assertIn('model_reasoning_effort="medium"', args)
        row = json.loads(ledger.read_text(encoding='utf-8'))
        self.assertEqual((row['model'], row['effort']), ('test-model', 'medium'))

    def test_workspace_write_excludes_the_shared_temp_roots_and_adds_the_dirs(self):
        out = Path(tempfile.mkdtemp(prefix='codex-task-test-'))
        self.addCleanup(shutil.rmtree, out, ignore_errors=True)
        prompt, work, env = prepare(out, 'report')
        env.update(FAKE_ARGS=str(out / 'args.txt'))
        done = self.launch_sandbox(out, prompt, work, env, 'workspace-write', add=[out / 'a'])
        self.assertEqual(done.returncode, 0, done.stderr)
        args = (out / 'args.txt').read_text().splitlines()
        self.assertEqual(args[args.index('-s') + 1], 'workspace-write')
        for setting in ('sandbox_workspace_write.network_access=true', 'sandbox_workspace_write.exclude_slash_tmp=true',
                        'sandbox_workspace_write.exclude_tmpdir_env_var=true'):
            self.assertIn(setting, args)
        self.assertEqual([args[i + 1] for i, a in enumerate(args) if a == '--add-dir'], [str(out / 'a')])
        self.assertIn('GIT_CONFIG_COUNT=', args)                          # no push-disabling git config

    def test_the_none_sandbox_is_refused(self):
        out = Path(tempfile.mkdtemp(prefix='codex-task-test-'))
        self.addCleanup(shutil.rmtree, out, ignore_errors=True)
        prompt, work, env = prepare(out, 'report')
        env.update(FAKE_ARGS=str(out / 'args.txt'))
        done = self.launch_sandbox(out, prompt, work, env, 'none')
        self.assertNotEqual(done.returncode, 0)
        self.assertFalse((out / 'args.txt').exists(), 'codex ran without a sandbox')

    def test_usage_records_tokens_used_from_err_log(self):
        out = Path(tempfile.mkdtemp(prefix='codex-task-test-'))
        self.addCleanup(shutil.rmtree, out, ignore_errors=True)
        prompt, work, env = prepare(out, 'report-tokens')
        script, ledger = install_fake_usage(out)
        env.update(HER_USAGE_SCRIPT=str(script), FAKE_USAGE_LEDGER=str(ledger))
        done = self.launch_sandbox(out, prompt, work, env, 'read-only')
        self.assertEqual(done.returncode, 0, done.stderr)
        rows = [json.loads(line) for line in ledger.read_text(encoding='utf-8').splitlines() if line.strip()]
        self.assertEqual(len(rows), 1)
        row = rows[0]
        self.assertEqual(row['cmd'], 'record-codex')
        self.assertTrue(row['isolated'])
        self.assertEqual(row['model'], 'configured')
        self.assertEqual(row['effort'], 'high')
        self.assertEqual(row['name'], 'case')
        self.assertEqual(row['outcome'], '0')
        self.assertRegex(row['start'], r'^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}Z$')
        self.assertIsInstance(row['minutes'], float)
        self.assertTrue(row['tokens_readable'])
        self.assertEqual(row['total_tokens'], 12345)

    def test_usage_marks_unreadable_counts_on_no_report(self):
        out = Path(tempfile.mkdtemp(prefix='codex-task-test-'))
        self.addCleanup(shutil.rmtree, out, ignore_errors=True)
        prompt, work, env = prepare(out, 'crash')
        script, ledger = install_fake_usage(out)
        env.update(HER_USAGE_SCRIPT=str(script), FAKE_USAGE_LEDGER=str(ledger))
        done = self.launch_sandbox(out, prompt, work, env, 'read-only')
        self.assertNotEqual(done.returncode, 0)
        rows = [json.loads(line) for line in ledger.read_text(encoding='utf-8').splitlines() if line.strip()]
        self.assertEqual(len(rows), 1)
        self.assertEqual(rows[0]['outcome'], 'no-report')
        self.assertFalse(rows[0]['tokens_readable'])
        self.assertIsNone(rows[0]['total_tokens'])
        self.assertEqual(rows[0]['note'], 'tokens unreadable')

    def test_failing_usage_script_does_not_alter_task_exit_code(self):
        out = Path(tempfile.mkdtemp(prefix='codex-task-test-'))
        self.addCleanup(shutil.rmtree, out, ignore_errors=True)
        prompt, work, env = prepare(out, 'report-tokens')
        script, ledger = install_fake_usage(out)
        called = out / 'called.txt'
        env.update(HER_USAGE_SCRIPT=str(script), FAKE_USAGE_LEDGER=str(ledger),
                   FAKE_USAGE_FAIL='1', FAKE_USAGE_CALLED=str(called))
        done = self.launch_sandbox(out, prompt, work, env, 'read-only')
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertTrue(called.is_file())
        self.assertFalse(ledger.exists())


def install_fake_usage(out):
    """Write a fake HER_USAGE_SCRIPT that records record-codex invocations into FAKE_USAGE_LEDGER."""
    script = out / 'fake_usage.py'
    ledger = out / 'fake-usage.jsonl'
    script.write_text(
        "import argparse, json, os, re, sys\n"
        "ap = argparse.ArgumentParser()\n"
        "ap.add_argument('cmd')\n"
        "ap.add_argument('--model'); ap.add_argument('--effort'); ap.add_argument('--host')\n"
        "ap.add_argument('--name'); ap.add_argument('--outcome'); ap.add_argument('--start')\n"
        "ap.add_argument('--minutes', type=float); ap.add_argument('--err-log'); ap.add_argument('--out-log')\n"
        "ap.add_argument('--ticket'); ap.add_argument('--role'); ap.add_argument('--ledger')\n"
        "a = ap.parse_args()\n"
        "if os.environ.get('FAKE_USAGE_FAIL') == '1':\n"
        "    if os.environ.get('FAKE_USAGE_CALLED'):\n"
        "        open(os.environ['FAKE_USAGE_CALLED'], 'w', encoding='utf-8').write('called\\n')\n"
        "    sys.stderr.write('simulated usage script failure\\n')\n"
        "    sys.exit(9)\n"
        "err = open(a.err_log, encoding='utf-8', errors='replace').read() if a.err_log and os.path.isfile(a.err_log) else ''\n"
        "m = re.findall(r'(?im)^\\s*tokens\\s+used\\s*[:=]?\\s*(?:\\r?\\n[ \\t]*)?([0-9][0-9,]*)\\b', err)\n"
        "readable = bool(m)\n"
        "total = int(m[-1].replace(',', '')) if readable else None\n"
        "row = {\n"
        "    'cmd': a.cmd, 'source': 'codex', 'model': a.model, 'effort': a.effort, 'host': a.host,\n"
        "    'name': a.name, 'outcome': a.outcome, 'start': a.start, 'minutes': a.minutes,\n"
        "    'err_log': a.err_log, 'out_log': a.out_log, 'isolated': bool(sys.flags.isolated),\n"
        "    'total_tokens': total, 'tokens_readable': readable,\n"
        "}\n"
        "if not readable:\n"
        "    row['note'] = 'tokens unreadable'\n"
        "with open(os.environ['FAKE_USAGE_LEDGER'], 'a', encoding='utf-8') as fh:\n"
        "    fh.write(json.dumps(row) + '\\n')\n",
        encoding='utf-8',
    )
    return script, ledger


def prepare(out, mode):
    prompt = out / 'prompt.md'
    prompt.write_text('review\n', encoding='utf-8')
    work = out / 'work'
    work.mkdir()
    env = dict(os.environ, FAKE_MODE=mode, FAKE_LIMIT=LIMIT, HER_USAGE_SCRIPT=str(out / 'absent-usage.py'))
    return prompt, work, env


@unittest.skipUnless(POSIX and BASH, 'needs bash on a POSIX host')
class ShReceipts(Receipts, unittest.TestCase):
    def launch(self, mode, out):
        prompt, work, env = prepare(out, mode)
        env.update(install_fake(out, False))
        done = subprocess.run([BASH, str(SH), 'case', str(work), str(prompt), 'test-model', 'high', 'read-only', '1'],
                              env=env, capture_output=True, text=True, timeout=120)
        return done.returncode, 'case', done.stdout + done.stderr

    def launch_sandbox(self, out, prompt, work, env, sandbox, add=(), model='', effort='high'):
        env.update(install_fake(out, False))
        tail = [] if sandbox is None else [model, effort, sandbox, '5', *map(str, add)]
        return subprocess.run([BASH, str(SH), 'case', str(work), str(prompt), *tail], env=env, capture_output=True,
                              text=True, timeout=120)


def assert_writable_cleanup_refused(test_case, runner):
    """Run writable sandboxes against an outside-root path and assert the cleanup log refuses deletion."""
    for sandbox in ('workspace-write', 'bypass'):
        with test_case.subTest(sandbox=sandbox):
            out = Path(tempfile.mkdtemp(prefix='codex-task-cleanup-refuse-'))
            test_case.addCleanup(shutil.rmtree, out, ignore_errors=True)
            victim = out / 'keep.txt'
            victim.write_text('keep\n', encoding='utf-8')
            log_path = runner(out, victim, sandbox)
            test_case.assertTrue(victim.is_file(), f'{sandbox} run deleted the listed outside file')
            test_case.assertTrue(log_path.is_file(), f'{sandbox} run did not process the cleanup list')
            log_text = log_path.read_text(encoding='utf-8')
            test_case.assertIn('refused', log_text)
            test_case.assertIn(str(victim), log_text)


@unittest.skipUnless(POSIX and PWSH, 'needs pwsh on a POSIX host')
class Ps1Receipts(Receipts, unittest.TestCase):
    def test_read_only_ignores_cleanup_list(self):
        out = Path(tempfile.mkdtemp(prefix='codex-task-test-'))
        self.addCleanup(shutil.rmtree, out, ignore_errors=True)
        prompt, work, env = prepare(out, 'report')
        victim = out / 'keep.txt'
        victim.write_text('keep\n', encoding='utf-8')
        (out / 'case.cleanup.txt').write_text(f'{victim}\n', encoding='utf-8')

        done = self.launch_sandbox(out, prompt, work, env, 'read-only')

        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertTrue(victim.is_file(), 'read-only run deleted the listed file')
        # On POSIX the Windows cleanup roots reject the path, but processing it still writes a log.
        self.assertFalse((out / 'case.cleanup.log').exists(), 'read-only run processed the cleanup list')

    def test_writable_sandboxes_process_cleanup_list(self):
        def run_case(out, victim, sandbox):
            prompt, work, env = prepare(out, 'report')
            (out / 'case.cleanup.txt').write_text(f'{victim}\n', encoding='utf-8')
            done = self.launch_sandbox(out, prompt, work, env, sandbox)
            self.assertEqual(done.returncode, 0, done.stderr)
            return out / 'case.cleanup.log'

        assert_writable_cleanup_refused(self, run_case)

    def launch(self, mode, out):
        prompt, work, env = prepare(out, mode)
        env.update(install_fake(out, True))
        done = subprocess.run([PWSH, '-NoProfile', '-File', str(PS1), '-Name', 'case', '-WorkDir', str(work),
                               '-PromptFile', str(prompt), '-Sandbox', 'read-only', '-TimeoutMinutes', '1'],
                              env=env, capture_output=True, text=True, timeout=120)
        return done.returncode, 'case', done.stdout + done.stderr

    def launch_sandbox(self, out, prompt, work, env, sandbox, add=(), model='', effort='high'):
        env.update(install_fake(out, True))
        cmd = [PWSH, '-NoProfile', '-File', str(PS1), '-Name', 'case', '-WorkDir', str(work), '-PromptFile', str(prompt)]
        if sandbox is not None:
            cmd += ['-Sandbox', sandbox, '-Effort', effort]
        if model:
            cmd += ['-Model', model]
        if add:
            cmd += ['-AddDir', ','.join(map(str, add))]
        return subprocess.run(cmd, env=env, capture_output=True, text=True, timeout=120)


def install_windows_noop_codex(out):
    """Install a minimal native Windows executable as codex.exe so codex-task.ps1 completes and runs Invoke-Cleanup."""
    package = out / 'appdata' / 'npm' / 'node_modules' / '@openai' / 'codex' / 'node_modules' / '@openai' / \
        'codex-win32-x64' / 'vendor' / 'x86_64-pc-windows-msvc' / 'bin'
    package.mkdir(parents=True)
    fake = package / 'codex.exe'
    system_root = Path(os.environ.get('SystemRoot', r'C:\Windows'))
    shutil.copyfile(system_root / 'System32' / 'hostname.exe', fake)
    return {
        'APPDATA': str(out / 'appdata'),
        'USERPROFILE': str(out / 'home'),
    }


def rmdir_reparse(path):
    """Remove an NTFS junction/reparse point directory itself without recursing into its target."""
    if os.path.lexists(path):
        subprocess.run(['cmd', '/c', 'rmdir', str(path)], check=False, capture_output=True)


@unittest.skipUnless(WINDOWS and POWERSHELL, 'needs Windows PowerShell')
class WinPs1CleanupTests(unittest.TestCase):
    def make_junction_fixture(self):
        outside = Path(tempfile.mkdtemp(prefix='codex-cleanup-outside-'))
        self.addCleanup(shutil.rmtree, outside, ignore_errors=True)
        canary = outside / 'canary.txt'
        canary.write_text('keep\n', encoding='utf-8')

        orch_root = Path(r'C:\her-orch')
        had_orch = orch_root.exists()
        orch_root.mkdir(parents=True, exist_ok=True)
        if not had_orch:
            self.addCleanup(lambda: orch_root.rmdir() if orch_root.exists() else None)

        target_dir = Path(tempfile.mkdtemp(prefix='codex-cleanup-junction-test-', dir=str(orch_root)))
        self.addCleanup(shutil.rmtree, target_dir, ignore_errors=True)
        sub = target_dir / 'sub'
        sub.mkdir()
        (target_dir / 'inside.txt').write_text('temp\n', encoding='utf-8')
        (sub / 'plain.txt').write_text('temp2\n', encoding='utf-8')
        junction = sub / 'junc'
        subprocess.run(
            ['cmd', '/c', 'mklink', '/J', str(junction), str(outside)],
            check=True,
            capture_output=True,
            text=True,
        )
        # LIFO: remove the junction itself before rmtree runs on target_dir.
        self.addCleanup(rmdir_reparse, junction)
        return target_dir, sub, junction, canary

    def run_cleanup(self, out, entries, sandbox='workspace-write'):
        prompt, work, env = prepare(out, 'report')
        env.update(install_windows_noop_codex(out))
        (out / 'case.cleanup.txt').write_text('\n'.join(map(str, entries)) + '\n', encoding='utf-8')
        subprocess.run(
            [
                POWERSHELL,
                '-NoProfile',
                '-ExecutionPolicy',
                'Bypass',
                '-File',
                str(PS1),
                '-Name',
                'case',
                '-WorkDir',
                str(work),
                '-PromptFile',
                str(prompt),
                '-Sandbox',
                sandbox,
                '-TimeoutMinutes',
                '1',
            ],
            env=env,
            capture_output=True,
            text=True,
            timeout=120,
        )
        return out / 'case.cleanup.log'

    def test_read_only_skips_cleanup_and_bypass_processes_cleanup_list(self):
        out_ro = Path(tempfile.mkdtemp(prefix='codex-task-win-ro-'))
        self.addCleanup(shutil.rmtree, out_ro, ignore_errors=True)
        victim_ro = out_ro / 'keep.txt'
        victim_ro.write_text('keep\n', encoding='utf-8')
        ro_log = self.run_cleanup(out_ro, [victim_ro], sandbox='read-only')
        self.assertTrue(victim_ro.is_file(), 'read-only run deleted listed file')
        self.assertFalse(ro_log.exists(), 'read-only run processed cleanup list')

        assert_writable_cleanup_refused(self, lambda out, victim, sandbox: self.run_cleanup(out, [victim], sandbox=sandbox))

    def test_workspace_write_cleanup_refuses_descendant_ntfs_junction_and_preserves_outside_canary(self):
        out = Path(tempfile.mkdtemp(prefix='codex-task-win-test-'))
        self.addCleanup(shutil.rmtree, out, ignore_errors=True)
        target_dir, sub, junction, canary = self.make_junction_fixture()

        log_path = self.run_cleanup(out, [target_dir])

        self.assertTrue(canary.is_file(), 'cleanup deleted through NTFS junction into outside directory')
        self.assertEqual(canary.read_text(encoding='utf-8'), 'keep\n')
        self.assertTrue(log_path.is_file(), 'cleanup log was not written')
        log_text = log_path.read_text(encoding='utf-8')
        self.assertIn(f'refused (reparse point): {junction}', log_text)
        self.assertTrue(os.path.lexists(junction), 'junction should not be removed when refused')
        self.assertTrue(sub.exists(), 'ancestor of refused junction should remain')

    def test_workspace_write_cleanup_refuses_listed_junction_and_ancestor_junction(self):
        out = Path(tempfile.mkdtemp(prefix='codex-task-win-test-'))
        self.addCleanup(shutil.rmtree, out, ignore_errors=True)
        _, _, junction, canary = self.make_junction_fixture()
        nested = junction / 'canary.txt'

        log_path = self.run_cleanup(out, [junction, nested])

        self.assertTrue(canary.is_file(), 'cleanup deleted outside canary via listed junction')
        self.assertEqual(canary.read_text(encoding='utf-8'), 'keep\n')
        log_text = log_path.read_text(encoding='utf-8')
        self.assertIn(f'refused (reparse point): {junction}', log_text)
        # Both listed entries (the junction itself and a path underneath it) hit the junction check.
        self.assertGreaterEqual(log_text.count(f'refused (reparse point): {junction}'), 2)

    def test_workspace_write_cleanup_deletes_plain_nested_tree(self):
        out = Path(tempfile.mkdtemp(prefix='codex-task-win-test-'))
        self.addCleanup(shutil.rmtree, out, ignore_errors=True)
        orch_root = Path(r'C:\her-orch')
        had_orch = orch_root.exists()
        orch_root.mkdir(parents=True, exist_ok=True)
        if not had_orch:
            self.addCleanup(lambda: orch_root.rmdir() if orch_root.exists() else None)

        plain_dir = Path(tempfile.mkdtemp(prefix='codex-cleanup-plain-test-', dir=str(orch_root)))
        self.addCleanup(shutil.rmtree, plain_dir, ignore_errors=True)
        nested = plain_dir / 'a' / 'b'
        nested.mkdir(parents=True)
        (plain_dir / 'root.txt').write_text('x\n', encoding='utf-8')
        (nested / 'leaf.txt').write_text('y\n', encoding='utf-8')

        log_path = self.run_cleanup(out, [plain_dir])

        self.assertFalse(plain_dir.exists(), 'plain nested directory should be removed')
        self.assertIn(f'deleted: {plain_dir}', log_path.read_text(encoding='utf-8'))

    def test_workspace_write_cleanup_refuses_non_absolute_entries(self):
        out = Path(tempfile.mkdtemp(prefix='codex-task-win-test-'))
        self.addCleanup(shutil.rmtree, out, ignore_errors=True)
        orch_root = Path(r'C:\her-orch')
        had_orch = orch_root.exists()
        orch_root.mkdir(parents=True, exist_ok=True)
        if not had_orch:
            self.addCleanup(lambda: orch_root.rmdir() if orch_root.exists() else None)

        keep_dir = Path(tempfile.mkdtemp(prefix='codex-cleanup-rel-test-', dir=str(orch_root)))
        self.addCleanup(shutil.rmtree, keep_dir, ignore_errors=True)
        canary = keep_dir / 'keep.txt'
        canary.write_text('keep\n', encoding='utf-8')

        entries = ['relative\\path', '.\\local', 'C:drive-relative.txt', '\\slash-only']
        log_path = self.run_cleanup(out, entries)

        self.assertTrue(canary.is_file())
        log_text = log_path.read_text(encoding='utf-8')
        for entry in entries:
            self.assertIn(f'refused (not an absolute path): {entry}', log_text)

    def test_workspace_write_cleanup_deletes_readonly_non_ascii_tree_and_writes_utf8_no_bom_log(self):
        out = Path(tempfile.mkdtemp(prefix='codex-task-win-test-'))
        self.addCleanup(shutil.rmtree, out, ignore_errors=True)
        orch_root = Path(r'C:\her-orch')
        had_orch = orch_root.exists()
        orch_root.mkdir(parents=True, exist_ok=True)
        if not had_orch:
            self.addCleanup(lambda: orch_root.rmdir() if orch_root.exists() else None)

        base_dir = Path(tempfile.mkdtemp(prefix='codex-cleanup-ro-test-', dir=str(orch_root)))

        def force_rmtree(path):
            if path.exists():
                subprocess.run(['attrib', '-R', '/S', '/D', str(path)], check=False, capture_output=True)
                shutil.rmtree(path, ignore_errors=True)

        self.addCleanup(force_rmtree, base_dir)
        target_dir = base_dir / '中文目录'
        ro_sub = target_dir / '只读子目录'
        ro_sub.mkdir(parents=True)
        ro_file = ro_sub / '只读文件.txt'
        ro_file.write_text('readonly\n', encoding='utf-8')
        subprocess.run(['attrib', '+R', str(ro_file)], check=True, capture_output=True)
        subprocess.run(['attrib', '+R', str(ro_sub)], check=True, capture_output=True)

        log_path = self.run_cleanup(out, [target_dir])

        self.assertFalse(target_dir.exists(), 'read-only non-ASCII tree should be removed')
        raw = log_path.read_bytes()
        self.assertFalse(raw.startswith(b'\xef\xbb\xbf'), 'cleanup log must not have a UTF-8 BOM')
        log_text = raw.decode('utf-8')
        self.assertIn(f'deleted: {target_dir}', log_text)


@unittest.skipUnless(WINDOWS and POWERSHELL, 'needs Windows PowerShell')
class WinPs1UsageTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls._bin_tmp = Path(tempfile.mkdtemp(prefix='codex-win-fake-'))
        cs_path = cls._bin_tmp / 'FakeCodex.cs'
        cls._fake_exe = cls._bin_tmp / 'codex.exe'
        cs_path.write_text(
            'using System;\n'
            'using System.IO;\n'
            'public class FakeCodex {\n'
            '  public static int Main(string[] args) {\n'
            '    string report = "";\n'
            '    for (int i = 0; i + 1 < args.Length; i++) {\n'
            '      if (args[i] == "-o") report = args[i + 1];\n'
            '    }\n'
            '    File.WriteAllLines(Path.Combine(Path.GetDirectoryName(report), "args.txt"), args);\n'
            '    string mode = Environment.GetEnvironmentVariable("FAKE_MODE") ?? "";\n'
            '    if (mode == "report-tokens") {\n'
            '      if (!string.IsNullOrEmpty(report)) File.WriteAllText(report, "looks fine\\nPASS\\n");\n'
            '      Console.Error.WriteLine("tokens used");\n'
            '      Console.Error.WriteLine("12,345");\n'
            '      return 0;\n'
            '    }\n'
            '    if (mode == "quota") {\n'
            '      Console.Error.WriteLine(Environment.GetEnvironmentVariable("FAKE_LIMIT") ?? "");\n'
            '      return 1;\n'
            '    }\n'
            '    if (mode == "crash") {\n'
            '      Console.Error.WriteLine("boom");\n'
            '      return 2;\n'
            '    }\n'
            '    return 0;\n'
            '  }\n'
            '}\n',
            encoding='ascii',
        )
        ps_build = cls._bin_tmp / 'build.ps1'
        ps_build.write_text(
            f'Add-Type -Path "{cs_path}" -OutputType ConsoleApplication -OutputAssembly "{cls._fake_exe}"\n',
            encoding='ascii',
        )
        done = subprocess.run(
            [POWERSHELL, '-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', str(ps_build)],
            capture_output=True, text=True, timeout=60,
        )
        if done.returncode != 0 or not cls._fake_exe.is_file():
            shutil.rmtree(cls._bin_tmp, ignore_errors=True)
            raise RuntimeError(f'failed to build FakeCodex.exe: {done.stderr}')

    @classmethod
    def tearDownClass(cls):
        shutil.rmtree(cls._bin_tmp, ignore_errors=True)

    def run_ps1(self, out, mode, extra_env=(), extra_args=()):
        prompt, work, env = prepare(out, mode)
        pkg = out / 'appdata' / 'npm' / 'node_modules' / '@openai' / 'codex' / 'node_modules' / '@openai' / \
            'codex-win32-x64' / 'vendor' / 'x86_64-pc-windows-msvc' / 'bin'
        pkg.mkdir(parents=True)
        shutil.copyfile(self._fake_exe, pkg / 'codex.exe')
        py_dir = str(Path(sys.executable).parent)
        env['PATH'] = f'{py_dir}{os.pathsep}{env.get("PATH", "")}'
        env['APPDATA'] = str(out / 'appdata')
        env['USERPROFILE'] = str(out / 'home')
        env.update(extra_env)
        return subprocess.run(
            [
                POWERSHELL, '-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', str(PS1),
                '-Name', 'case', '-WorkDir', str(work), '-PromptFile', str(prompt),
                '-Sandbox', 'read-only', '-TimeoutMinutes', '1', *extra_args,
            ],
            env=env, capture_output=True, text=True, timeout=120,
        )

    def test_windows_model_and_effort_overrides(self):
        out = Path(tempfile.mkdtemp(prefix='codex-task-win-usage-'))
        self.addCleanup(shutil.rmtree, out, ignore_errors=True)
        done = self.run_ps1(out, 'report-tokens', extra_args=['-Model', 'test-model', '-Effort', 'medium'])
        self.assertEqual(done.returncode, 0, done.stderr)
        args = (out / 'args.txt').read_text().splitlines()
        self.assertEqual(args[args.index('-m') + 1], 'test-model')
        self.assertIn('model_reasoning_effort="medium"', args)

    def test_windows_usage_records_tokens_used_from_err_log(self):
        out = Path(tempfile.mkdtemp(prefix='codex-task-win-usage-'))
        self.addCleanup(shutil.rmtree, out, ignore_errors=True)
        script, ledger = install_fake_usage(out)
        done = self.run_ps1(out, 'report-tokens', {'HER_USAGE_SCRIPT': str(script), 'FAKE_USAGE_LEDGER': str(ledger)})
        self.assertEqual(done.returncode, 0, done.stderr)
        rows = [json.loads(line) for line in ledger.read_text(encoding='utf-8').splitlines() if line.strip()]
        self.assertEqual(len(rows), 1)
        row = rows[0]
        self.assertEqual(row['cmd'], 'record-codex')
        self.assertTrue(row['isolated'])
        args = (out / 'args.txt').read_text().splitlines()
        self.assertNotIn('-m', args)
        self.assertNotIn('--model', args)
        self.assertEqual(row['host'], 'windows')
        self.assertEqual(row['model'], 'configured')
        self.assertEqual(row['effort'], 'high')
        self.assertEqual(row['name'], 'case')
        self.assertEqual(row['outcome'], '0')
        self.assertRegex(row['start'], r'^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}Z$')
        self.assertIsInstance(row['minutes'], float)
        self.assertTrue(row['tokens_readable'])
        self.assertEqual(row['total_tokens'], 12345)

    def test_windows_usage_marks_unreadable_counts_on_no_report_and_quota(self):
        for mode, expected_outcome in (('crash', 'no-report'), ('quota', 'quota')):
            with self.subTest(mode=mode):
                out = Path(tempfile.mkdtemp(prefix='codex-task-win-usage-'))
                self.addCleanup(shutil.rmtree, out, ignore_errors=True)
                script, ledger = install_fake_usage(out)
                done = self.run_ps1(out, mode, {'HER_USAGE_SCRIPT': str(script), 'FAKE_USAGE_LEDGER': str(ledger)})
                self.assertNotEqual(done.returncode, 0)
                rows = [json.loads(line) for line in ledger.read_text(encoding='utf-8').splitlines() if line.strip()]
                self.assertEqual(len(rows), 1)
                self.assertEqual(rows[0]['outcome'], expected_outcome)
                self.assertFalse(rows[0]['tokens_readable'])
                self.assertIsNone(rows[0]['total_tokens'])
                self.assertEqual(rows[0]['note'], 'tokens unreadable')

    def test_windows_failing_usage_script_preserves_exit_code(self):
        out = Path(tempfile.mkdtemp(prefix='codex-task-win-usage-'))
        self.addCleanup(shutil.rmtree, out, ignore_errors=True)
        script, ledger = install_fake_usage(out)
        called = out / 'called.txt'
        done = self.run_ps1(
            out, 'report-tokens',
            {
                'HER_USAGE_SCRIPT': str(script),
                'FAKE_USAGE_LEDGER': str(ledger),
                'FAKE_USAGE_FAIL': '1',
                'FAKE_USAGE_CALLED': str(called),
            },
        )
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertTrue(called.is_file())
        self.assertFalse(ledger.exists())


if __name__ == '__main__':
    unittest.main()
