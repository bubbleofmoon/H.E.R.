import fs from 'node:fs'
import path from 'node:path'
import { randomBytes, randomUUID } from 'node:crypto'
import { spawnSync } from 'node:child_process'
import { isDeepStrictEqual as equal } from 'node:util'
import {
  atomic, check, digest, failure, hash, locations, marker, parse, plain, read, repo,
  required, same, scan, scratch, stat, stateFile, tool, windows
} from './safety.mjs'

const loopback = [127, 0, 0, 1].join('.') + ':1'
const http = 'http://' + loopback
const dependencies = { model: http, onebot: http, onebot_ws: 'ws://' + loopback }
const roles = ['cli', 'her', 'updater']
const id = s => hash(JSON.stringify({ ...s, pendingLaunch: null }))
export const runtime = (s, name) => path.join(s.runtimeRoot, name)
export const desired = s => runtime(s, 'data/lifecycle/desired-state.json')
export const config = s => runtime(s, 'config/config.json')
const owned = s => path.join(s.runDir, marker)
const manifest = s => path.join(s.evidenceDir, 'manifest.json')
const paths = dir => ({
  installRoot: path.join(dir, 'install'), runtimeRoot: path.join(dir, 'runtime'),
  scheduler: path.join(dir, 'scheduler.xml'), temp: path.join(dir, 'temp'), home: path.join(dir, 'home')
})

function environment(s, exe) {
  const env = {
    PATH: path.dirname(exe), HOME: s.home, USERPROFILE: s.home,
    APPDATA: s.home, LOCALAPPDATA: s.home, TEMP: s.temp, TMP: s.temp, TMPDIR: s.temp,
    HER_INSTALL_ROOT: s.installRoot, HER_TASK_SCHEDULER_FILE: s.scheduler,
    HER_TEST_BLOCK_PUBLIC_HOSTS: '1', HER_VERIFY_RUN_ID: s.runId
  }
  if (windows) {
    const win = process.env.SystemRoot
    check(/^[a-z]:[\\/]Windows$/i.test(win), 'Standard Windows system root required')
    const cmd = tool(path.join(win, 'System32', 'cmd.exe'))
    Object.assign(env, { OS: 'Windows_NT', SYSTEMROOT: win, WINDIR: win, COMSPEC: cmd,
      PATH: [...new Set([path.dirname(exe), path.dirname(cmd)])].join(path.delimiter) })
  }
  return env
}

function revision(s) {
  for (const dir of (process.env.PATH ?? '').split(path.delimiter)) {
    if (!path.isAbsolute(dir) || /^[\\/]{2}|(?:^|[\\/])\.\.(?:[\\/]|$)/.test(dir)) continue
    let git
    try { git = tool(path.join(dir, windows ? 'git.exe' : 'git')) } catch { continue }
    const result = spawnSync(git, ['-C', repo, 'rev-parse', '--verify', 'HEAD'],
      { cwd: repo, windowsHide: true, env: environment(s, git), encoding: 'utf8' })
    if (result.status === 0) return result.stdout.trim()
    break
  }
  required(false, 'Supply --commit or make Git available')
}

function binary(input) {
  if (!input) return null
  const file = tool(input)
  return { file, sha256: digest(file) }
}

function verifyTools(s) {
  for (const role of roles) {
    const b = s.binaries[role]
    if (b) check(same(tool(b.file), b.file) && digest(b.file) === b.sha256, 'Binary identity changed: ' + role)
  }
}

function guard(s) {
  const exe = s.binaries.cli.file
  const env = environment(s, exe)
  delete env.HER_INSTALL_ROOT
  for (const root of [s.runDir, s.evidenceDir]) {
    for (const host of [undefined, ...(process.env.HER_INSTALL_ROOT ? [process.env.HER_INSTALL_ROOT] : [])]) {
      const result = spawnSync(exe, ['install-root', 'check-development', '--runtime-root', root], {
        cwd: repo, windowsHide: true, encoding: 'utf8', env: host ? { ...env, HER_INSTALL_ROOT: host } : env
      })
      check(result.status === 0 && parse(result.stdout).ok === true, 'Development boundary refused')
    }
  }
}

