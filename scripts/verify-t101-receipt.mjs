import fs from 'node:fs'
import path from 'node:path'

const out = process.argv[2]
if (!out) throw new Error('usage: verify-t101-receipt.mjs <run-directory>')

const parsePrefixed = ticket => {
  const prefix = `${ticket}_RECEIPT=`
  const lines = fs.readFileSync(path.join(out, `${ticket}.log`), 'utf8').split('\n')
  const matches = lines.filter(line => line.startsWith(prefix))
  if (matches.length !== 1) throw new Error(`${ticket} must emit exactly one structured receipt`)
  const receipt = JSON.parse(matches[0].slice(prefix.length))
  if (receipt.ticket !== ticket) throw new Error(`${ticket} receipt identity differs`)
  return receipt
}
const assert = (condition, message) => {
  if (!condition) throw new Error(message)
}
const exactKeys = (value, keys, label) => {
  assert(JSON.stringify(Object.keys(value)) === JSON.stringify(keys), `${label} keys differ`)
}
const exact = (actual, expected, label) => {
  assert(JSON.stringify(actual) === JSON.stringify(expected), `${label} differs`)
}
const rejects = check => {
  try {
    check()
    return false
  } catch {
    return true
  }
}

const t093 = JSON.parse(fs.readFileSync(path.join(out, 'T093.receipt.json'), 'utf8'))
const t094 = parsePrefixed('T094')
const t095 = parsePrefixed('T095')
const t096 = parsePrefixed('T096')
const t097 = parsePrefixed('T097')
const t098 = parsePrefixed('T098')
const t099 = parsePrefixed('T099')
const t100 = parsePrefixed('T100')

assert(t093.ticket === 'T093' && t093.schemaVersion === 'cordis.portable.contracts/1', 'T093 schema receipt differs')
assert(JSON.stringify(t093.valueKinds) === JSON.stringify(['record', 'variant', 'bytes']), 'T093 value vocabulary differs')
assert(JSON.stringify(t093.shapes) === JSON.stringify([
  'service', 'event', 'next', 'owner', 'borrow', 'resource', 'future', 'stream', 'callback-ledger',
]), 'T093 generated shape inventory differs')
for (const receipt of [t094, t095, t096]) {
  assert(receipt.authority === 'core-service-event-stores', `${receipt.ticket} bypassed Core Service/Event authority`)
  assert(receipt.terminalFibers === 1, `${receipt.ticket} did not return to the root Fiber`)
  assert(receipt.terminalServices === 0, `${receipt.ticket} retained Services`)
}
assert(t097.authority === 'core-service-event-stores', 'T097 bypassed Core Service/Event authority')
assert(t097.terminal.fibers === 1 && t097.terminal.services === 0, 'T097 Core terminal ledger differs')
assert(t094.terminalV8Instances === 0 && t094.terminalV8Threads === 0, 'T094 V8 terminal ledger differs')
assert(t095.terminalV8Instances === 0 && t095.terminalV8Threads === 0, 'T095 V8 terminal ledger differs')
const wasmZero = { stores: 0, instances: 0, futures: 0, streams: 0, handles: 0, resources: 0, waterfallSuspensions: 0 }
exact(t096.terminalWasm, wasmZero, 'T096 Wasm terminal ledger')
exact(t097.terminal.wasm, wasmZero, 'T097 Wasm terminal ledger')
assert(t097.terminal.v8Actor === 'closed' && ['v8Instances', 'v8Callbacks', 'v8Registrations',
  'v8ForeignContexts', 'v8IsolateHandles', 'v8Threads'].every(key => t097.terminal[key] === 0),
  'T097 V8 terminal ledger differs')

