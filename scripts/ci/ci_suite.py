"""Helpers for scripts/ci/run-tests.py: the known-red list, libtest log counts and the shard split.

Known-red list (scripts/ci/known-red.txt), one entry per line, whitespace-separated:
    <os> <target> <test> #<ticket>
os: linux | windows | any. target: a run-tests.py target name (unit, herupdate, memory_library or an her/tests stem). test: the
libtest name exactly as printed in `test <name> ... FAILED`; there are no wildcards, so a crash, compile
error, timeout or count mismatch is never known. ticket: the open issue that tracks the failure. Blank
lines and lines starting with '#' are ignored; any other malformed line is an error.
"""
import http.client
import ntpath
import os
from pathlib import PurePosixPath
import re
import tarfile
import time
import urllib.error
import urllib.request

RETRYABLE_HTTP_CODES = frozenset({408, 429, 500, 502, 503, 504, 618})
DEFAULT_REPO = 'bubbleofmoon/H.E.R.'
DEFAULT_FETCH_TIMEOUT = 60.0
DEFAULT_FETCH_ATTEMPTS = 3


def windows_slot_environment(source):
    """Build the PowerShell 5.1 environment for a Windows cargo-slot child."""
    child = dict(source)
    for key in list(child):
        if key.upper().startswith('GIT_CONFIG_'):
            child.pop(key)
    for key in list(child):
        if key.upper() == 'PSMODULEPATH':
            child.pop(key)
    def value(name):
        return next((item for key, item in source.items() if key.upper() == name.upper()), None)

    profile = value('USERPROFILE') or os.path.expanduser('~')
    program_files = value('ProgramFiles') or r'C:\Program Files'
    system_root = value('SystemRoot') or r'C:\Windows'
    child['PSModulePath'] = ';'.join([
        ntpath.join(profile, 'Documents', 'WindowsPowerShell', 'Modules'),
        ntpath.join(program_files, 'WindowsPowerShell', 'Modules'),
        ntpath.join(system_root, 'System32', 'WindowsPowerShell', 'v1.0', 'Modules'),
    ])
    return child


def run_tests_environment(source, *, evidence, repo, actual_username=None):
    """Apply runner isolation first, then derive the isolated Windows slot child."""
    env = dict(source)
    if actual_username is not None:
        env['USERNAME'] = actual_username
    env.setdefault('CARGO_TARGET_DIR', str(repo.parent / 'her-ci-target'))
    env.setdefault('HER_INSTALL_ROOT', str(evidence / 'unused-install-root'))
    env.setdefault('HER_TASK_SCHEDULER_FILE', str(evidence / 'task-scheduler.xml'))
    env['HER_TEST_BLOCK_PUBLIC_HOSTS'] = '1'
    slot_env = windows_slot_environment(env) if actual_username is not None else env
    return env, slot_env


def fetch_bytes(
    url,
    *,
    opener=urllib.request.urlopen,
    timeout=DEFAULT_FETCH_TIMEOUT,
    attempts=DEFAULT_FETCH_ATTEMPTS,
    sleep=time.sleep,
):
    """Fetch URL payload bytes with bounded retry/backoff on transient network or HTTP errors."""
    if attempts < 1:
        raise ValueError("attempts must be >= 1")
    for attempt in range(1, attempts + 1):
        try:
            with opener(url, timeout=timeout) as response:
                return response.read()
        except urllib.error.HTTPError as exc:
            # HTTPError subclasses URLError; check status codes first so 4xx fails fast.
            if exc.code not in RETRYABLE_HTTP_CODES or attempt >= attempts:
                raise
        except (urllib.error.URLError, TimeoutError, http.client.HTTPException, ConnectionResetError):
            if attempt >= attempts:
                raise
        sleep(min(2.0 ** (attempt - 1), 10.0))
    raise AssertionError("unreachable")


def extract_tar_binary(archive_path, dest_dir, executable):
    """Safely extract `executable` from a `.tar.gz` archive into `dest_dir`."""
    with tarfile.open(archive_path, "r:gz") as archive:
        for member in archive.getmembers():
            member_path = PurePosixPath(member.name)
            if member_path.is_absolute() or ".." in member_path.parts:
                raise ValueError(f"Unsafe archive member: {member.name}")
            if member.isfile() and member_path.name == executable:
                extracted = archive.extractfile(member)
                if extracted is None:
                    continue
                target = dest_dir / executable
                target.write_bytes(extracted.read())
                target.chmod(0o755)
                return target
    raise FileNotFoundError(f"{executable} binary not found in {archive_path}")

