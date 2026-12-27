"""Record runs and verify explicit, ordered whole-target reruns from run-tests.py."""
import argparse
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import stat
import subprocess
import sys
import tempfile
import uuid

if __name__ == '__main__':
    sys.path.insert(0, str(Path(__file__).resolve().parent))
import ci_suite  # noqa: E402


BASE_COMMANDS = {
    'build': 'build --locked --features parity-clock --bins',
    'unit': 'test --locked --features parity-clock --bin her -- --test-threads=1',
    'herupdate': 'test --locked --features parity-clock --bin herupdate -- --test-threads=1',
    'control_stop': 'test --locked --features parity-clock --example control_stop -- --test-threads=1',
    'memory_library': 'test --locked --lib --bins -- --test-threads=1',
    'voice_helper': 'test --locked --all-targets -- --test-threads=1',
}


def commands(names):
    names = set(names)
    plan = [(name, cmd) for name, cmd in BASE_COMMANDS.items() if name in names]
    for name in sorted(names - BASE_COMMANDS.keys(), key=os.path.normcase):
        # Cargo skips release_install unless the signed fake feed is enabled.
        features = 'parity-clock,release-test-keys' if name == 'release_install' else 'parity-clock'
        plan.append((name, f'test --locked --features {features} --test {name} -- --test-threads=1'))
    return plan


def crate(name):
    return {'memory_library': 'her-memory', 'voice_helper': 'her-voice'}.get(name, 'her')


def invocation(start, name, command):
    if start['slot_ticket'] is None:
        return ['cargo', *command.split()]
    root = start['source']['worktree']
    if start['explicit_worktree'] or crate(name) != 'her':
        subcommand, rest = command.split(' ', 1)
        manifest = Path(root) / crate(name) / 'Cargo.toml'
        command = f'{subcommand} --manifest-path "{manifest}" {rest}'
    return ['powershell.exe', '-NoProfile', '-File', start['slot_script'], '-Ticket', start['slot_ticket'],
            '-WorkTree', root, '-EvidenceDir', start['evidence'], '-RunName', name, '-Cargo', command]


def source(root):
    env = {k: v for k, v in os.environ.items() if not k.upper().startswith('GIT_')}

    def git(*args):
        return subprocess.run(
            ['git', '--no-optional-locks', *args], cwd=root, env=env, check=True, timeout=30,
            stdin=subprocess.DEVNULL, capture_output=True,
            creationflags=subprocess.CREATE_NO_WINDOW if os.name == 'nt' else 0,
        ).stdout

    state = dict(worktree=str(root), commit=None, clean=None)
    try:
        top = git('rev-parse', '--show-toplevel').decode().rstrip('\r\n')
        if Path(top).resolve() != root:
            raise ValueError('worktree mismatch')
        commit = git('rev-parse', '--verify', 'HEAD^{commit}').decode().strip()
        if not re.fullmatch('[0-9a-f]{40}', commit):
            raise ValueError('invalid commit')
        state['commit'] = commit
        state['clean'] = not git('status', '--porcelain', '--untracked-files=all')
    except (OSError, ValueError, subprocess.SubprocessError):
        print('source identity unavailable, suite is diagnostic only', file=sys.stderr)
    return state


def host():
    return f'{sys.platform}/{platform.machine()}'


def now():
    return datetime.now(timezone.utc).isoformat(timespec='microseconds')


LOG_SUFFIXES = ('stdout.log', 'stderr.log', 'exit.txt')
SLOT_SUFFIXES = ('build.log', 'build.log.err', 'slot.txt', 'timeout.txt', 'disk.txt', 'prune.txt',
                 'stale-slot-script.txt')


def is_link(path):
    info = path.lstat()
    return stat.S_ISLNK(info.st_mode) or bool(
        getattr(info, 'st_file_attributes', 0) & stat.FILE_ATTRIBUTE_REPARSE_POINT)


