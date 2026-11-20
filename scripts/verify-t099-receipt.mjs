#!/usr/bin/env node
import { createHash } from 'node:crypto'
import { readFileSync } from 'node:fs'

const [matrixLog, lifecycleLog, provenanceLog] = process.argv.slice(2)
if (!matrixLog || !lifecycleLog || !provenanceLog) throw new Error('usage: verify-t099-receipt.mjs <matrix-log> <lifecycle-log> <T098-provenance-log>')
const matrixLine = readFileSync(matrixLog, 'utf8').split('\n').find(line => line.startsWith('T128_EVIDENCE_MANIFEST='))
if (!matrixLine) throw new Error('real generated-adapter matrix receipt is absent')
const matrix = JSON.parse(matrixLine.slice('T128_EVIDENCE_MANIFEST='.length))
const evidence = new Map([
  ['stream-backpressure', ['sender-pending-at-zero-credit-checkpoint', 'source-core-checkpoint']],
  ['two-item-ordering', ['receiver-observed-two-items-in-order', 'source-receiver-sequence']],
  ['terminal-zero', ['cell-executor-and-retained-ledgers-zero', 'cell-executor-ledgers']],
])
if (!Array.isArray(matrix.cells) || matrix.cells.length !== 9) throw new Error('T099 requires all nine generated adapter cells')
const cells = matrix.cells.map(cell => {
  const assertions = cell.assertions.filter(item => evidence.has(item.class))
  if (assertions.length !== evidence.size) throw new Error(`${cell.source}->${cell.destination} evidence is incomplete`)
  for (const item of assertions) {
    const expected = evidence.get(item.class)
    if (item.fact !== expected[0] || item.source !== expected[1]) throw new Error(`${item.class} is not protocol-derived`)
  }
  return {source:cell.source,destination:cell.destination,assertions}
})
const lifecycle = readFileSync(lifecycleLog, 'utf8').split('\n')
  .filter(line => line.startsWith('T099_LIFECYCLE='))
  .map(line => JSON.parse(line.slice('T099_LIFECYCLE='.length)))
