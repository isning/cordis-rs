import fs from 'node:fs'
import assert from 'node:assert/strict'
import {createHash} from 'node:crypto'
import {spawnSync} from 'node:child_process'
import {resolve} from 'node:path'
import {assertExactResult} from './exact-conformance-evidence.mjs'
import {installSupervisorSignalHandlers, runSupervised} from './t107-process-supervisor.mjs'

const root = resolve(import.meta.dirname, '..')
const dir = process.env.T111_EVIDENCE_DIR ?? 'target/production/T111'
const receiptPath = `${dir}/receipt.json`
const ids = ['T111/A1/92050565d731','T111/A2/20434127e632','T111/A3/88403581f9fe']
const owners = [
  {pkg:'cordis-core',target:'lib',test:'capability::tests::t111_restart_closes_generation_at_capability_issue_admission'},
  {pkg:'cordis-core',target:'lib',test:'capability::tests::t111_dispose_closes_generation_at_capability_issue_admission'},
  {pkg:'cordis-core',target:'dynamic_service_occurrence',test:'t111_retained_host_publication_refuses_replaced_and_disposed_generation'},
  {pkg:'cordis-executor',target:'portable_capability_native',test:'retained_host_issue_refuses_after_restart_and_disposal'},
  {pkg:'cordis-executor',target:'portable_event',test:'stale_generation_refuses_suspension_before_starting_guest_work'},
  {pkg:'cordis-executor',target:'portable_capability_native',test:'retained_future_joins_exact_provider_terminal_barrier'},
  {pkg:'cordis-executor',target:'portable_capability_native',test:'consumer_retirement_refuses_every_retained_stream_operation'},
  {pkg:'cordis-executor',target:'shared_engine_store',test:'restart_replaces_only_its_generation_and_stales_old_authority'},
  {pkg:'cordis-executor',target:'portable_wasm',test:'provider_restart_stales_retained_wasm_stream_halves_without_rebinding'},
]
const mutations = [
  {pkg:'cordis-core',target:'lib',test:'capability::tests::t111_mutation_accepting_stale_issue_is_detected'},
]
const requiredInputs = [
  'scripts/verify-t111.mjs',
  'scripts/validate-ticket-evidence.mjs',
  'docs/production/dependency-plan.json',
  'scripts/t107-process-supervisor.mjs',
  'scripts/exact-conformance-evidence.mjs',
  'scripts/test-t111-failure-receipt.mjs',
  'scripts/test-t111-inventory.mjs',
  'docs/prototypes/t111-stale-host-authority.md',
  'crates/cordis-core/src/capability.rs',
  'crates/cordis-core/src/capability/call.rs',
  'crates/cordis-core/src/capability/stream.rs',
  'crates/cordis-core/src/capability/terminal.rs',
  'crates/cordis-core/src/capability/tests.rs',
  'crates/cordis-core/src/gated.rs',
  'crates/cordis-core/tests/dynamic_service_occurrence.rs',
  'crates/cordis-foreign/src/portable_native.rs',
  'crates/cordis-foreign/tests/portable_interop_suite/portable_capability_native.rs',
  'crates/cordis-foreign/tests/portable_interop_suite/portable_event.rs',
  'crates/cordis-backend-wasm/tests/wasm_runtime_suite/wasm_hibernation_and_rehydrate_invariants.rs',
  'crates/cordis-conformance/tests/cross_backend_suite/wasm_sdk_dual_build.rs',
  'crates/cordis-backend-wasm/src/wasm_executor.rs',
  'crates/cordis-backend-wasm/src/wasm_executor.rs',
  'crates/cordis-backend-wasm/src/wasm_executor.rs',
  'crates/cordis-backend-wasm/src/wasm_executor.rs',
]
const boundaryFacts = (suffix) => ['restart', 'dispose'].map(boundary => `T111 boundary=${boundary} ${suffix}`)
const factsByOwner = [
  [boundaryFacts('stale_generation=1 resources=0 ordinary_fibers=0')[0]],
  [boundaryFacts('stale_generation=1 resources=0 ordinary_fibers=0')[1]],
  [],
  boundaryFacts('host-os=read-succeeded'),
  boundaryFacts('event=stale-generation'),
  boundaryFacts('future=stale-occurrence winner=provider-disposal contenders=1 ledger=empty'),
  boundaryFacts('stream=stale-generation ledger=empty'),
  [
    'T111 boundary=restart store-control=retired',
    'T111 boundary=dispose store-control=retired store-drops=3 ledger=empty',
  ],
  [],
]
const terminalFacts = factsByOwner.flat()
const digest = value => createHash('sha256').update(value).digest('hex')
const ownerNames = owners.map(({target,test}) => `${target}/${test}`)
const assertionOwners = {
  [ids[0]]: ownerNames,
  [ids[1]]: ownerNames.slice(3),
  [ids[2]]: ownerNames,
}

