import fs from 'node:fs'
import assert from 'node:assert/strict'
import {spawnSync} from 'node:child_process'
import {createHash} from 'node:crypto'
import {validateEvidence, facts, requiredInputPaths} from './fault-stage-evidence.mjs'
import {verifyProcessGroupSupervisor} from './fault-process-supervisor.mjs'
const dir = 'target/fault-isolation-failure-self-test'
fs.mkdirSync(dir,{recursive:true})
for (const [extra,phase,terminal] of [
  [{T107_COMMAND:process.execPath,T107_ARGS:JSON.stringify(['-e','setTimeout(()=>process.kill(process.ppid,"SIGTERM"),100); setInterval(()=>{},1000)'])},'focused-and-adjacent','interrupted-process-groups-drained'],
  [{T107_INJECT_FAILURE:'1'},'startup','runner-error-no-child-process'],
  [{T107_COMMAND:'/nonexistent-t107'},'focused-and-adjacent','command-start-failed-no-process-group'],
  [{T107_COMMAND:process.execPath,T107_ARGS:'["-e","setInterval(()=>{},1000)"]',T107_TIMEOUT_MS:'100'},'focused-and-adjacent','timed-out-process-group-terminated'],
  [{T107_COMMAND:process.execPath,T107_ARGS:'["-e",""]'},'evidence-validation','completed-with-invalid-evidence'],
]) {
  fs.writeFileSync(`${dir}/receipt.json`, '{"status":"pass"}')
  const result = spawnSync(process.execPath,['scripts/verify-fault-conformance.mjs'],{env:{...process.env,CORDIS_FAULT_EVIDENCE_DIR:dir,...extra},timeout:15000})
  assert.equal(result.status,terminal.startsWith('interrupted') ? 143 : 1)
  const receipt = JSON.parse(fs.readFileSync(`${dir}/receipt.json`))
  assert.equal(receipt.status,'fail')
  assert.equal(receipt.failure.phase,phase)
  assert.equal(receipt.failure.terminal,terminal)
  assert.equal(receipt.logSha256,createHash('sha256').update(fs.readFileSync(receipt.logPath)).digest('hex'))
}
const inventory = JSON.parse(fs.readFileSync('scripts/fault-owner-tests.json'))
const log = Object.entries(inventory).flatMap(([target, tests]) => [
  `Running tests/${target}.rs (target/debug/deps/${target})`,
  ...tests.map(test => `test ${test} ... ok`),
  ...(target === 't107_manual_dispose' ? facts : []),
]).join('\n')
validateEvidence(log)
const first = Object.values(inventory)[0][0]
assert.throws(() => validateEvidence(log.replace(`test ${first} ... ok`,'')))
assert.throws(() => validateEvidence(log.replace(`test ${first} ... ok`,'test equal_cardinality_decoy ... ok')))
assert.throws(() => validateEvidence(`test ${first} ... ok\n${log.replace(`test ${first} ... ok`, '')}`))
const sourcePath = 'crates/cordis-core/tests/t107_manual_dispose.rs'
const source = fs.readFileSync(sourcePath,'utf8')
try {
  fs.writeFileSync(sourcePath,source.replace(`fn ${first}(`,'fn deleted_owner_decoy('))
  assert.throws(() => validateEvidence(log))
} finally { fs.writeFileSync(sourcePath,source) }
await verifyProcessGroupSupervisor()
const production = JSON.parse(fs.readFileSync('target/conformance/fault-isolation/receipt.json'))
for (const path of requiredInputPaths) {
  const mutated = structuredClone(production)
  delete mutated.inputs[path]
  fs.writeFileSync(`${dir}/receipt.json`, JSON.stringify(mutated))
  const verify = spawnSync(process.execPath,['scripts/verify-fault-receipt.mjs',`${dir}/receipt.json`])
  assert.notEqual(verify.status,0,`missing input ${path} accepted`)
}
for (const index of production.assertions.keys()) {
  const mutated = structuredClone(production)
  mutated.assertions[index].status = 'fail'
  fs.writeFileSync(`${dir}/receipt.json`, JSON.stringify(mutated))
  const verify = spawnSync(process.execPath,['scripts/verify-fault-receipt.mjs',`${dir}/receipt.json`])
  assert.notEqual(verify.status,0,`failed assertion ${index} accepted`)
}
for (const edit of [
  receipt => { receipt.supervisorEvidence = null },
  receipt => { receipt.supervisorEvidence.logSha256 = '0'.repeat(64) },
]) {
  const mutated = structuredClone(production)
  edit(mutated)
  fs.writeFileSync(`${dir}/receipt.json`, JSON.stringify(mutated))
  const verify = spawnSync(process.execPath,['scripts/verify-fault-receipt.mjs',`${dir}/receipt.json`])
  assert.notEqual(verify.status,0,'invalid supervisor evidence accepted')
}
console.log('PASS failure receipts, deletion/decoy controls, supervisor timeout and interruption')
