import fs from 'node:fs'
import path from 'node:path'
import { createHash, randomUUID } from 'node:crypto'
import { fileURLToPath } from 'node:url'

export const windows = process.platform === 'win32'
export const repo = path.resolve(fileURLToPath(new URL('../../../../', import.meta.url)))
export const marker = '.verify-her-release-desktop-owned.json'
const ownership = /^\.verify-.*-owned\.json$/i
const names = ['qqbot', 'qqbot-rust', 'qqbot-archive', 'qqbot-quarantine', 'her-vault', 'her-orch/relay']
const roots = windows ? names.map(n => 'C:/' + n) : [...names.map(n => '/' + n), '/opt/qqbot', '/root/her-vault']
const selectors = ['HER_INSTALL_ROOT', 'HER_RUNTIME_ROOT', 'HER_DATA_DIR', 'HER_HOME', 'HER_STATE_DIR', 'HER_CONFIG']

export class Refusal extends Error {
  constructor(message, status = 'fail') {
    super(message)
    this.status = status
  }
}
export function check(ok, message) {
  if (!ok) throw new Refusal(message)
}
export function required(ok, message) {
  if (!ok) throw new Refusal(message, 'blocked')
}
// Never forward exceptions containing raw files, arguments, output or environment values.
export function failure(error) {
  return error instanceof Refusal ? { status: error.status, reason: error.message }
    : { status: 'fail', reason: 'Unexpected filesystem, process or data error', code: error.code ?? null }
}

export const hash = bytes => createHash('sha256').update(bytes).digest('hex')
export function digest(file) {
  const h = createHash('sha256')
  const fd = fs.openSync(file, 'r')
  try {
    const chunk = Buffer.alloc(256 * 1024)
    for (;;) {
      const count = fs.readSync(fd, chunk)
      if (!count) return h.digest('hex')
      h.update(chunk.subarray(0, count))
    }
  } finally { fs.closeSync(fd) }
}

export const stat = p => fs.lstatSync(p, { throwIfNoEntry: false })
const key = p => windows ? path.resolve(p).toLowerCase() : path.resolve(p)
export const same = (a, b) => key(a) === key(b)
const within = (p, base) => same(p, base) || key(p).startsWith(key(base) + path.sep) || key(base) === key(path.parse(p).root)
export const overlap = (a, b) => within(a, b) || within(b, a)