OS_NAMES = ('linux', 'windows', 'any')
TEST_FAILURE_EXIT = 101  # cargo test's exit code when tests failed; anything else is a crash or a harness failure
FAILED_TEST = re.compile(r'^test (\S+) \.\.\. FAILED$')
PASSED_TEST = re.compile(r'^test (\S+) \.\.\. ok$')
FAILED_SUMMARY = re.compile(r'^test result: FAILED\. \d+ passed; (\d+) failed;')
ANY_SUMMARY = re.compile(r'^test result: \w+\. (\d+) passed; (\d+) failed;')
# Minutes per target on the hosted Windows runner; unlisted targets weigh DEFAULT_WEIGHT.
WEIGHTS = {'session_turn_recovery_e2e': 17, 'unit': 18, 'chat_mode_e2e': 12, 'supervisor_dependencies': 9,
           'release_install': 7, 'console_runtime_routes': 5, 'dependency_recovery_e2e': 4, 'harness_e2e': 4,
           'health_check': 3, 'crisis_rule_e2e': 2.5, 'mcp_core_e2e': 2, 'inbound_durable_e2e': 2, 'scripts': 2,
           'persona_suggestions_e2e': 2.0, 'voice_e2e': 2.0, 'aux_mcp_e2e': 2.0,
           'dependency_versions': 1.5, 'persona_prompt_e2e': 1.5, 'companion_faithfulness_e2e': 1.5,
           'memory_migration_e2e': 1.5, 'memory_digest_e2e': 1.5, 'install_root': 1.5,
           'lifecycle_cli': 1.5, 'scheduled_task': 1.5, 'backup_restore_cli': 1.5,
           'playbook_proposals_e2e': 1.5, 'offline_eval_cli_e2e': 1.5, 'hand_skills_e2e': 1.5,
           'voice_helper': 1.0}
DEFAULT_WEIGHT = 0.5


class ListError(ValueError):
    pass


def parse_known_red(text):
    entries = []
    for number, raw in enumerate(text.splitlines(), 1):
        line = raw.strip()
        if not line or line.startswith('#'):
            continue
        fields = line.split()
        if len(fields) != 4:
            raise ListError(f'line {number}: expected <os> <target> <test> #<ticket>')
        os_name, target, test, ticket = fields
        if os_name not in OS_NAMES:
            raise ListError(f'line {number}: os must be linux, windows or any')
        if not re.fullmatch(r'[A-Za-z0-9_][A-Za-z0-9_:.-]*', test):
            raise ListError(f'line {number}: test must be one libtest name (no wildcards)')
        if not re.fullmatch(r'#[1-9][0-9]*', ticket):
            raise ListError(f'line {number}: ticket must be #<number>')
        entries.append({'os': os_name, 'target': target, 'test': test, 'ticket': ticket})
    return entries


def for_os(entries, os_name):
    return [entry for entry in entries if entry['os'] in (os_name, 'any')]


def failed_tests(lines):
    """Names of the failing tests in a libtest log, or None when the log does not account for
    the failure: no single FAILED summary, or its count differs from the named failures."""
    names = [m.group(1) for m in map(FAILED_TEST.match, lines) if m]
    counts = [int(m.group(1)) for m in map(FAILED_SUMMARY.match, lines) if m]
    if not names or len(counts) != 1 or counts[0] != len(names):
        return None
    return names


def passed_tests(lines):
    return {m.group(1) for m in map(PASSED_TEST.match, lines) if m}


def tests_run(lines):
    """Tests that ran (passed plus failed) across every libtest summary in the log."""
    return sum(int(m.group(1)) + int(m.group(2)) for m in map(ANY_SUMMARY.match, lines) if m)


def classify(target, exit_code, failed, entries):
    """(known, unknown) for one target. known: [(test, entry)]; unknown: test names, or
    ['<exit N>'] when the failure is not a plain test failure (compile error, crash, timeout)."""
    if not exit_code:
        return [], []
    if failed is None or exit_code != TEST_FAILURE_EXIT:
        return [], [f'<exit {exit_code}>']
    listed = {entry['test']: entry for entry in entries if entry['target'] == target}
    return [(t, listed[t]) for t in failed if t in listed], [t for t in failed if t not in listed]


def parse_shard(spec):
    match = re.fullmatch(r'([1-9][0-9]*)/([1-9][0-9]*)', spec or '')
    if not match or int(match.group(1)) > int(match.group(2)):
        raise ValueError('--shard must be K/N with 1 <= K <= N')
    return int(match.group(1)), int(match.group(2))


def shard(items, index, count, key=lambda item: item):
    """Items of part `index` (1-based) of `count`, split greedily heaviest first; input order kept."""
    # The serial unit suite can occupy over forty minutes on a hosted
    # Windows runner. Quick batches have their own budget and use WEIGHTS.
    def weight(position):
        target = key(items[position])
        if target == 'unit' and os.name == 'nt':
            return 42
        return WEIGHTS.get(target, DEFAULT_WEIGHT)

    loads = [0.0] * count
    owner = {}
    for position in sorted(range(len(items)), key=lambda p: (-weight(p), key(items[p]))):
        slot = min(range(count), key=lambda s: (loads[s], s))
        loads[slot] += weight(position)
        owner[position] = slot
    return [item for position, item in enumerate(items) if owner[position] == index - 1]


def shard_commands(commands, index, count, *, filtered):
    """Keep the build on every runner and give the Windows launchers room on shard one."""
    build, *targets = commands
    selected = [build]
    if os.name == 'nt' and count == 5 and not filtered:
        # Complementary libtest filters keep both runs serial and reported as unit.
        # An explicit --filter would be ORed with the positive filters, so never combine them.
        parts = ('console::', 'harness::')
        unit = next(cmd for name, cmd in targets if name == 'unit')
        if index == 1:
            exclude = ' '.join(f'--skip {part}' for part in parts)
            return [build, ('unit', f'{unit} {exclude}')]
        if index == 2:
            selected.append(('unit', ' '.join((unit, *parts))))
        targets = [c for c in targets if c[0] != 'unit']
        index -= 1
        count -= 1
    return selected + shard(targets, index, count, key=lambda c: c[0])
