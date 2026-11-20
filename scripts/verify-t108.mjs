import {planEvidence, validate} from './validate-t108-receipt.mjs'
import {mutations} from './t108-mutations.mjs'
import fs from 'node:fs'
import {spawnSync} from 'node:child_process'
import {createHash} from 'node:crypto'
const dir = process.env.T108_EVIDENCE_DIR ?? 'target/production/T108'
fs.mkdirSync(dir, {recursive:true})
const receipt = `${dir}/receipt.json`
const terminalFact = 'T108 attempts=1,1,1,1 failures=panic,error terminal=complete services=0 ordinary_fibers=0'
let phase = 'startup', log = ''
const revision = spawnSync('git', ['rev-parse','HEAD'], {encoding:'utf8'}).stdout.trim()
try {
  fs.writeFileSync(receipt, JSON.stringify({status:'fail', phase}))
  phase = 'focused-and-adjacent'
  if (process.env.T108_INJECT_FAILURE) throw Error('injected failure')
  const result = spawnSync('cargo', ['test','-p','cordis-core','--all-features','--test','t108_cleanup_failures','--test','effect_group','--test','registry_removal','--test','lifecycle_barriers','--test','effects','--','--nocapture'], {encoding:'utf8', timeout:180000})
  log = result.stdout + result.stderr
  if (result.status !== 0) throw Error('tests failed or outer guard expired')
  phase = 'mutations'
  const controls = await mutations(dir)
  phase = 'validation'
  if (!log.includes(terminalFact)) throw Error('missing terminal evidence')
  fs.writeFileSync(`${dir}/focused.log`, log)
  const {assertions, evidence, logPath} = planEvidence(dir)
  fs.writeFileSync(logPath, evidence)
  fs.writeFileSync(receipt, JSON.stringify({schemaVersion:1,ticket:'T108',status:'pass',revision,
    sourceRevision:revision,controls,terminalFacts:[terminalFact],assertions,
    logSha256:createHash('sha256').update(log).digest('hex')},null,2))
  validate(dir)
} catch (error) {
  fs.writeFileSync(`${dir}/focused.log`, log)
  fs.writeFileSync(receipt, JSON.stringify({ticket:'T108',status:'fail',revision,phase,diagnostic:error.message,logSha256:createHash('sha256').update(log).digest('hex')},null,2))
  process.exitCode = 1
}