def start(ev, root, targets, args):
    reserved = {'suite-start.json', 'suite-complete.json', 'results.json',
                'scripts-snapshot.stderr.log', 'script-bins'}
    reserved.update(f'{name}.{suffix}' for name in targets for suffix in LOG_SUFFIXES + SLOT_SUFFIXES)
    if any(os.path.lexists(ev / filename) for filename in reserved):
        raise FileExistsError
    record = dict(run_id=uuid.uuid4().hex, started_at=now(), source=source(root),
                  evidence=str(ev), host=host(), targets=targets, filter=args.filter, shard=args.shard,
                  known_red=args.known_red is not None, slot_ticket=args.slot_ticket,
                  slot_script=str(args.slot_script) if args.slot_script else None,
                  explicit_worktree=args.slot_worktree is not None)
    with (ev / 'suite-start.json').open('x', encoding='utf-8') as f:
        json.dump(record, f, indent=2)
    return record


def write_json(path, value):
    with tempfile.NamedTemporaryFile('w', encoding='utf-8', dir=path.parent, delete=False) as tmp:
        json.dump(value, tmp, indent=2)
        tmp.write('\n')
    os.replace(tmp.name, path)


def digest(path):
    try:
        with path.open('rb') as f:
            return hashlib.file_digest(f, 'sha256').hexdigest()
    except FileNotFoundError:
        return None


def complete(ev, root, record, code):
    files = ['suite-start.json', 'results.json']
    files.extend(f'{target}.{suffix}' for target in record['targets'] for suffix in LOG_SUFFIXES)
    write_json(ev / 'suite-complete.json', dict(
        run_id=record['run_id'], source=source(root), completed_at=now(),
        digests={name: digest(ev / name) for name in files}, suite_exit=code))


def require(condition):
    if not condition:
        raise ValueError('invalid suite evidence')


def timestamp(text):
    value = datetime.fromisoformat(text)
    require(value.tzinfo == timezone.utc and value.isoformat(timespec='microseconds') == text)
    return value


def identity(record):
    require(record['clean'] is True and re.fullmatch('[0-9a-f]{40}', record['commit']))
    root = Path(record['worktree'])
    require(root.is_absolute())
    return root, record['commit']


def provenance(ev, start, finish):
    require(start['host'] == host() and Path(start['evidence']) == ev)
    require(start['filter'] is None and start['shard'] is None and start['known_red'] is False)
    require(type(start['explicit_worktree']) is bool)
    require(re.fullmatch('[0-9a-f]{32}', start['run_id']) and finish['run_id'] == start['run_id'])
    require(type(finish['suite_exit']) is int)
    root, commit = identity(start['source'])
    require((root, commit) == identity(finish['source']))
    ticket = start['slot_ticket']
    script = start['slot_script']
    if ticket is None:
        require(script is None and not start['explicit_worktree'])
    else:
        require(os.name == 'nt' and isinstance(ticket, str) and ticket.strip() and Path(script).is_absolute())
        script = Path(script)
    return root, commit, ticket, script, start['explicit_worktree']


def strict_json(raw):
    def unique(pairs):
        result = dict(pairs)
        require(len(result) == len(pairs))
        return result

    def invalid_number(_):
        raise ValueError('nonfinite number')

    return json.loads(raw, object_pairs_hook=unique, parse_constant=invalid_number, parse_float=invalid_number)