const serviceEventDirections = [
  {direction:'rust->javascript',service:t094.serviceResponse,event:t094.eventQueryResult,
    providerError:t094.providerError,stale:t094.staleOccurrence},
  {direction:'javascript->rust',service:t095.serviceResponse,event:t095.eventQueryResult,
    providerError:t095.providerError,eventError:t095.eventError,stale:t095.staleOccurrence,replacement:t095.replacement},
  {direction:'rust->wasm',service:t096.forward.service,event:t096.forward.event,
    providerError:t096.forward.serviceError,eventError:t096.forward.eventError,stale:t096.forward.staleOccurrence},
  {direction:'wasm->rust',service:t096.reverse.service,event:t096.reverse.event,
    providerError:t096.reverse.serviceError,eventError:t096.reverse.eventError,
    stale:t096.reverse.staleOccurrence,replacement:{service:t096.reverse.replacementService,event:t096.reverse.replacementEvent}},
  {direction:'javascript->wasm',service:t097.forward.service,event:t097.forward.event,
    providerError:t097.forward.serviceError,eventError:t097.forward.eventError,stale:t097.forward.staleOccurrence},
  {direction:'wasm->javascript',service:t097.reverse.service,event:t097.reverse.event,
    providerError:t097.reverse.serviceError,eventError:t097.reverse.eventError,stale:t097.reverse.staleOccurrence},
]
const expectedServiceEventDirections = [
  {direction:'rust->javascript',service:{text:'v8!',bytes:[3,2,1]},event:'native:v8',
    providerError:{name:'PortableServiceError',kind:'provider',code:'echo/rejected',message:'domain request rejected'},
    stale:{name:'PortableServiceError',kind:'staleOccurrence',service:'cordis.test.generated.echo'}},
  {direction:'javascript->rust',service:{text:'rust:primary',bytes:[3,2,1]},event:'v8:rust',
    providerError:{kind:'provider',code:'echo/rejected',message:'domain request rejected by primary'},
    eventError:{kind:'returnedError',code:'lookup/v8-refused',message:'V8 responder refused the lookup'},
    stale:{kind:'staleOccurrence',service:'cordis.test.generated.echo'},
    replacement:{service:'fresh:replacement',event:'v8:replacement'}},
  {direction:'rust->wasm',service:{text:'from-wasm!',bytes:[3,2,1]},event:'from-wasm-event:native',
    providerError:'provider:echo/refused:requested Component domain failure',
    eventError:{kind:'returned-error',code:'lookup/native-refused',message:'native responder refused the lookup'},
    stale:'portable:stale-occurrence'},
  {direction:'wasm->rust',service:{text:'from-native!',bytes:[3,2,1]},event:'from-native:wasm',
    providerError:{kind:'provider',code:'echo/wasm-refused',message:'requested Wasm provider failure'},
    eventError:{kind:'returnedError',code:'lookup/wasm-refused',message:'Wasm responder refused the lookup'},
    stale:{kind:'staleOccurrence',service:'cordis.test.generated.echo'},
    replacement:{service:{text:'fresh!',bytes:[8,7]},event:'replacement:wasm'}},
  {direction:'javascript->wasm',service:{text:'from-wasm:primary',bytes:[3,2,1]},event:'v8:from-wasm-event',
    providerError:'provider:echo/rejected:domain request rejected by primary',
    eventError:{kind:'returned-error',code:'lookup/v8-refused',message:'V8 responder refused the lookup'},
    stale:'portable:stale-occurrence'},
  {direction:'wasm->javascript',service:{text:'v8!',bytes:[3,2,1]},event:'v8:wasm',
    providerError:{name:'PortableServiceError',kind:'provider',code:'echo/wasm-refused',message:'requested Wasm provider failure'},
    eventError:{name:'PortableEventError',kind:'listenerDomain',code:'lookup/wasm-refused',
      message:'Wasm responder refused the lookup',diagnostic:'lookup/wasm-refused: Wasm responder refused the lookup',receipt:1},
    stale:{name:'PortableServiceError',kind:'staleOccurrence',service:'cordis.test.generated.echo'}},
]
exact(serviceEventDirections, expectedServiceEventDirections, 'T094-T097 Service/Event direction facts')
const directionDecoy = structuredClone(serviceEventDirections)
directionDecoy[0].direction = 'rust->decoy'
assert(rejects(() => exact(directionDecoy, expectedServiceEventDirections, 'direction decoy')),
  'T101 direction validation accepts an equal-count decoy')

for (const receipt of [t098, t099]) {
  assert(receipt.authority === 'core-capability-occurrences', `${receipt.ticket} bypassed Core capability authority`)
  assert(receipt.cells.length === 9, `${receipt.ticket} capability matrix is incomplete`)
  assert(receipt.matrix.length === 2 && receipt.matrix.every(item => item.passed === true),
    `${receipt.ticket} matrix terminal facts differ`)
}
assert(t099.lifecycle.length === 5, 'T099 lifecycle/backpressure inventory differs')
const capabilityFacts = t098.protocolFacts
const expectedCapabilityFacts = {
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
}
exact(capabilityFacts, expectedCapabilityFacts, 'T098 owner/borrow/resource/future/stream/callback/Next facts')
const capabilityDeletion = structuredClone(capabilityFacts)
delete capabilityDeletion.callback
assert(rejects(() => exact(capabilityDeletion, expectedCapabilityFacts, 'capability deletion')),
  'T101 capability validation accepts a missing callback fact')
const capabilityDecoy = structuredClone(capabilityFacts)
capabilityDecoy.next.fact = 'arbitrary-next-with-the-same-count'
assert(rejects(() => exact(capabilityDecoy, expectedCapabilityFacts, 'capability decoy')),
  'T101 capability validation accepts an arbitrary Next fact')
