import fs from 'node:fs'
import path from 'node:path'
import { check, failure, required } from './safety.mjs'
import { launch, load, doctor, cleanup } from './runtime.mjs'
import { drive } from './drives.mjs'

function main([command, ...args]) {
  required(Number(process.versions.node.split('.')[0]) >= 20, 'Node 20 or newer required')
  check(['launch', 'doctor', 'drive', 'cleanup'].includes(command), 'Expected launch, doctor, drive or cleanup')
  const allowed = ['state']
  if (command === 'launch') allowed.push('cli', 'her', 'updater', 'commit', 'run-dir', 'evidence-dir')
  if (command === 'drive') allowed.push('feature')
  const opts = Object.create(null)
  for (let i = 0; i < args.length; i += 2) {
    const key = args[i].slice(2)
    const value = args[i + 1]
    check(args[i].startsWith('--') && allowed.includes(key) && !(key in opts) && value && !value.startsWith('--'),
      'Invalid, duplicate or missing argument')
    opts[key] = value
  }
  if (command === 'launch') return launch(opts)
  const lock = path.join(load(opts.state).evidenceDir, '.active')
  fs.writeFileSync(lock, command, { flag: 'wx' })
  try {
    const s = load(opts.state)
    if (command === 'drive') return drive(s, opts.feature)
    return command === 'doctor' ? doctor(s) : cleanup(s)
  } finally { fs.unlinkSync(lock) }
}

let result
try { result = main(process.argv.slice(2)) }
catch (error) { result = failure(error) }
console.log(JSON.stringify(result))
process.exitCode = result.status === 'pass' ? 0 : result.status === 'fail' ? 1 : 2
