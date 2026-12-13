#!/usr/bin/env python3
"""Reset only the selected stopped runtime's live conversation generations."""
import hashlib
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import sys

import fixture_paths as tempfile


exe = str(Path(sys.argv[1]).resolve())
with tempfile.TemporaryDirectory(prefix='ticket27-session-reset-') as tmp:
    root = Path(tmp)
    for name in ('config', 'data', 'resources'):
        (root / name).mkdir()
    (root / 'config/config.json').write_text('{"consoleToken":"fixture-token"}')
    (root / 'dependencies.json').write_text('{"model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}')
    state = root / 'data/social-v2.json'
    history = root / 'data/sessions.json'
    original = {'conversations': {
        'group:1': {'agentToken': 'current', 'bootstrapSent': True, 'recentMessages': [{'seq': 4}]},
        'private:2': {'agentToken': 'waiting', 'extra': {'kept': True}},
    }}
    state.write_text(json.dumps(original))

    def run(*args):
        return subprocess.run(
            [exe, 'lifecycle', *args, '--runtime-root', str(root)],
            text=True, capture_output=True, timeout=20,
            **({'creationflags': subprocess.CREATE_NO_WINDOW} if os.name == 'nt' else {}),
        )

    def reset(previous):
        result = run('reset-sessions', '--confirm')
        assert result.returncode == 0, (result.returncode, result.stdout, result.stderr)
        assert json.loads(result.stdout)['reset'] == 2
        current = json.loads(state.read_text())['conversations']
        for key, conv in previous.items():
            assert current[key]['agentToken'] and current[key]['agentToken'] != conv['agentToken']
        assert current['group:1']['bootstrapSent'] is False
        assert current['group:1']['recentMessages'] == [{'seq': 4}]
        assert current['private:2']['extra'] == {'kept': True}
        return current

    assert run('reset-sessions', '--confirm').returncode != 0
    assert run('set', 'stopped', '--confirm').returncode == 0
    assert run('reset-sessions').returncode != 0
    assert json.loads(state.read_text()) == original

    # Even pre-session credentials need revocation. Its reset fence initializes conversations.db.
    first = reset(original['conversations'])
    assert not history.exists()
    database = root / 'data/conversations.db'
    assert database.exists()
    generation = hashlib.sha256(first['group:1']['agentToken'].encode()).hexdigest()[:16]
    with sqlite3.connect(database) as conn:
        conn.execute('INSERT INTO sessions VALUES (?, ?, ?)', ('active', 'group:1', generation))
    conn.close()
    history.write_bytes(b'{unreadable')
    second = reset(first)
    assert history.read_bytes() == b'{unreadable'
    assert not (root / 'data/locks/sessions.lock').exists()
    with sqlite3.connect(database) as conn:
        assert conn.execute('SELECT id FROM sessions').fetchall() == [('active',)]
    conn.close()
    audit = (root / 'data/lifecycle/audit.jsonl').read_text()
    assert 'sessions-reset' in audit and 'applied' in audit
    assert all(conv['agentToken'] not in audit for conv in second.values())
    state.write_bytes(b'{broken')
    assert run('reset-sessions', '--confirm').returncode != 0
    assert state.read_bytes() == b'{broken'
    print('guarded reset revokes live credentials, keeps metadata and history, and refuses damaged social state')