const lifecycleCases = t099.lifecycle
const expectedLifecycleCases = [
  {case:'provider-disposal',error:{kind:'stale-occurrence',code:'cordis.test.generated.echo',message:'exact occurrence is stale'},
    stage:'postcommit-provider-disposal',terminalOutcome:'provider-disposed-and-sender-joined',terminalZero:true,rootOnly:true},
  {case:'hard-interrupt-peer',error:{kind:'provider-panicked',code:'cordis/core/provider-panicked',
    message:'Wasm portable provider failed: Trap: wasm trap: interrupt'},stage:'postcommit-provider-hard-interrupt',
    terminalOutcome:'provider-hard-interrupted-and-sender-joined',healthyPeer:true,providerState:'Disposed',terminalZero:true,rootOnly:true},
  {case:'caller-cancel',coreRetainedAfterCallerCancel:true,providerStateBeforeDispose:'Active',terminalZero:true,rootOnly:true},
  {case:'harness-consumer-cancel',error:{kind:'provider',code:'capability/matrix-stream-receive',
    message:'Error::StaleGeneration("the current Context generation is closed")'},stage:'postcommit-harness-shutdown',
    terminalOutcome:'consumer-receive-cancelled-and-members-joined',memberCount:3,healthyPeer:true,terminalZero:true,rootOnly:true},
  {case:'terminal-race',winner:'provider-dispose',winnerCount:1,contenderCount:2,loser:'caller-cancel',
    loserOutcome:'joined-same-barrier',providerDisposalJoined:true,terminalZero:true},
]
exact(lifecycleCases, expectedLifecycleCases, 'T099 lifecycle facts')
const lifecycleDecoy = structuredClone(lifecycleCases)
lifecycleDecoy[0].case = 'same-count-decoy'
assert(rejects(() => exact(lifecycleDecoy, expectedLifecycleCases, 'lifecycle decoy')),
  'T101 lifecycle validation accepts an arbitrary same-count case')

exactKeys(t100, ['ticket', 'authority', 'cells', 'core'], 'T100 receipt')
assert(t100.authority === 'core-service-store' && t100.cells.length === 9, 'T100 matrix authority/inventory differs')
const languages = ['rust', 'javascript', 'wasm']
const pairs = t100.cells.map(cell => `${cell.provider}->${cell.consumer}`)
assert(JSON.stringify(pairs) === JSON.stringify(languages.flatMap(provider => languages.map(consumer => `${provider}->${consumer}`))),
  'T100 provider/consumer matrix order differs')
for (const cell of t100.cells) {
  assert(cell.mismatch.stage === 'contract-lookup' && cell.mismatch.kind === 'contractMismatch',
    `T100 mismatch moved past lookup for ${cell.provider}->${cell.consumer}`)
  assert(cell.stale.stage === 'retained-reference-invoke' && cell.stale.kind === 'staleOccurrence' &&
    cell.stale.replacementOccurrenceDistinct === true,
  `T100 stale reference rebound for ${cell.provider}->${cell.consumer}`)
  assert(cell.terminal.fibers === 'zero' && cell.terminal.adapter === 'zero',
    `T100 cell terminal ledger differs for ${cell.provider}->${cell.consumer}`)
}
assert(JSON.stringify(t100.core) === JSON.stringify({services: 'zero', fibers: 'root-only'}), 'T100 Core terminal state differs')

const expectedChecks = ['T093', 'T094', 'T095', 'T096', 'T097', 'T098', 'T099', 'T100']
const receipt = {
  ticket: 'T101',
  authority: 'one-core-service-event-capability-graph',
  checks: expectedChecks.map(ticket => ({ticket, result: 'passed'})),
  contract: {
    version: t093.schemaVersion,
    valueKinds: t093.valueKinds,
    shapes: t093.shapes,
    schemaSha256: t093.hashes['crates/cordis-executor/fixtures/portable/contracts.schema.mjs'],
    worldSha256: t093.hashes['crates/cordis-wasm-prototype/wit/world.wit'],
    componentSha256: t093.hashes['crates/cordis-wasm-prototype/tests/fixtures/rust-guest.component.wasm'],
  },
  matrix: {
    providers: languages,
    consumers: languages,
    cells: pairs,
    sharedAssertion: 'portable_matrix_t106',
  },
  coverage: {
    serviceEventDirections,
    capabilityCells: 9,
    capabilityFacts,
    lifecycleCases,
    refusal: t100.cells.map(cell => ({cell:`${cell.provider}->${cell.consumer}`,
      mismatch:cell.mismatch.kind,stale:cell.stale.kind})),
  },
  terminal: {
    coreServices: 'zero',
    coreFibers: 'root-only',
    capabilityCells: 'zero',
    v8: 'closed-zero',
    wasm: 'zero',
  },
  deviations: [
    'prototype adapters remain behind unsupported experimental seams',
    'official WASIp2 exposes no subprocess host interface',
  ],
  stopConditions: [
    'any T093-T100 verifier fails or is removed',
    'canonical schema, generated binding, WIT, or Component provenance drifts',
    'any provider-consumer cell leaves the shared assertion harness',
    'mismatch performs value or callback work, or a stale reference rebinds',
    'resource, future, stream, actor, Store, Service, Event, Fiber, or capability state remains live',
    'implementation requires JSON, name-only routing, bare cross-engine handles, shadow authority, policy, budget, or compatibility patching',
  ],
}
assert(JSON.stringify(receipt.checks.map(item => item.ticket)) === JSON.stringify(expectedChecks), 'T101 check inventory differs')
console.log(`T101_RECEIPT=${JSON.stringify(receipt)}`)