// Only finite, nonresident commands. No detached children, termination by PID or shell.
export function execute(s, file, args, expected, actions, label) {
  const exe = tool(file)
  const env = environment(s, exe)
  check(read(s.statePath).pendingLaunch === null, 'Outstanding child')
  atomic(s.statePath, { ...s, pendingLaunch: { label, started: Date.now() } })
  const result = spawnSync(exe, args, { windowsHide: true, cwd: s.runDir, env, encoding: 'utf8' })
  if (Number.isInteger(result.status) || result.signal || (result.error && !result.pid)) atomic(s.statePath, s)
  actions.push({ label, expected, exit: result.status })
  check(!result.error && result.status === expected, 'Unexpected exit: ' + label)
  return result
}

export function run(s, role, args, expected, actions, label) {
  const b = s.binaries[role]
  required(b, 'Supply --' + role + ' at launch')
  return execute(s, b.file, args, expected, actions, label)
}

function seed(s) {
  fs.mkdirSync(s.installRoot, { mode: 0o700 })
  for (const dir of [s.temp, s.home, ...['config', 'data/lifecycle', 'data/logs', 'resources',
    'user/dsh', 'backups'].map(d => runtime(s, d))]) fs.mkdirSync(dir, { recursive: true, mode: 0o700 })
  atomic(runtime(s, 'dependencies.json'), dependencies)
  atomic(config(s), {
    verifyRunId: s.runId, consoleToken: randomBytes(32).toString('hex'),
    update: { policy: 'off', feedUrl: http + '/feed' }, backup: { dir: 'backups' }
  })
  atomic(runtime(s, 'data/mode.json'), { mode: 'mimic', closedAgentPreset: '' })
  atomic(runtime(s, 'data/social-v2.json'), { paused: false, conversations: {} })
  atomic(desired(s), { v: 1, state: 'stopped', by: 'fixture', reason: s.runId, at: Date.now(), revision: 1 })
}

export function launch(opts) {
  required(opts.cli && opts['run-dir'] && opts['evidence-dir'], 'Supply --cli, --run-dir and --evidence-dir')
  const { runDir, evidenceDir } = locations(opts['run-dir'], opts['evidence-dir'])
  const s = {
    runId: randomUUID(), runDir, evidenceDir, ...paths(runDir),
    statePath: stateFile(opts.state ?? path.join(runDir, 'state.json'), runDir),
    platform: process.platform, profile: 'file-scheduler', pendingLaunch: null,
    binaries: Object.fromEntries(roles.map(role => [role, binary(opts[role])]))
  }
  s.commit = opts.commit ?? revision(s)
  check(/^[a-f0-9]{7,64}$/i.test(s.commit), 'Expected commit SHA')
  guard(s)
  for (const dir of [runDir, evidenceDir]) fs.mkdirSync(dir, { recursive: true, mode: 0o700 })
  locations(runDir, evidenceDir)
  const lock = path.join(evidenceDir, '.active')
  fs.writeFileSync(lock, 'launch', { flag: 'wx' })
  try {
    check(fs.readdirSync(evidenceDir).length === 1, 'Evidence already claimed')
    seed(s)
    s.configHash = digest(config(s))
    const identity = { runId: s.runId, stateHash: id(s) }
    const binaries = Object.fromEntries(roles.map(role => [role, s.binaries[role]?.sha256 ?? 'not-supplied']))
    atomic(owned(s), identity)
    atomic(manifest(s), { ...identity, binaries, commit: s.commit, platform: s.platform, profile: s.profile,
      scheduler: 'HER_TASK_SCHEDULER_FILE', hostGuard: Boolean(process.env.HER_INSTALL_ROOT) })
    atomic(s.statePath, s)
    return { status: 'pass', runId: s.runId, binaries }
  } finally { fs.unlinkSync(lock) }
}

export function load(input) {
  required(input, 'Supply --state')
  const file = scratch(input)
  const s = read(file)
  const { runDir, evidenceDir } = locations(s.runDir, s.evidenceDir, true)
  check(runDir === s.runDir && evidenceDir === s.evidenceDir && same(stateFile(file, runDir), s.statePath)
    && s.platform === process.platform && typeof s.runId === 'string', 'Invalid run selection')
  for (const [k, value] of Object.entries(paths(runDir))) check(s[k] === value, 'Unexpected fixture path')
  for (const record of [read(owned(s)), read(manifest(s))]) {
    check(record.pendingLaunch == null && record.runId === s.runId && record.stateHash === id(s), 'Run ownership mismatch')
  }
  check(s.pendingLaunch === null, 'Unresolved pendingLaunch, preserve run for investigation')
  return s
}

