import fs from 'node:fs'
import assert from 'node:assert/strict'
import {createHash} from 'node:crypto'
import {spawnSync} from 'node:child_process'
import {assertExactResult} from './exact-conformance-evidence.mjs'
import {runSupervised, installSupervisorSignalHandlers} from './t107-process-supervisor.mjs'
const owners = JSON.parse(fs.readFileSync(new URL('./t110-owner-tests.json', import.meta.url)))
const mutations = [
  ['shared_engine_store', 't110_mutation_retaining_failed_store_is_detected'],
  ['trusted_profile_t090', 't110_mutation_poisoning_shared_engine_peer_is_detected'],
]
const inputs = ['scripts/verify-t110.mjs','scripts/t110-owner-tests.json','scripts/test-t110-receipt.mjs','scripts/t107-process-supervisor.mjs','scripts/exact-conformance-evidence.mjs','docs/prototypes/t110-wasm-store-isolation.md','crates/cordis-backend-wasm/src/wasm_executor.rs','crates/cordis-backend-wasm/src/wasm_executor.rs','crates/cordis-backend-wasm/src/wasm_executor.rs','crates/cordis-backend-wasm/src/wasm_executor.rs','crates/cordis-backend-wasm/tests/wasm_runtime_suite/wasm_hibernation_and_rehydrate_invariants.rs','crates/cordis-backend-wasm/tests/wasm_runtime_suite/wasm_quotas_and_circuit_breaker.rs','crates/cordis-backend-wasm/tests/wasm_runtime_suite/wasm_component_executor.rs']
const facts = ['T110 trap peer_restart=1 store_drops=3 resources=0 ordinary_fibers=0 services=0','T110 interrupt target_disposed=1 peer_restart=1 resources=0 ordinary_fibers=0']
const ids = ['T110/A1/989a7c90d8ef','T110/A2/043847ce0a83','T110/A3/e92953dc9b01']
const hash = text => createHash('sha256').update(text).digest('hex')
function genericEvidence(receipt, dir) {
  const runs = [...receipt.results, ...receipt.mutations]
  const log = runs.map(run => `=== ${run.suite}/${run.test} ===\n${run.log}`).join('\n')
  const ownerTest = runs.map(run => `${run.suite}/${run.test}`).join(', ')
  const logPath = `${dir}/owners.log`
  return {log, logPath, assertions: ids.map(id => ({id,status:'pass',ownerTest,logPath,logSha256:hash(log)}))}
}
export function validate(receipt) {
  assert.equal(receipt.ticket, 'T110')
  assert.equal(receipt.status, 'pass')
  assert.equal(receipt.terminal, 'completed-descendants-drained')
  assert.equal(receipt.revision, spawnSync('git',['rev-parse','HEAD'],{encoding:'utf8'}).stdout.trim())
  assert.deepEqual(receipt.results.map(r => [r.suite,r.test]), owners)
  assert.deepEqual(receipt.mutations.map(r => [r.suite,r.test]), mutations)
  assert.deepEqual(Object.keys(receipt.inputs).sort(), [...inputs].sort())
  for (const path of inputs) assert.equal(receipt.inputs[path],hash(fs.readFileSync(path)),path)
  for (const r of [...receipt.results,...receipt.mutations]) {
    assert.equal(r.sha256, hash(r.log))
    assertExactResult(r.log, r.test)
  }
  const combined = new Set(receipt.results.flatMap(({ log }) => log.split(/\r?\n/)))
  for (const fact of facts) assert.ok(combined.has(fact),`missing terminal fact ${fact}`)
  assert.deepEqual(receipt.terminalFacts,facts)
  assert.deepEqual(receipt.assertions.map(a=>a.id),ids)
  for (const assertion of receipt.assertions) assert.equal(assertion.status,'pass')
  if (receipt.schemaVersion === 1) {
    assert.equal(receipt.sourceRevision, receipt.revision)
    const {log,logPath,assertions} = genericEvidence(receipt, receipt.evidenceDirectory)
    assert.deepEqual(receipt.assertions, assertions)
    assert.equal(fs.readFileSync(logPath,'utf8'), log)
  }
}
if (process.argv[2] === '--validate') validate(JSON.parse(fs.readFileSync(process.argv[3])))
else if (process.argv[2] !== '--import') {
  const dir = process.env.T110_EVIDENCE_DIR ?? 'target/production/T110'
  fs.mkdirSync(dir,{recursive:true})
  const receiptPath=`${dir}/receipt.json`
  if(fs.existsSync(receiptPath))fs.unlinkSync(receiptPath)
  const receipt = {ticket:'T110',status:'fail',phase:'startup',terminal:'incomplete',revision:spawnSync('git',['rev-parse','HEAD'],{encoding:'utf8'}).stdout.trim(),inputs:{},results:[],mutations:[],terminalFacts:[],assertions:ids.map(id=>({id,status:'fail'}))}
  for(const path of inputs)receipt.inputs[path]=hash(fs.readFileSync(path))
  const save = () => fs.writeFileSync(`${dir}/receipt.json`, JSON.stringify(receipt,null,2)+'\n')
  installSupervisorSignalHandlers(({terminal}) => {receipt.terminal=terminal;save()})
  try {
    for (const [kind,inventory] of [['results',owners],['mutations',mutations]]) for (const [suite,test] of inventory) {
      receipt.phase=`owner:${suite}:${test}`; save()
      const path=`${dir}/${test}.log`, fd=fs.openSync(path,'w')
      const features=kind==='mutations'?['--features','test-support']:[]
      try { await runSupervised('cargo',['test','--offline','--locked','-p','cordis-executor',...features,'--test',suite,test,'--','--exact','--show-output'],{logFd:fd,timeoutMs:300000,terminationGraceMs:1000}) }
      finally {fs.closeSync(fd)}
      const log=fs.readFileSync(path,'utf8')
      receipt[kind].push({suite,test,log,sha256:hash(log)})
    }
    receipt.phase='validation'
    receipt.status='pass'
    receipt.terminal='completed-descendants-drained'
    receipt.terminalFacts=facts
    receipt.schemaVersion=1
    receipt.sourceRevision=receipt.revision
    receipt.evidenceDirectory=dir
    const {log,logPath,assertions}=genericEvidence(receipt,dir)
    fs.writeFileSync(logPath,log)
    receipt.assertions=assertions
    validate(receipt)
  } catch(error) {receipt.status='fail';receipt.failurePhase=receipt.phase;receipt.terminal=error.terminal??'validation-failed';receipt.diagnostic=String(error);process.exitCode=1}
  save()
}
