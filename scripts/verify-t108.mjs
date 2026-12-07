import {planEvidence, terminalFact, validate} from './validate-t108-receipt.mjs'
import {mutations} from './t108-mutations.mjs'
import fs from 'node:fs'
import {spawnSync} from 'node:child_process'
import {createHash} from 'node:crypto'
import {runSupervised} from './t107-process-supervisor.mjs'
const dir = process.env.T108_EVIDENCE_DIR ?? 'target/production/T108'
fs.mkdirSync(dir, {recursive:true})
const receipt = `${dir}/receipt.json`
const focusedLog = `${dir}/focused.log`
let phase = 'startup', log = ''
const revision = spawnSync('git', ['rev-parse','HEAD'], {encoding:'utf8'}).stdout.trim()
try {
  fs.writeFileSync(receipt, JSON.stringify({status:'fail', phase}))
  phase = 'focused-and-adjacent'
  if (process.env.T108_INJECT_FAILURE) throw Error('injected failure')
  const fd = fs.openSync(focusedLog, 'w')
  try {
    await runSupervised('cargo', [
      'test', '--locked', '-p', 'cordis-core', '--all-features',
      '--test', 't108_cleanup_failures', '--test', 'effect_group', '--test', 'registry_removal',
      '--test', 'lifecycle_barriers', '--test', 'effects', '--', '--show-output',
    ], {logFd: fd, timeoutMs: 180_000, terminationGraceMs: 1_000})
  } finally {
    fs.closeSync(fd)
    log = fs.readFileSync(focusedLog, 'utf8')
  }
  phase = 'mutations'
  const controls = await mutations(dir)
  phase = 'validation'
  const {assertions, evidence, logPath} = planEvidence(dir)
  fs.writeFileSync(logPath, evidence)
  fs.writeFileSync(receipt, JSON.stringify({schemaVersion:1,ticket:'T108',status:'pass',revision,
    sourceRevision:revision,controls,terminalFacts:[terminalFact],assertions,
    logSha256:createHash('sha256').update(log).digest('hex')},null,2))
  validate(dir)
} catch (error) {
  if (!fs.existsSync(focusedLog)) fs.writeFileSync(focusedLog, log)
  fs.writeFileSync(receipt, JSON.stringify({ticket:'T108',status:'fail',revision,phase,diagnostic:error.message,logSha256:createHash('sha256').update(log).digest('hex')},null,2))
  process.exitCode = 1
}
