import fs from 'node:fs'
import {spawnSync} from 'node:child_process'
import {planEvidence, validate} from './validate-t108-receipt.mjs'
const source = process.argv[2] ?? 'target/production/T108'
const dir = fs.mkdtempSync(`${source}/failure-controls-`)
fs.writeFileSync(`${dir}/receipt.json`, '{"status":"pass"}')
const r = spawnSync(process.execPath,['scripts/verify-t108.mjs'],{env:{...process.env,T108_EVIDENCE_DIR:dir,T108_INJECT_FAILURE:'1'}})
const receipt = JSON.parse(fs.readFileSync(`${dir}/receipt.json`))
if (r.status !== 1 || receipt.status !== 'fail' || receipt.phase !== 'focused-and-adjacent') throw Error('failure receipt control failed')
console.log('PASS stale success replaced by exact failure phase')
for (const controls of [undefined, [], [{name:'skip-after-failure',status:101}]]) {
  fs.writeFileSync(`${dir}/receipt.json`, JSON.stringify({ticket:'T108',status:'pass',controls}))
  let rejected = false
  try { validate(dir) } catch { rejected = true }
  if (!rejected) throw Error('incomplete mutation receipt accepted')
}
console.log('PASS incomplete mutation receipts rejected')
validate(source)
const original = JSON.parse(fs.readFileSync(`${source}/receipt.json`))
for (const name of ['focused.log','skip-after-failure.log','drop-failure.log','early-terminal.log']) {
  fs.copyFileSync(`${source}/${name}`, `${dir}/${name}`)
}
const {assertions, evidence, logPath} = planEvidence(dir)
const good = {...original, assertions}
fs.writeFileSync(logPath, evidence)
fs.writeFileSync(`${dir}/receipt.json`, JSON.stringify(good))
validate(dir)
for (const missing of good.controls) {
  fs.writeFileSync(`${dir}/receipt.json`, JSON.stringify({...good,controls:good.controls.filter(c => c.name !== missing.name)}))
  let rejected = false
  try { validate(dir) } catch { rejected = true }
  if (!rejected) throw Error(`missing ${missing.name} accepted`)
}
console.log('PASS each omitted control rejected')
for (const mutation of [
  {...good, terminalFacts: []},
  {...good, terminalFacts: ['decoy terminal fact']},
]) {
  fs.writeFileSync(`${dir}/receipt.json`, JSON.stringify(mutation))
  let rejected = false
  try { validate(dir) } catch { rejected = true }
  if (!rejected) throw Error('missing or decoy terminal facts accepted')
}
console.log('PASS missing and decoy terminal facts rejected')
for (const schemaVersion of [undefined, 0, 2]) {
  fs.writeFileSync(`${dir}/receipt.json`, JSON.stringify({...good, schemaVersion}))
  let rejected = false
  try { validate(dir) } catch { rejected = true }
  if (!rejected) throw Error('missing or unsupported schema version accepted')
}
console.log('PASS missing and unsupported schema versions rejected')
