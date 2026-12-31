import fs from 'node:fs'
import path from 'node:path'
import { isDeepStrictEqual as equal } from 'node:util'
import {
  atomic, check, digest, failure, featureProof, hash, parse, read, required, same, source, stat, tool, windows
} from './safety.mjs'
import { config, desired, execute, inspect, run, runtime } from './runtime.mjs'

function scheduler(s, actions) {
  const cli = (...args) => parse(run(s, 'cli', args, 0, actions, args.join(' ')).stdout)
  const task = cli('install')
  const xml = fs.readFileSync(s.scheduler, 'utf8')
  check(task.task === 'HER' && task.userId && same(task.command, path.join(s.installRoot, 'current/her.exe'))
    && same(task.workingDirectory, path.join(s.installRoot, 'current'))
    && task.arguments === 'supervise --runtime-root "' + path.join(s.installRoot, 'runtime') + '" --install-root "' + s.installRoot + '"',
  'Unexpected task action')
  const escape = text => text.replaceAll('&', '&amp;').replaceAll('<', '&lt;').replaceAll('>', '&gt;')
    .replaceAll('"', '&quot;').replaceAll("'", '&apos;')
  const user = escape(task.userId)
  const triggerXml = /<LogonTrigger>([\s\S]*?)<\/LogonTrigger>/.exec(xml)?.[1] ?? ''
  const principalXml = /<Principal id="Installer">([\s\S]*?)<\/Principal>/.exec(xml)?.[1] ?? ''
  const settingsXml = /<Settings>([\s\S]*?)<\/Settings>/.exec(xml)?.[1] ?? ''
  const execXml = /<Exec>([\s\S]*?)<\/Exec>/.exec(xml)?.[1] ?? ''
  check(triggerXml.includes('<Enabled>true</Enabled>') && triggerXml.includes('<UserId>' + user + '</UserId>'),
    'Missing or invalid LogonTrigger XML')
  check(principalXml.includes('<UserId>' + user + '</UserId>') &&
    principalXml.includes('<LogonType>InteractiveToken</LogonType>') &&
    principalXml.includes('<RunLevel>HighestAvailable</RunLevel>'),
  'Missing or invalid Principal XML')
  check(settingsXml.includes('<MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>') &&
    settingsXml.includes('<Enabled>true</Enabled>') &&
    settingsXml.includes('<Hidden>true</Hidden>') &&
    settingsXml.includes('<RestartOnFailure><Interval>PT1M</Interval><Count>3</Count></RestartOnFailure>'),
  'Missing or invalid Settings XML')
  for (const [field, value] of Object.entries({ Command: task.command, Arguments: task.arguments,
    WorkingDirectory: task.workingDirectory })) {
    check(execXml.includes('<' + field + '>' + escape(value) + '</' + field + '>'), 'Unexpected task XML: ' + field)
  }
  const readback = cli('scheduled-task', 'read')
  check(readback.task === 'HER' && readback.xml === xml && cli('scheduled-task', 'compare').matches === true,
    'Task readback or comparison mismatch')
  const drift = xml.replace('<Hidden>true</Hidden>', '<Hidden>false</Hidden>')
  atomic(s.scheduler, drift)
  const mismatch = parse(run(s, 'cli', ['scheduled-task', 'compare'], 3, actions, 'scheduled-task compare after drift').stdout)
  check(mismatch.matches === false && mismatch.reason?.startsWith('definition differs at ')
    && fs.readFileSync(s.scheduler, 'utf8') === drift, 'Drift detection failed or rewrote XML')
  for (let i = 0; i < 2; i++) {
    const removed = cli('scheduled-task', 'remove')
    check(removed.task === 'HER' && removed.removed === true && !stat(s.scheduler), 'Task removal failed')
  }
  return { xmlSha256: hash(xml), changedHiddenRejected: true, removedTwice: true }
}

