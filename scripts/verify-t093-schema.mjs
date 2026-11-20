import { createHash } from 'node:crypto'
import { mkdir, readFile, writeFile } from 'node:fs/promises'
import { echoContract, lookupEvents, portableAbi, PORTABLE_SCHEMA_VERSION } from '../crates/cordis-executor/fixtures/portable/contracts.schema.mjs'

const root = new URL('../', import.meta.url)
const requiredValueKinds = ['record', 'variant', 'bytes']
const requiredShapes = ['service', 'event', 'next', 'owner', 'borrow', 'resource', 'future', 'stream', 'callback-ledger']
if (PORTABLE_SCHEMA_VERSION !== 'cordis.portable.contracts/1') throw new Error('wrong canonical schema version')
if (echoContract.request.suffix !== 'bytes' || !echoContract.callbackLedger.response.sequence.record) throw new Error('record/bytes/ledger schema missing')
if (!lookupEvents.events.some(event => event.name === 'cordis.test.lookup')) throw new Error('Event/Next schema missing')
const operations = value => value.declarations.flatMap(item => item.kind === 'func'
  ? [item.name]
  : item.kind === 'resource' ? item.methods.map(method => `${item.name}.${method.name}`) : [])
const errors = value => value.declarations.find(item => item.kind === 'variant' && item.name === 'error')?.cases ?? []
for (const key of ['service', 'event', 'capability']) {
  if (!portableAbi[key]?.declarations?.length || !errors(portableAbi[key]).length) throw new Error(`${key} ABI is incomplete`)
}
for (const operation of ['capability-owner.borrow-reference', 'capability-reference.start',
  'capability-operation.await-result', 'capability-operation.cancel', 'capability-reference.open-stream',
  'capability-stream-sender.send', 'capability-stream-receiver.receive',
  'capability-stream-receiver.grant', 'capability-stream-receiver.close']) {
  if (!operations(portableAbi.capability).includes(operation)) throw new Error(`capability operation missing: ${operation}`)
}

const files = [
  'crates/cordis-executor/fixtures/portable/contracts.schema.mjs',
  'crates/cordis-executor/fixtures/portable/generated_lookup.rs',
  'crates/cordis-js-exact-prototype/fixtures/portable/generated-echo.mjs',
  'crates/cordis-js-exact-prototype/fixtures/portable/generated-lookup.mjs',
  'crates/cordis-js-exact-prototype/fixtures/portable/generated_echo.rs',
  'crates/cordis-wasm-prototype/fixtures/rust-guest/src/generated_echo.rs',
  'crates/cordis-wasm-prototype/fixtures/rust-guest/src/generated_lookup_event.rs',
  'crates/cordis-wasm-prototype/wit/world.wit',
  'crates/cordis-wasm-prototype/tests/fixtures/rust-guest.component.wasm',
]
const hashes = {}
for (const file of files) {
  const bytes = await readFile(new URL(file, root))
  hashes[file] = createHash('sha256').update(bytes).digest('hex')
}
const wit = await readFile(new URL('crates/cordis-wasm-prototype/wit/world.wit', root), 'utf8')
for (const token of ['record value-packet', 'case-value', 'bytes(list<u8>)', 'resource continuation',
  'resource capability-owner', 'resource capability-operation', 'resource capability-stream-sender',
  'resource capability-stream-receiver']) {
  if (!wit.includes(token)) throw new Error(`WIT shape missing: ${token}`)
}
for (const artifact of files.filter(file => /generated/.test(file))) {
  const text = await readFile(new URL(artifact, root), 'utf8')
  if (!text.includes('1.0.0')) throw new Error(`generated version missing: ${artifact}`)
}

const receipt = {
  ticket: 'T093', schemaVersion: PORTABLE_SCHEMA_VERSION,
  valueKinds: requiredValueKinds, shapes: requiredShapes,
  abi: {
    serviceOperations: operations(portableAbi.service),
    eventOperations: operations(portableAbi.event),
    capabilityOperations: operations(portableAbi.capability),
    typedErrors: errors(portableAbi.capability).map(([name, payload]) => ({ name, payload: payload ?? null })),
  },
  hashes,
  invariants: ['exact-coordinate-and-digest', 'malformed-pre-callback-refusal', 'no-json-runtime-bridge',
    'no-shadow-registry', 'no-policy-budget-or-source-patch'],
}
const receiptUrl = process.env.CORDIS_T093_RECEIPT
  ? new URL(process.env.CORDIS_T093_RECEIPT, root)
  : new URL('target/t093/receipt.json', root)
await mkdir(new URL('./', receiptUrl), { recursive: true })
await writeFile(receiptUrl, `${JSON.stringify(receipt, null, 2)}\n`)
console.log(JSON.stringify(receipt))