def read_run(ev, expected):
    def read_file(name):
        path = ev / name
        require(not is_link(path) and path.is_file())
        return path.read_bytes()

    finish = strict_json(read_file('suite-complete.json'))

    def read(name):
        raw = read_file(name)
        require(hashlib.sha256(raw).hexdigest() == finish['digests'][name])
        return raw

    start = strict_json(read('suite-start.json'))
    source_key = provenance(ev, start, finish)
    rows = strict_json(read('results.json'))
    names = start['targets']
    require(isinstance(names, list) and set(names) <= expected | {'build'} and 'build' in names)
    plan = commands(names)
    require(names == [name for name, _ in plan] and isinstance(rows, list) and len(rows) == len(plan))
    targets = {}
    for row, (name, command) in zip(rows, plan):
        require(row['target'] == name and row['command'] == command and row['known'] == [])
        require(row['invocation'] == invocation(start, name, command))
        require(not any(os.path.lexists(ev / f'{name}.{kind}.txt') for kind in ('timeout', 'disk')))
        code = row['exit']
        require(type(code) is int and type(row['tests_run']) is int)
        require(read(f'{name}.exit.txt').strip() == str(code).encode())
        stdout = read(f'{name}.stdout.log').decode('utf-8', errors='replace').splitlines()
        stderr = read(f'{name}.stderr.log').decode('utf-8', errors='replace').splitlines()
        if name == 'build':
            require(code == 0 and row['tests_run'] == 0 and row['unknown'] == [])
            continue
        reports = ci_suite.rust_report(name, stdout, stderr)
        require(reports and reports[-1].failures == row['unknown'])
        require(code == (ci_suite.TEST_FAILURE_EXIT if reports[-1].failed else 0))
        coverage = [(r.passed + r.failed, r.ignored, r.measured) for r in reports]
        require(row['tests_run'] == sum(c[0] for c in coverage) > 0 and not any(r.filtered for r in reports))
        targets[name] = dict(passed=sum(r.passed for r in reports), ignored=sum(r.ignored for r in reports),
                             failures=reports[-1].failures, coverage=coverage)
    return start, finish, targets, source_key


def aggregate(expected, directories):
    require(expected and len(set(map(os.path.normcase, expected))) == len(expected))
    require(all(re.fullmatch('[A-Za-z_][A-Za-z0-9_]*', name) for name in expected))
    expected = set(expected)
    require(expected.isdisjoint({'build', 'scripts'}))
    runs = []
    selected = {}
    seen_dirs = set()
    seen_ids = set()
    for i, folder in enumerate(directories):
        require(not is_link(folder))
        ev = folder.resolve(strict=True)
        require(ev not in seen_dirs)
        seen_dirs.add(ev)
        start, finish, targets, current_source = read_run(ev, expected)
        require(start['run_id'] not in seen_ids)
        seen_ids.add(start['run_id'])
        begin = timestamp(start['started_at'])
        if not i:
            source_key = current_source
            require(expected == targets.keys())
        else:
            require(source_key == current_source and end <= begin)
        end = timestamp(finish['completed_at'])
        require(begin <= end and targets and targets.keys() <= expected)
        require(finish['suite_exit'] == int(any(row['failures'] for row in targets.values())))
        runs.append(dict(run_id=start['run_id'], suite_exit=finish['suite_exit'], targets=targets))
        selected.update(dict.fromkeys(targets, i))
    accepted = {name: runs[i]['targets'][name] for name, i in selected.items()}
    for run in runs:
        for name, row in run['targets'].items():
            # Every successful selection must cover all previous harnesses.
            # Cargo may have stopped at a failed binary in an earlier attempt.
            if not accepted[name]['failures']:
                full = accepted[name]['coverage']
                prior = row['coverage']
                require(prior == (full[:len(prior)] if row['failures'] else full))
    return dict(commit=source_key[1], runs=runs, selected=selected,
                passed=sum(row['passed'] for row in accepted.values()),
                ignored=sum(row['ignored'] for row in accepted.values()),
                unresolved=[name for name, row in accepted.items() if row['failures']])


def main():
    parser = argparse.ArgumentParser(description='Verify complete local Rust target reruns in order.')
    parser.add_argument('--only', required=True, help='expected comma-separated Rust targets')
    parser.add_argument('directories', nargs='+', type=Path)
    args = parser.parse_args()
    try:
        verdict = aggregate(args.only.split(','), args.directories)
    except (OSError, ValueError, KeyError, TypeError, RecursionError):
        print(json.dumps(dict(error='invalid suite evidence')))
        return 1
    print(json.dumps(verdict, indent=2))
    return int(bool(verdict['unresolved']))


if __name__ == '__main__':
    sys.exit(main())