function supervisor(s, actions) {
  const file = desired(s)
  const call = (args, code = 0) => run(s, 'cli', [...args, '--runtime-root', s.runtimeRoot], code, actions, args.join(' '))
  function status(state) {
    const value = parse(call(['lifecycle', 'status']).stdout)
    const disk = read(file)
    check(value.desired.state === state && disk.state === state && equal(value.desired.record, disk)
      && ['supervisor', 'console', 'live'].every(role => value.owners[role].state === 'free'),
    'Desired state or owner mismatch')
    return disk.revision
  }
  const start = status('stopped')
  const published = parse(call(['lifecycle', 'set', 'running', '--expected-revision', String(start)]).stdout)
  check(published.ok === true && equal(published.record, read(file)) && status('running') === start + 1,
    'Running revision was not published')
  const unchanged = digest(file)
  const stale = call(['lifecycle', 'set', 'maintenance', '--confirm', '--expected-revision', String(start)], 3)
  check(stale.stderr.includes('desired state revision changed') && digest(file) === unchanged, 'Stale revision accepted')
  check(call(['stop'], 2).stderr.includes('usage:') && digest(file) === unchanged, 'Unconfirmed stop changed state')
  const original = fs.readFileSync(config(s), 'utf8')
  try {
    atomic(config(s), '{')
    const health = parse(call(['lifecycle', 'assert-running', '--wait', '0s'], 1).stdout)
    check(health.ok === false && ['desired', 'supervisor', 'console', 'snowluma'].every(name =>
      health.parts[name].verdict === 'fail' && health.parts[name].reason === 'runtime config is invalid'),
    'Expected a broken-config health refusal')
    check(status('running') === start + 1 && digest(file) === unchanged, 'Broken configuration changed desired state')
    const stopped = parse(call(['stop', '--confirm']).stdout)
    check(stopped.ok === true && equal(stopped.record, read(file)) && status('stopped') === start + 2,
      'Confirmed stop with broken config failed')
  } finally { atomic(config(s), original) }
  const audit = fs.readFileSync(runtime(s, 'data/lifecycle/audit.jsonl'), 'utf8').trim().split('\n').slice(-4).map(parse)
  check(equal(audit.map(e => [e.state, e.result, e.revision]), [
    ['running', 'intent', start + 1], ['running', 'applied', start + 1],
    ['stopped', 'intent', start + 2], ['stopped', 'applied', start + 2]
  ]), 'Lifecycle audit mismatch')
  const refused = run(s, 'cli', ['supervise', '--runtime-root', path.join(s.installRoot, 'runtime')],
    2, actions, 'supervise with external image under install guard')
  check(refused.stderr.includes("supervisor executable must live under the install root's releases")
    && !stat(path.join(s.installRoot, 'runtime')), 'Supervisor image guard failed')
  return { revisions: [start, start + 1, start + 2], ownersFree: true, configRestored: digest(config(s)) === s.configHash,
    staleWriteRefused: true, healthRejected: true, confirmedStopAudited: true }
}

function updater(s, actions) {
  required(s.binaries.updater, 'Supply --updater at launch')
  const fixed = path.join(s.installRoot, 'herupdate.exe')
  check(fs.readdirSync(s.installRoot).length === 0, 'Empty install fixture required')
  const outside = (...args) => run(s, 'updater', args, 2, actions, 'herupdate ' + args.join(' ')).stderr
  check(outside('--help').includes('usage: herupdate'), 'Missing updater usage refusal')
  check(outside('--auto', '--prune').includes('automatic handover cannot recover or prune'), 'Automatic prune accepted')
  check(outside('--prune').includes('fixed updater unavailable') && !stat(fixed), 'Missing fixed helper not refused')
  fs.copyFileSync(s.binaries.updater.file, fixed, fs.constants.COPYFILE_EXCL)
  try {
    check(digest(fixed) === s.binaries.updater.sha256, 'Fixed helper copy mismatch')
    check(outside('--prune').includes('herupdate must run from the install root'), 'External updater image accepted')
    const args = ['--recover', '--target', 'v1.0.0', '--old-pid', '0', '--old-start', '0', '--old-exe', fixed]
    const invalid = execute(s, fixed, args, 2, actions, 'fixed herupdate --recover with zero old identity')
    check(invalid.stderr.includes('old supervisor requires PID and creation time')
      && equal(fs.readdirSync(s.installRoot), ['herupdate.exe']) && digest(fixed) === s.binaries.updater.sha256,
    'Unexpected recovery or install mutation')
  } finally { fs.unlinkSync(fixed) }
  return { fixedLocationEnforced: true, zeroIdentityRefused: true, installUnchanged: !fs.readdirSync(s.installRoot).length,
    trial: 'not-run', rollback: 'not-run' }
}

