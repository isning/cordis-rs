#!/usr/bin/env node
import { createHash } from 'node:crypto'
import { readFileSync } from 'node:fs'
import { assertExactResult } from './exact-conformance-evidence.mjs'
import { readCapabilityManifest } from './verify-t128-manifest.mjs'

const log = process.argv[2]
const nextLog = process.argv[3]
if (!log || !nextLog) throw new Error('usage: verify-t098-ownership.mjs <T128 manifest log> <Next test log>')
const source = readCapabilityManifest(log)
const cells = source.cells.map(({ source, destination, assertions: facts }) => ({ source, destination, facts }))
const matrix = source.matrix
const nextTest = 'native_around_uses_one_core_owned_single_use_next_capability'
assertExactResult(readFileSync(nextLog, 'utf8'), nextTest)
const oneFact = name => {
  const { fact, source } = cells[0].facts.find(item => item.class === name)
  return { class: name, fact, source, cells: cells.length }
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
