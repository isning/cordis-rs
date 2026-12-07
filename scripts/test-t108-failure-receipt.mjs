import fs from 'node:fs'
import {spawnSync} from 'node:child_process'
const dir = 'target/production/T108/self-test'
fs.mkdirSync(dir,{recursive:true})
fs.writeFileSync(`${dir}/receipt.json`, '{"status":"pass"}')
const r = spawnSync(process.execPath,['scripts/verify-t108.mjs'],{env:{...process.env,T108_EVIDENCE_DIR:dir,T108_INJECT_FAILURE:'1'}})
const receipt = JSON.parse(fs.readFileSync(`${dir}/receipt.json`))
if (r.status === 0 || receipt.status !== 'fail' || receipt.phase !== 'focused-and-adjacent') throw Error('failure receipt control failed')
console.log('PASS stale success replaced by exact failure phase')
const {validate} = await import('./validate-t108-receipt.mjs')
for (const controls of [undefined, [], [{name:'skip-after-failure',status:101}]]) {
  fs.writeFileSync(`${dir}/receipt.json`, JSON.stringify({ticket:'T108',status:'pass',controls}))
  let rejected = false
  try { validate(dir) } catch { rejected = true }
  if (!rejected) throw Error('incomplete mutation receipt accepted')
}
console.log('PASS incomplete mutation receipts rejected')
const good = JSON.parse(fs.readFileSync('target/production/T108/receipt.json'))
for (const name of ['focused.log','skip-after-failure.log','drop-failure.log','early-terminal.log']) {
  fs.copyFileSync(`target/production/T108/${name}`, `${dir}/${name}`)
}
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