function desktop(s, actions) {
  required(s.binaries.her, 'Supply --her at launch')
  const app = (args, code, label) => run(s, 'her', ['app', ...args], code, actions, label)
  const store = runtime(s, 'data/desktop-run.json')
  const fixture = ['--register-logon', '--run-store', 'desktop-run.json']
  check(!stat(store), 'Expected fresh Run fixture')
  check(app(['--help'], 0, 'app --help').stdout.includes('usage: her [app]'), 'Desktop help missing')
  const noRoot = app(fixture, 2, 'app --register-logon with no development root')
  check(noRoot.stderr.includes('desktop app requires --runtime-root outside an installed release'), 'Development guard missing')
  const underInstall = app(['--runtime-root', path.join(s.installRoot, 'runtime'), ...fixture], 2, 'app protected runtime')
  check(underInstall.stderr.includes('development runtime root is under the production install root')
    && !stat(store) && !stat(path.join(s.installRoot, 'runtime')), 'Desktop guard wrote state')
  if (windows) {
    try {
      atomic(store, { OtherApp: 'preserved' })
      const command = '"' + path.join(s.installRoot, 'current/her.exe') + '" "app" "--hidden"'
      for (let i = 0; i < 2; i++) {
        app(['--runtime-root', s.runtimeRoot, ...fixture], 0, 'app --runtime-root R --register-logon --run-store desktop-run.json')
        const values = read(store)
        check(values.OtherApp === 'preserved' && values.HERDesktop.replaceAll('/', '\\') === command,
          'Unexpected desktop startup command')
      }
    } finally { fs.rmSync(store, { force: true }) }
  }
  check(!stat(runtime(s, 'data/desktop-webview2')), 'Unexpected WebView profile')
  return { developmentGuards: true, runStore: windows ? 'idempotent' : 'not-run', webview: 'not-run' }
}

function rehearsal(s, actions) {
  required(windows, 'Windows PowerShell 5.1 required')
  const ps = tool(path.join(process.env.SystemRoot, 'System32/WindowsPowerShell/v1.0/powershell.exe'))
  const root = fs.mkdtempSync(path.join(s.temp, 'rehearsal-'))
  const fixture = name => path.join(root, name)
  const scripts = ['production-move.ps1', 'production-cleanup.ps1', 'lifecycle/test-production-move.ps1',
    'lifecycle/test-production-cleanup.ps1', 'lifecycle/test-ps-count.ps1']
  const scriptHashes = {}
  fs.mkdirSync(fixture('scripts/lifecycle'), { recursive: true })
  for (const name of scripts) {
    const from = source('scripts/' + name)
    const to = fixture('scripts/' + name)
    fs.copyFileSync(from, to, fs.constants.COPYFILE_EXCL)
    scriptHashes[name] = digest(to)
    check(scriptHashes[name] === digest(from), 'Rehearsal source mismatch')
  }
  const psRun = (name, args, exit, label) => execute(s, ps, ['-NoProfile', '-NonInteractive', '-ExecutionPolicy',
    'Bypass', '-File', fixture('scripts/' + name), ...args], exit, actions, label).stdout
  const parsed = psRun('lifecycle/test-ps-count.ps1', [], 0, 'test-ps-count.ps1 on isolated fixture scripts')
  check(parsed.includes('PASS PowerShell 5.1: 5 scripts parsed'), 'Lifecycle script parser did not cover fixture')
  const fake = fixture('install')
  const memory = path.join(fake, 'data/memory.db')
  fs.mkdirSync(path.dirname(memory), { recursive: true })
  fs.mkdirSync(fixture('profile'))
  fs.writeFileSync(memory, 'synthetic preservation sentinel', { flag: 'wx' })
  const before = digest(memory)
  const suffix = s.runId.replaceAll('-', '')
  const common = ['-Mode', 'Inventory', '-Rehearsal', '-ProfileFolder', fixture('profile'),
    '-EvidenceRoot', fixture('private'), '-OldRelayFolder', fixture('relay')]
  const rows = [
    ['production-move.ps1', 'a rehearsal install root must be a folder inside the temporary folder',
      ['-OldRuntime', fixture('legacy'), '-OperatorSource', fixture('ops'), '-ReleaseSource', fixture('images'),
        '-OldSupervisorTask', 'HER-Test-67-' + suffix + '-supervisor', '-OldRelayTask', 'HER-Test-67-' + suffix + '-relay']],
    ['production-cleanup.ps1', 'a rehearsal install root must lie strictly inside the temporary folder',
      ['-OldRuntimeFolder', fixture('legacy'), '-OldOpsFolder', fixture('ops'), '-QuarantineRoot', fixture('quarantine'),
        '-ArchiveRoot', fixture('archive'), '-CliPath', s.binaries.cli.file, '-SupervisorTask', 'HER-Test-127-' + suffix + '-supervisor',
        '-LegacyTaskNames', 'HER-Test-127-' + suffix + '-relay']]
  ]
  for (const [name, boundary, options] of rows) {
    // Both refusals precede inventory. Never unpin the install selector to pass initialization.
    for (const [target, reason] of [[s.temp, boundary], [fake, 'HER_INSTALL_ROOT is set']]) {
      const out = psRun(name, [...common, ...options, '-InstallRoot', target], 1, name + ' -Mode Inventory -Rehearsal: ' + reason)
      check(out.includes('REFUSED: ' + reason), 'Missing rehearsal guard: ' + name)
      check(digest(memory) === before && !stat(s.scheduler) && !stat(fixture('private')) &&
        !stat(fixture('archive')) && !stat(fixture('quarantine')) && !fs.readdirSync(s.installRoot).length,
      'Unexpected rehearsal side effects')
    }
  }
  return { scriptHashes, parserCount: 5, refused: 4, sentinelPreserved: true, migration: 'not-run' }
}