export function validate(receipt) {
  assert.equal(receipt.schemaVersion, 1)
  assert.equal(receipt.ticket, 'T111')
  assert.equal(receipt.status, 'pass')
  assert.equal(receipt.sourceRevision, spawnSync('git', ['rev-parse', 'HEAD'], {cwd:root,encoding:'utf8'}).stdout.trim())
  assert.equal(receipt.terminal, 'completed-descendants-drained')
  const identity = ({pkg,target,test}) => ({pkg,target,test})
  assert.deepEqual(receipt.owners.map(identity), owners)
  assert.deepEqual(receipt.mutations.map(identity), mutations)
  assert.deepEqual(Object.keys(receipt.inputs).sort(), [...requiredInputs].sort())
  for (const path of requiredInputs) assert.equal(receipt.inputs[path], digest(fs.readFileSync(resolve(root, path))), path)
  for (const [index, owner] of [...receipt.owners, ...receipt.mutations].entries()) {
    assert.equal(owner.terminal, 'command-exited-zero-descendants-drained')
    const log = fs.readFileSync(resolve(root, owner.log))
    assert.equal(owner.logSha256, digest(log))
    const text = log.toString()
    assertExactResult(text, owner.test)
    const lines = text.split(/\r?\n/)
    for (const fact of factsByOwner[index] ?? []) {
      assert.ok(lines.includes(fact), `missing terminal fact ${fact} in ${owner.test}`)
    }
  }
  assert.deepEqual(receipt.terminalFacts, terminalFacts)
  assert.deepEqual(receipt.assertions.map(({id}) => id), ids)
  for (const assertion of receipt.assertions) {
    assert.equal(assertion.status, 'pass')
    assert.deepEqual(assertion.ownerTests, assertionOwners[assertion.id])
  }
}

if (import.meta.main && process.argv[2] === '--validate') {
  validate(JSON.parse(fs.readFileSync(process.argv[3] ?? receiptPath)))
} else if (import.meta.main) {
  fs.mkdirSync(dir, {recursive:true})
  if (fs.existsSync(receiptPath)) fs.unlinkSync(receiptPath)
  const revision = spawnSync('git', ['rev-parse', 'HEAD'], {encoding:'utf8'}).stdout?.trim() ?? 'unresolved'
  const receipt = {schemaVersion:1,ticket:'T111',status:'fail',sourceRevision:revision,phase:'startup',inputs:{},owners:[],mutations:[],terminalFacts:[],assertions:ids.map(id => ({id,status:'fail',ownerTests:[]}))}
  for (const path of requiredInputs) receipt.inputs[path] = digest(fs.readFileSync(path))
  const save = () => fs.writeFileSync(receiptPath, JSON.stringify(receipt,null,2)+'\n')
  installSupervisorSignalHandlers(({signal,terminal}) => { receipt.failurePhase=receipt.phase; receipt.terminal=terminal; receipt.signal=signal; save() })
  try {
    if (process.env.T111_INJECT_FAILURE) throw new Error('injected startup failure')
    for (const [kind, inventory] of [['owners', owners], ['mutations', mutations]]) for (const owner of inventory) {
      receipt.phase = owner.test
      const log = `${dir}/${owner.target}-${owner.test.replaceAll(/[^a-zA-Z0-9_-]/g,'_')}.log`
      const fd = fs.openSync(log,'w')
      const features = ({ 'cordis-core': 'internal-api,experimental-foreign', 'cordis-executor': 'experimental-foreign', 'cordis-executor': 'experimental-foreign' })[owner.pkg]
      const target = owner.target === 'lib' ? ['--lib'] : ['--test',owner.target]
      try {
        await runSupervised('cargo',['test','--offline','--locked','-p',owner.pkg,'--features',features,...target,owner.test,'--','--exact','--nocapture'],{logFd:fd,timeoutMs:180000,terminationGraceMs:1000,killWaitMs:5000})
      } finally { fs.closeSync(fd) }
      receipt[kind].push({...owner,log,logSha256:digest(fs.readFileSync(log)),terminal:'command-exited-zero-descendants-drained'})
    }
    receipt.phase='evidence-validation'
    receipt.status='pass'
    receipt.terminal='completed-descendants-drained'
    receipt.terminalFacts=terminalFacts
    receipt.assertions=ids.map(id => ({id,status:'pass',ownerTests:assertionOwners[id]}))
    validate(receipt)
  } catch (error) {
    receipt.status='fail'; receipt.failurePhase=receipt.phase; receipt.terminal=error.terminal ?? 'validation-failed'; receipt.failure=String(error); process.exitCode=1
  }
  save()
}