function local(input) {
  check(typeof input === 'string' && input.trim() && !/^[\\/]{2}|(?:^|[\\/])\.\.(?:[\\/]|$)|[\x00-\x1f]/.test(input),
    'Empty, UNC, control or parent traversal path')
  if (windows) {
    check(!/^[\\/]|^[a-z]:(?![\\/])/i.test(input), 'Ambiguous drive path')
    for (const part of input.replace(/^[a-z]:/i, '').split(/[\\/]/)) {
      check(part === '.' || !/[. ]$|[<>:"|?*]|^(?:con|nul|aux|prn|com[1-9]|lpt[1-9])(?:\.|$)/i.test(part),
        'Ambiguous Windows path')
    }
  } else check(!/^[a-z]:|\\/i.test(input), 'Foreign path spelling')
  const full = path.resolve(input)
  check(!/^[\\/]{2}/.test(full) && (!windows || /^[a-z]:\\/i.test(full)), 'Nonlocal path')
  return full
}

function * ancestors(p) {
  for (;;) {
    yield p
    if (path.dirname(p) === p) return
    p = path.dirname(p)
  }
}

// Resolve the deepest present component, including for fresh output directories.
function real(p) {
  for (const dir of ancestors(p)) {
    if (stat(dir)) return path.resolve(local(fs.realpathSync.native(dir)), path.relative(dir, p))
  }
  throw new Refusal('Path cannot be resolved')
}

function safe(input) {
  const full = local(input)
  check(full !== path.parse(full).root, 'Filesystem root refused')
  const physical = real(full)
  for (const candidate of [full, physical]) {
    check(!/(^|\/)(qqbot(-rust|-archive|-quarantine)?|her-vault|her-orch\/relay)(\/|$)/i.test(candidate.replaceAll('\\', '/')),
      'Protected path component')
  }
  for (const value of [...roots, ...selectors.map(name => process.env[name]).filter(Boolean)]) {
    const root = local(value)
    check(!overlap(full, root) && !overlap(physical, root), 'Protected path overlap')
    let resolved
    try { resolved = real(root) } catch (error) {
      if (!windows && value === '/root/her-vault' && error.code === 'EACCES') continue
      throw error
    }
    check(!overlap(full, resolved) && !overlap(physical, resolved), 'Protected path alias')
  }
  return { full, physical }
}

export function plain(p) {
  const info = stat(p)
  check(!info || (!info.isSymbolicLink() && (info.isDirectory() || (info.isFile() && info.nlink === 1))),
    'Links, shared files and special files refused')
  return info
}

export function scratch(input) {
  const { full, physical } = safe(input)
  for (const p of [full, physical]) {
    check(!overlap(p, repo) && !overlap(p, real(repo)), 'Checkout overlap')
  }
  check(same(full, physical), 'Redirected output refused')
  for (const dir of ancestors(full)) plain(dir)
  return full
}

export function tool(input) {
  const { physical } = safe(input)
  check(!path.dirname(physical).includes(path.delimiter), 'Ambiguous executable search directory')
  required(stat(physical)?.isFile(), 'Required tool unavailable')
  if (windows) check(/\.exe$/i.test(physical), 'Expected Windows executable')
  else fs.accessSync(physical, fs.constants.X_OK)
  return physical
}

export function source(relative) {
  const { full, physical } = safe(path.join(repo, relative))
  check(same(full, physical) && within(full, repo) && plain(full)?.isFile(), 'Invalid script source')
  return full
}

export function stateFile(input, runDir) {
  const p = scratch(input)
  const name = path.basename(p)
  check(same(path.dirname(p), runDir) && /^[a-z0-9_-]+\.json$/i.test(name) && !/^(manifest|proof)\.json$/i.test(name),
    'Use a nonreserved state JSON filename directly inside run-dir')
  return p
}

export function parse(text) {
  try { return JSON.parse(text.replace(/^\uFEFF/, '')) }
  catch { throw new Refusal('Invalid JSON') }
}
export function read(file) {
  check(plain(file)?.isFile(), 'Expected a plain JSON file')
  return parse(fs.readFileSync(file, 'utf8'))
}
export function atomic(file, value) {
  plain(file)
  const tmp = file + '.' + randomUUID() + '.tmp'
  fs.writeFileSync(tmp, typeof value === 'string' ? value : JSON.stringify(value, null, 2) + '\n',
    { flag: 'wx', mode: 0o600 })
  fs.renameSync(tmp, file)
}

function checkAncestors(root, evidence, owned) {
  for (const dir of ancestors(root)) {
    if (!plain(dir)) continue
    for (const name of fs.readdirSync(dir)) {
      if (ownership.test(name)) {
        check(!evidence && owned && dir === root && name === marker, 'Foreign run ownership')
      }
      if (/^manifest\.json$/i.test(name) && !(evidence && dir === root)) {
        check(typeof read(path.join(dir, name))?.runId !== 'string', 'Nested verification run or evidence')
      }
    }
  }
}

// An existing feature directory may be reused only by the same evidence owner.
export function featureProof(s, feature) {
  const dir = path.join(s.evidenceDir, feature)
  const proof = path.join(dir, 'proof.json')
  if (!plain(dir)) fs.mkdirSync(dir, { mode: 0o700 })
  const entries = fs.readdirSync(dir)
  check(!entries.some(name => ownership.test(name) || /^manifest\.json$/i.test(name)), 'Foreign feature directory')
  if (entries.length) {
    const previous = read(proof)
    check(previous.runId === s.runId && previous.feature === feature, 'Unrecognized prior proof')
  }
  return proof
}

export function locations(run, evidence, owned = false) {
  const runDir = scratch(run)
  const evidenceDir = scratch(evidence)
  check(!overlap(runDir, evidenceDir), 'Run and evidence overlap')
  checkAncestors(runDir, false, owned)
  checkAncestors(evidenceDir, true, owned)
  if (!owned) {
    for (const dir of [runDir, evidenceDir]) check(!stat(dir) || !fs.readdirSync(dir).length, 'Fresh directories required')
  }
  return { runDir, evidenceDir }
}

export function scan(root, run = false) {
  const proofs = {}
  const dirs = [root]
  while (dirs.length) {
    const dir = dirs.pop()
    for (const name of fs.readdirSync(dir)) {
      const file = path.join(dir, name)
      const entry = plain(file)
      if (ownership.test(name)) check(run && file === path.join(root, marker) && entry.isFile(), 'Foreign marker in tree')
      if (/^proof\.json$/i.test(name)) {
        check(!run && entry.isFile(), 'Proof inside scratch or malformed proof')
        proofs[path.relative(root, file)] = digest(file)
      }
      if (/^manifest\.json$/i.test(name) && (run || dir !== root)) {
        check(typeof read(file)?.runId !== 'string', 'Foreign verification manifest')
      }
      if (entry.isDirectory()) dirs.push(file)
    }
  }
  return proofs
}