const drives = new Map([
  ['scheduler-file-fixture', [scheduler, 'Compare actual task XML, detect drift and remove twice', 'No OS task or logon']],
  ['supervisor-desired-state', [supervisor, 'Check revisions, health refusal and confirmed stop', 'No resident convergence']],
  ['updater-handover-and-rollback', [updater, 'Refuse invalid helper placement and identity', 'No trial, switch or rollback']],
  ['desktop-startup-and-guards', [desktop, 'Check help, root guards and Windows Run fixture', 'No GUI, session or focus']],
  ['release-and-move-rehearsal', [rehearsal, 'Parse lifecycle scripts and refuse unsafe rehearsal selections', 'No full move or deletion']]
])
const manual = new Map([
  ['elevated-acl-785', ['elevated-acl-and-native-gaps.md', 'Authorized elevated runner with guarded_fs::native_tests::verification_and_read_refuse_protected_foreign_sid_and_permissive_dir plus owner comparison', 'Ordinary ACL checks cannot prove elevated owner equivalence']],
  ['signed-release-install', ['signed-release-and-deps.md', 'Offline slot: test --test release_install --features parity-clock,release-test-keys -- --test-threads=1', 'Test pins cannot prove public signing or distribution']],
  ['physical-tray-smoke', ['desktop-startup-and-guards.md', 'Owned interactive installed fixture: current/her.exe app --run-store desktop-run.json per docs/release-smoke.md', 'Headless execution cannot prove tray, balloon or focus']]
])

export function drive(s, feature) {
  check(drives.has(feature) || manual.has(feature), 'Unknown feature')
  const proof = featureProof(s, feature)
  const dir = path.dirname(proof)
  atomic(proof, { status: 'fail', reason: 'Drive interrupted before completion', runId: s.runId, feature })
  const actions = []
  const result = { feature, runId: s.runId, platform: s.platform, profile: s.profile, commit: s.commit }
  try {
    result.binaries = Object.fromEntries(Object.entries(s.binaries).map(([role, b]) => [role, b?.sha256 ?? 'not-supplied']))
    if (manual.has(feature)) {
      const [guide, recipe, gap] = manual.get(feature)
      Object.assign(result, { status: 'not-run', guide: 'features/' + guide, recipe, gap })
    } else {
      const [perform, expectation, gap] = drives.get(feature)
      Object.assign(result, { expectation, gap })
      result.before = inspect(s, actions)
      result.effects = perform(s, actions)
      result.after = inspect(s, actions)
      result.status = 'pass'
    }
  } catch (error) { Object.assign(result, failure(error)) }
  atomic(path.join(dir, 'actions.jsonl'), actions.map(action => JSON.stringify(action) + '\n').join(''))
  for (const [name, value] of [['before', result.before], ['after', result.after], ['side-effects', result.effects]]) {
    atomic(path.join(dir, name + '.json'), value ?? { status: 'not-run' })
  }
  atomic(proof, result)
  return result
}