export function inspect(s, actions) {
  scan(s.runDir, true)
  verifyTools(s)
  const m = read(manifest(s))
  check(m.commit === s.commit && roles.every(role => m.binaries[role] === (s.binaries[role]?.sha256 ?? 'not-supplied')),
    'Manifest binary or revision mismatch')
  for (const p of [s.installRoot, s.runtimeRoot, s.temp, s.home]) {
    check(plain(scratch(p))?.isDirectory(), 'Disposable directory missing')
  }
  check(!stat(s.scheduler), 'Scheduler fixture must start and finish absent')
  const env = environment(s, s.binaries.cli.file)
  check(!Object.keys(env).some(k => /proxy|credential|token|secret|api_key/i.test(k) ||
    (k.startsWith('HER_') && !['HER_TEST_BLOCK_PUBLIC_HOSTS', 'HER_INSTALL_ROOT', 'HER_TASK_SCHEDULER_FILE', 'HER_VERIFY_RUN_ID'].includes(k)))
    && env.HER_INSTALL_ROOT === s.installRoot && env.HER_TASK_SCHEDULER_FILE === s.scheduler
    && env.HER_TEST_BLOCK_PUBLIC_HOSTS === '1', 'Unexpected child environment')
  check(digest(config(s)) === s.configHash && read(config(s)).verifyRunId === s.runId
    && equal(read(runtime(s, 'dependencies.json')), dependencies)
    && equal(read(runtime(s, 'data/mode.json')), { mode: 'mimic', closedAgentPreset: '' })
    && equal(read(runtime(s, 'data/social-v2.json')), { paused: false, conversations: {} }), 'Fixture drift')
  const record = read(desired(s))
  check(record.v === 1 && record.state === 'stopped' && Number.isSafeInteger(record.revision) && record.revision > 0,
    'Expected explicit stopped state')
  const status = parse(run(s, 'cli', ['lifecycle', 'status', '--runtime-root', s.runtimeRoot],
    0, actions, 'lifecycle status --runtime-root R').stdout)
  check(status.desired.state === 'stopped' && equal(status.desired.record, record)
    && ['supervisor', 'console', 'live'].every(role => status.owners[role].state === 'free'),
    'Expected matching stopped record and free owners')
  const layout = parse(run(s, 'cli', ['install-root', 'layout'], 0, actions, 'install-root layout').stdout)
  check(same(layout.installRoot, s.installRoot), 'Unexpected install selection')
  const task = parse(run(s, 'cli', ['scheduled-task', 'read'], 0, actions, 'scheduled-task read').stdout)
  check(task.task === 'HER' && task.xml === null, 'File scheduler was not empty')
  return { desired: record.state, revision: record.revision, scheduler: 'absent', ownersFree: true, binariesVerified: true,
    isolatedEnvironment: true, installRootVerified: true }
}

export function doctor(s) {
  const actions = []
  let report
  try {
    report = { status: 'pass', ...inspect(s, actions) }
  } catch (error) { report = failure(error) }
  atomic(path.join(s.evidenceDir, 'doctor.json'), { ...report, runId: s.runId, actions })
  return report
}

export function cleanup(s) {
  const receipt = { runId: s.runId, status: 'fail', runRemoved: false, proofsPreserved: false }
  const file = path.join(s.evidenceDir, 'cleanup.json')
  atomic(file, receipt)
  try {
    const proofs = scan(s.evidenceDir)
    const original = digest(manifest(s))
    scan(s.runDir, true)
    load(s.statePath)
    fs.rmSync(s.runDir, { recursive: true })
    receipt.runRemoved = !stat(s.runDir)
    receipt.proofsPreserved = equal(proofs, scan(s.evidenceDir)) && original === digest(manifest(s))
    check(receipt.runRemoved && receipt.proofsPreserved, 'Cleanup verification failed')
    Object.assign(receipt, { status: 'pass', proofs, outstandingChildren: 0 })
  } catch (error) { Object.assign(receipt, failure(error)) }
  atomic(file, receipt)
  return receipt
}