const requiredCases = new Set(['caller-cancel','provider-disposal','hard-interrupt-peer','harness-consumer-cancel','terminal-race'])
for (const item of lifecycle) {
  if (!requiredCases.delete(item.case)) throw new Error(`unexpected or duplicate T099 lifecycle case ${item.case}`)
  if (item.terminalZero !== true) throw new Error(`${item.case} did not reach terminal zero`)
  if (item.case === 'caller-cancel' && (item.coreRetainedAfterCallerCancel !== true || item.providerStateBeforeDispose !== 'Active' || item.rootOnly !== true)) throw new Error('caller cancellation receipt differs')
  if (item.case === 'provider-disposal' && (item.error?.kind !== 'stale-occurrence' || item.error.code !== 'cordis.test.generated.echo' || item.stage !== 'postcommit-provider-disposal' || item.terminalOutcome !== 'provider-disposed-and-sender-joined' || item.rootOnly !== true)) throw new Error('provider disposal receipt differs')
  if (item.case === 'hard-interrupt-peer' && (item.error?.kind !== 'provider-panicked' || item.error.code !== 'cordis/core/provider-panicked' || item.error.message !== 'Wasm portable provider failed: Trap: wasm trap: interrupt' || item.stage !== 'postcommit-provider-hard-interrupt' || item.terminalOutcome !== 'provider-hard-interrupted-and-sender-joined' || item.healthyPeer !== true || item.providerState !== 'Disposed' || item.rootOnly !== true)) throw new Error('hard interrupt receipt differs')
  if (item.case === 'harness-consumer-cancel' && (item.error?.kind !== 'provider' || item.error.code !== 'capability/matrix-stream-receive' || item.stage !== 'postcommit-harness-shutdown' || item.terminalOutcome !== 'consumer-receive-cancelled-and-members-joined' || item.memberCount !== 3 || item.healthyPeer !== true || item.rootOnly !== true)) throw new Error('Harness cancellation receipt differs')
  if (item.case === 'terminal-race' && (item.winner !== 'provider-dispose' || item.winnerCount !== 1 || item.contenderCount !== 2 || item.loser !== 'caller-cancel' || item.loserOutcome !== 'joined-same-barrier' || item.providerDisposalJoined !== true)) throw new Error('terminal-race receipt differs')
}
if (requiredCases.size) throw new Error(`missing T099 lifecycle cases: ${[...requiredCases].join(', ')}`)
const provenanceLine = readFileSync(provenanceLog, 'utf8').split('\n').find(line => line.startsWith('T098_RECEIPT='))
if (!provenanceLine) throw new Error('T098 provenance receipt is absent')
const provenance = JSON.parse(provenanceLine.slice('T098_RECEIPT='.length))
const hash = path => createHash('sha256').update(readFileSync(path)).digest('hex')
const identity = path => ({path,sha256:hash(path)})
const schema = 'crates/cordis-executor/fixtures/portable/contracts.schema.mjs'
const echoGenerator = 'crates/cordis-js-exact-prototype/scripts/generate-portable-echo.mjs'
const witGenerator = 'crates/cordis-wasm-prototype/scripts/generate-portable-abi-wit.mjs'
const wasmGenerator = 'crates/cordis-wasm-prototype/scripts/generate-portable-echo-wasm.mjs'
const eventGenerator = 'crates/cordis-executor/scripts/generate-portable-event.mjs'
const echoContract = 'crates/cordis-js-exact-prototype/fixtures/portable/echo.contract.json'
const lookupContract = 'crates/cordis-executor/fixtures/portable/lookup.event.json'
const wit = 'crates/cordis-wasm-prototype/wit/world.wit'
const rustBinding = 'crates/cordis-js-exact-prototype/fixtures/portable/generated_echo.rs'
const v8Binding = 'crates/cordis-js-exact-prototype/fixtures/portable/generated-echo.mjs'
const component = 'crates/cordis-wasm-prototype/tests/fixtures/rust-guest.component.wasm'
const guestInputs = [
  'crates/cordis-wasm-prototype/fixtures/rust-guest/Cargo.lock',
  'crates/cordis-wasm-prototype/fixtures/rust-guest/Cargo.toml',
  'crates/cordis-wasm-prototype/fixtures/rust-guest/src/generated_echo.rs',
  'crates/cordis-wasm-prototype/fixtures/rust-guest/src/generated_lookup_event.rs',
  'crates/cordis-wasm-prototype/fixtures/rust-guest/src/lib.rs',
]
const expectedProvenance = {
  ticket:'T098',authority:'core-capability-occurrences',
  contract:identity(echoContract),
  bindings:{
    rust:{...identity(rustBinding),generator:`node ${echoGenerator} --check`,sourceChain:[schema,echoGenerator,rustBinding].map(identity)},
    v8:{...identity(v8Binding),generator:`node ${echoGenerator} --check`,sourceChain:[schema,echoGenerator,v8Binding].map(identity)},
    wasm:{...identity(component),generator:'bash scripts/build-component-fixtures.sh rust --verify',sourceChain:[schema,echoGenerator,echoContract,witGenerator,wit,wasmGenerator,eventGenerator,lookupContract,'scripts/build-component-fixtures.sh',...guestInputs,component].map(identity)},
    wit:{...identity(wit),generator:`node ${witGenerator} --check`,sourceChain:[schema,witGenerator,wit].map(identity)},
  },
  componentBuild:{script:'scripts/build-component-fixtures.sh',sha256:hash('scripts/build-component-fixtures.sh'),nixpkgs:'d4f25a3e562008648d45bcf2d70bcc7422cad84e',narHash:'sha256-x9sADJvoVG0L6RejZB+/BB4YiGZFBZrfTlhF4uBq1tQ='},
  cells: matrix.cells.map(cell => ({
    source:cell.source,
    destination:cell.destination,
    facts:cell.assertions.filter(item => new Set([
      'happy','owner-transfer','borrow','record-variant-bytes','callback','future-operation',
      'stream-backpressure','two-item-ordering','typed-refusal','rollback','harness-shutdown',
      'stale-authority','terminal-zero',
    ]).has(item.class)),
  })),
  matrix:matrix.matrix,
  protocolFacts:{
    owner:{class:'owner-transfer',fact:'destination-trigger-retained-owner',source:'destination-owner-commit',cells:9},
    borrow:{class:'borrow',fact:'destination-invoked-retained-borrow',source:'destination-borrow-call',cells:9},
    resource:[
      {class:'owner-transfer',fact:'destination-trigger-retained-owner',source:'destination-owner-commit',cells:9},
      {class:'stale-authority',fact:'old-owner-release-typed-refusal',source:'core-old-owner-control',cells:9},
    ],
    future:{class:'future-operation',fact:'callback-operation-awaited',source:'capability-operation-settlement',cells:9},
    stream:[
      {class:'stream-backpressure',fact:'sender-pending-at-zero-credit-checkpoint',source:'source-core-checkpoint',cells:9},
      {class:'two-item-ordering',fact:'receiver-observed-two-items-in-order',source:'source-receiver-sequence',cells:9},
    ],
    callback:{class:'callback',fact:'source-generation-ledger-has-one-exact-borrow-entry',source:'source-generation-callback-ledger',cells:9},
    next:{test:'native_around_uses_one_core_owned_single_use_next_capability',result:'passed',fact:'core-owned-single-use-next'},
  },
}
if (JSON.stringify(provenance) !== JSON.stringify(expectedProvenance)) throw new Error('T099 embedded full T098 provenance differs')
console.log(`T099_RECEIPT=${JSON.stringify({ticket:'T099',authority:'core-capability-occurrences',provenance,cells,lifecycle,matrix:matrix.matrix})}`)
