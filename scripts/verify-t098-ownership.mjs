#!/usr/bin/env node
import { createHash } from 'node:crypto'
import { readFileSync } from 'node:fs'

const log = process.argv[2]
const nextLog = process.argv[3]
if (!log || !nextLog) throw new Error('usage: verify-t098-ownership.mjs <T128 manifest log> <Next test log>')
const line = readFileSync(log, 'utf8').split('\n')
  .find(value => value.startsWith('T128_EVIDENCE_MANIFEST='))
if (!line) throw new Error('authoritative T128 manifest is absent')
const source = JSON.parse(line.slice('T128_EVIDENCE_MANIFEST='.length))
const required = new Map([
  ['happy', ['all-load-plan-members-active', 'load-plan-member-states']],
  ['owner-transfer', ['destination-trigger-retained-owner', 'destination-owner-commit']],
  ['borrow', ['destination-invoked-retained-borrow', 'destination-borrow-call']],
  ['record-variant-bytes', ['callback-validated-record-variant-bytes', 'destination-payload-validator']],
  ['callback', ['source-generation-ledger-has-one-exact-borrow-entry', 'source-generation-callback-ledger']],
  ['future-operation', ['callback-operation-awaited', 'capability-operation-settlement']],
  ['stream-backpressure', ['sender-pending-at-zero-credit-checkpoint', 'source-core-checkpoint']],
  ['two-item-ordering', ['receiver-observed-two-items-in-order', 'source-receiver-sequence']],
  ['typed-refusal', ['malformed-call-returned-precommit-recovery', 'core-precommit-refusal']],
  ['rollback', ['recovered-owner-kept-exact-occurrence', 'source-owner-recovery']],
  ['harness-shutdown', ['harness-member-receipts-all-disposed', 'harness-member-receipts']],
  ['stale-authority', ['old-owner-release-typed-refusal', 'core-old-owner-control']],
  ['terminal-zero', ['cell-executor-and-retained-ledgers-zero', 'cell-executor-ledgers']],
])
if (!Array.isArray(source.cells) || source.cells.length !== 9) throw new Error('T098 requires all nine real cells')
const cells = source.cells.map(cell => {
  const facts = cell.assertions.filter(item => required.has(item.class))
  if (facts.length !== required.size) throw new Error(`${cell.source}->${cell.destination} ownership facts are incomplete`)
  for (const item of facts) {
    const expected = required.get(item.class)
    if (item.fact !== expected[0] || item.source !== expected[1]) throw new Error(`${item.class} is not protocol-derived`)
  }
  return {source:cell.source,destination:cell.destination,facts}
})
const matrix = source.matrix
if (JSON.stringify(matrix) !== JSON.stringify([
  {class:'root-only',fact:'runtime-snapshot-has-only-root',passed:true},
  {class:'capability-zero',fact:'core-capability-ledger-zero',passed:true},
])) throw new Error('T098 terminal Core evidence differs')
const nextTest = 'native_around_uses_one_core_owned_single_use_next_capability'
const nextOutput = readFileSync(nextLog, 'utf8')
if (!nextOutput.includes(`test ${nextTest} ... ok`)) throw new Error('T098 Core-owned single-use Next evidence is absent')
const oneFact = name => {
  const expected = required.get(name)
  if (!expected) throw new Error(`unknown T098 protocol fact ${name}`)
  if (!cells.every(cell => cell.facts.some(item => item.class === name && item.fact === expected[0] && item.source === expected[1]))) {
    throw new Error(`T098 ${name} is not present in all nine cells`)
  }
  return {class:name,fact:expected[0],source:expected[1],cells:cells.length}
}
const protocolFacts = {
  owner: oneFact('owner-transfer'),
  borrow: oneFact('borrow'),
  resource: [oneFact('owner-transfer'), oneFact('stale-authority')],
  future: oneFact('future-operation'),
  stream: [oneFact('stream-backpressure'), oneFact('two-item-ordering')],
  callback: oneFact('callback'),
  next: {test:nextTest,result:'passed',fact:'core-owned-single-use-next'},
}
const hash = path => createHash('sha256').update(readFileSync(path)).digest('hex')
const fileIdentity = path => ({path,sha256:hash(path)})
const schema = 'crates/cordis-executor/fixtures/portable/contracts.schema.mjs'
const echoGenerator = 'crates/cordis-js-exact-prototype/scripts/generate-portable-echo.mjs'
const witGenerator = 'crates/cordis-wasm-prototype/scripts/generate-portable-abi-wit.mjs'
const wasmGenerator = 'crates/cordis-wasm-prototype/scripts/generate-portable-echo-wasm.mjs'
const eventGenerator = 'crates/cordis-executor/scripts/generate-portable-event.mjs'
const wit = 'crates/cordis-wasm-prototype/wit/world.wit'
const echoContract = 'crates/cordis-js-exact-prototype/fixtures/portable/echo.contract.json'
const lookupContract = 'crates/cordis-executor/fixtures/portable/lookup.event.json'
const rustGuestInputs = [
  'crates/cordis-wasm-prototype/fixtures/rust-guest/Cargo.lock',
  'crates/cordis-wasm-prototype/fixtures/rust-guest/Cargo.toml',
  'crates/cordis-wasm-prototype/fixtures/rust-guest/src/generated_echo.rs',
  'crates/cordis-wasm-prototype/fixtures/rust-guest/src/generated_lookup_event.rs',
  'crates/cordis-wasm-prototype/fixtures/rust-guest/src/lib.rs',
]
const rustBinding = 'crates/cordis-js-exact-prototype/fixtures/portable/generated_echo.rs'
const v8Binding = 'crates/cordis-js-exact-prototype/fixtures/portable/generated-echo.mjs'
const component = 'crates/cordis-wasm-prototype/tests/fixtures/rust-guest.component.wasm'
const receipt = {
  ticket:'T098',authority:'core-capability-occurrences',
  contract:{path:'crates/cordis-js-exact-prototype/fixtures/portable/echo.contract.json',sha256:hash('crates/cordis-js-exact-prototype/fixtures/portable/echo.contract.json')},
  bindings:{
    rust:{...fileIdentity(rustBinding),generator:`node ${echoGenerator} --check`,sourceChain:[schema,echoGenerator,rustBinding].map(fileIdentity)},
    v8:{...fileIdentity(v8Binding),generator:`node ${echoGenerator} --check`,sourceChain:[schema,echoGenerator,v8Binding].map(fileIdentity)},
    wasm:{...fileIdentity(component),generator:'bash scripts/build-component-fixtures.sh rust --verify',sourceChain:[schema,echoGenerator,echoContract,witGenerator,wit,wasmGenerator,eventGenerator,lookupContract,'scripts/build-component-fixtures.sh',...rustGuestInputs,component].map(fileIdentity)},
    wit:{...fileIdentity(wit),generator:`node ${witGenerator} --check`,sourceChain:[schema,witGenerator,wit].map(fileIdentity)},
  },
  componentBuild:{script:'scripts/build-component-fixtures.sh',sha256:hash('scripts/build-component-fixtures.sh'),nixpkgs:'d4f25a3e562008648d45bcf2d70bcc7422cad84e',narHash:'sha256-x9sADJvoVG0L6RejZB+/BB4YiGZFBZrfTlhF4uBq1tQ='},
  cells,matrix,protocolFacts,
}
console.log(`T098_RECEIPT=${JSON.stringify(receipt)}`)
