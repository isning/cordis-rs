import { createHash } from 'node:crypto'
import { readFile, writeFile } from 'node:fs/promises'
import { fileURLToPath } from 'node:url'
import { echoContract, portableAbi, PORTABLE_SCHEMA_VERSION } from '../../cordis-executor/fixtures/portable/contracts.schema.mjs'

const crate = new URL('../', import.meta.url)
const contractUrl = new URL('../cordis-js-exact-prototype/fixtures/portable/echo.contract.json', crate)
const outputUrl = new URL('fixtures/rust-guest/src/generated_echo.rs', crate)
const source = await readFile(contractUrl)
const contract = structuredClone(echoContract)
const normalize = value => Array.isArray(value) ? value.map(normalize) : value && typeof value === 'object'
  ? Object.fromEntries(Object.keys(value).sort().map(key => [key, normalize(value[key])])) : value
const semanticDigest = (coordinate, shape) => [...createHash('sha256').update(JSON.stringify(normalize({
  schemaVersion: PORTABLE_SCHEMA_VERSION,
  coordinate: { namespace: coordinate.namespace, package: coordinate.package, interface: coordinate.interface, version: coordinate.version },
  shape,
}))).digest()]

const supported = new Set(['string', 'bytes'])
function fields(value, side) {
  const entries = Object.entries(value ?? {})
  if (!entries.length || entries.some(([name, type]) => !name || !supported.has(type))) {
    throw new TypeError(`${side} must be a non-empty string/bytes record`)
  }
  return entries
}

const q = JSON.stringify
const node = (name, type) => type === 'string'
  ? `ValueNode::Text(${name}.into())`
  : `ValueNode::Bytes(${name}.to_vec())`
const pattern = (name, type) => type === 'string'
  ? `ValueNode::Text(${name})`
  : `ValueNode::Bytes(${name})`

function capabilities(value) {
  const expected = ['owner', 'borrow', 'stream']
  if (!value || Object.keys(value).join(',') !== expected.join(',')) {
    throw new TypeError('capabilities must declare owner, borrow, and stream in canonical order')
  }
  return expected.map(name => {
    const item = value[name]
    if (!item?.service || !item?.namespace || !item?.package || !item?.interface || !item?.version || item.abi !== 'capability') {
      throw new TypeError(`capabilities.${name} is invalid`)
    }
    return [name, item]
  })
}

function service(value, label) {
  if (!value?.service || !value?.namespace || !value?.package || !value?.interface || !value?.version) {
    throw new TypeError(`${label} is invalid`)
  }
  return value
}

function callbackLedgerService(value) {
  const item = service(value, 'callbackLedger')
  const expected = JSON.stringify({
    request: { sourceIdentity: 'string' },
    response: { sequence: { record: {
      sourceIdentity: 'string', endpointRole: 'string', invocationIdentity: 'string', ordinal: 'u64',
    } } },
  })
  if (JSON.stringify({ request: item.request, response: item.response }) !== expected) {
    throw new TypeError('callbackLedger must declare the canonical typed ledger query')
  }
  return item
}

function matrixPayload(value) {
  const expected = { variant: { matrix: { record: { text: 'string', bytes: 'bytes' } } } }
  if (JSON.stringify(value) !== JSON.stringify(expected)) {
    throw new TypeError('matrixPayload must declare the canonical record/variant/bytes shape')
  }
}

function streamProtocol(value) {
  const protocol = value?.protocol
  const shape = phase => {
    const item = protocol?.[phase]
    const expected = ['owners', 'borrows', 'senders', 'receivers']
    if (!item || Object.keys(item).join(',') !== expected.join(',') ||
        expected.some(name => !Number.isSafeInteger(item[name]) || item[name] < 0)) {
      throw new TypeError(`streamControl.protocol.${phase} is invalid`)
    }
    return item
  }
  if (protocol?.sourceRetains !== 'receiver' || protocol?.destinationReceives !== 'sender') {
    throw new TypeError('streamControl.protocol requires sourceRetains=receiver and destinationReceives=sender')
  }
  return {
    bootstrap: shape('bootstrap'),
    control: shape('control'),
    destination: shape('destination'),
    sourceRetains: protocol.sourceRetains,
    destinationReceives: protocol.destinationReceives,
  }
}

function render(input, sourceBytes) {
  const request = fields(input.request, 'request')
  const response = fields(input.response, 'response')
  const capabilityContracts = capabilities(input.capabilities).map(([name, value]) => `
pub fn capability_${name}_contract() -> crate::cordis::plugin::portable_capability::Contract {
    crate::cordis::plugin::portable_capability::Contract {
        namespace: ${q(value.namespace)}.into(),
        package_name: ${q(value.package)}.into(),
        interface_name: ${q(value.interface)}.into(),
        exact_version: ${q(value.version)}.into(),
        schema_sha256: vec![${semanticDigest(value, portableAbi.capability).join(', ')}],
    }
}`).join('\n')
  const streamControl = service(input.streamControl, 'streamControl')
  const callbackLedger = callbackLedgerService(input.callbackLedger)
  matrixPayload(input.matrixPayload)
  const protocol = streamProtocol(input.streamControl)
  const digest = semanticDigest(input, { abi: portableAbi.service, request: input.request, response: input.response, matrixPayload: input.matrixPayload })
  const streamDigest = semanticDigest(streamControl, { abi: portableAbi.service, protocol })
  const ledgerDigest = semanticDigest(callbackLedger, { abi: portableAbi.service, request: callbackLedger.request, response: callbackLedger.response })
  return `// Generated by scripts/generate-portable-echo-wasm.mjs. Do not edit.
use crate::cordis::plugin::context::Context;
use crate::cordis::plugin::portable_service::{self, Contract, Error};
use crate::cordis::plugin::types::{ValueNode, ValuePacket};

pub const SERVICE: &str = ${q(input.service)};
pub const STREAM_CONTROL_SERVICE: &str = ${q(streamControl.service)};
pub const CALLBACK_LEDGER_SERVICE: &str = ${q(callbackLedger.service)};

pub fn matrix_payload(text: &str) -> ValuePacket {
    ValuePacket { root: 0, nodes: vec![
        ValueNode::CaseValue(("matrix".into(), Some(1))),
        ValueNode::Fields(vec![("text".into(), 2), ("bytes".into(), 3)]),
        ValueNode::Text(text.into()), ValueNode::Bytes(vec![9, 8, 7]),
    ], resources: vec![] }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamControlPhase { Bootstrap, Control, Destination }

pub fn stream_control_phase(owners: usize, borrows: usize, senders: usize, receivers: usize) -> Result<StreamControlPhase, &'static str> {
    match (owners, borrows, senders, receivers) {
        (${protocol.bootstrap.owners}, ${protocol.bootstrap.borrows}, ${protocol.bootstrap.senders}, ${protocol.bootstrap.receivers}) => Ok(StreamControlPhase::Bootstrap),
        (${protocol.control.owners}, ${protocol.control.borrows}, ${protocol.control.senders}, ${protocol.control.receivers}) => Ok(StreamControlPhase::Control),
        (${protocol.destination.owners}, ${protocol.destination.borrows}, ${protocol.destination.senders}, ${protocol.destination.receivers}) => Ok(StreamControlPhase::Destination),
        _ => Err("generated stream-control claim shape mismatch"),
    }
}

pub const STREAM_SOURCE_RETAINS: &str = ${q(protocol.sourceRetains)};
pub const STREAM_DESTINATION_RECEIVES: &str = ${q(protocol.destinationReceives)};

pub struct StreamControlHalves {
    pub source: crate::cordis::plugin::portable_capability::CapabilityStreamReceiver,
    pub destination: crate::cordis::plugin::portable_capability::CapabilityStreamSender,
}

pub fn assign_stream_control_halves(
    sender: crate::cordis::plugin::portable_capability::CapabilityStreamSender,
    receiver: crate::cordis::plugin::portable_capability::CapabilityStreamReceiver,
) -> StreamControlHalves {
    StreamControlHalves { source: receiver, destination: sender }
}

pub fn contract() -> Contract {
    Contract {
        namespace: ${q(input.namespace)}.into(),
        package_name: ${q(input.package)}.into(),
        interface_name: ${q(input.interface)}.into(),
        exact_version: ${q(input.version)}.into(),
        schema_sha256: vec![${digest.join(', ')}],
    }
}

pub fn provide(ctx: &Context, callback: u32) -> Result<(), Error> {
    portable_service::provide(ctx, SERVICE, &contract(), callback)
}

pub fn stream_control_contract() -> Contract {
    Contract {
        namespace: ${q(streamControl.namespace)}.into(),
        package_name: ${q(streamControl.package)}.into(),
        interface_name: ${q(streamControl.interface)}.into(),
        exact_version: ${q(streamControl.version)}.into(),
        schema_sha256: vec![${streamDigest.join(', ')}],
    }
}

pub fn provide_stream_control(ctx: &Context, callback: u32) -> Result<(), Error> {
    portable_service::provide(ctx, STREAM_CONTROL_SERVICE, &stream_control_contract(), callback)
}

pub fn resolve_stream_control(ctx: &Context) -> Result<portable_service::ServiceReference, Error> {
    portable_service::resolve(ctx, STREAM_CONTROL_SERVICE, &stream_control_contract())
}

pub fn callback_ledger_contract() -> Contract {
    Contract {
        namespace: ${q(callbackLedger.namespace)}.into(),
        package_name: ${q(callbackLedger.package)}.into(),
        interface_name: ${q(callbackLedger.interface)}.into(),
        exact_version: ${q(callbackLedger.version)}.into(),
        schema_sha256: vec![${ledgerDigest.join(', ')}],
    }
}

pub fn provide_callback_ledger(ctx: &Context, callback: u32) -> Result<(), Error> {
    portable_service::provide(ctx, CALLBACK_LEDGER_SERVICE, &callback_ledger_contract(), callback)
}

pub fn resolve_callback_ledger(ctx: &Context) -> Result<portable_service::ServiceReference, Error> {
    portable_service::resolve(ctx, CALLBACK_LEDGER_SERVICE, &callback_ledger_contract())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CallbackLedgerEntry {
    pub source_identity: String,
    pub endpoint_role: String,
    pub invocation_identity: String,
    pub ordinal: u64,
}

pub fn callback_ledger_request(source_identity: &str) -> ValuePacket {
    ValuePacket { root: 0, nodes: vec![
        ValueNode::Fields(vec![("sourceIdentity".into(), 1)]),
        ValueNode::Text(source_identity.into()),
    ], resources: vec![] }
}

pub fn decode_callback_ledger_request(packet: ValuePacket) -> Result<String, String> {
    match packet.nodes.as_slice() {
        [ValueNode::Fields(fields), ValueNode::Text(source_identity)]
            if packet.root == 0 && fields == &vec![("sourceIdentity".into(), 1)] => Ok(source_identity.clone()),
        _ => Err("callback ledger request shape mismatch".into()),
    }
}

pub fn callback_ledger_response(entries: &[CallbackLedgerEntry]) -> ValuePacket {
    let mut nodes = vec![ValueNode::Sequence(Vec::new())];
    for entry in entries {
        let record = u32::try_from(nodes.len()).unwrap();
        if let ValueNode::Sequence(items) = &mut nodes[0] { items.push(record); }
        nodes.push(ValueNode::Fields(vec![
            ("sourceIdentity".into(), record + 1), ("endpointRole".into(), record + 2),
            ("invocationIdentity".into(), record + 3), ("ordinal".into(), record + 4),
        ]));
        nodes.push(ValueNode::Text(entry.source_identity.clone()));
        nodes.push(ValueNode::Text(entry.endpoint_role.clone()));
        nodes.push(ValueNode::Text(entry.invocation_identity.clone()));
        nodes.push(ValueNode::Unsigned(entry.ordinal));
    }
    ValuePacket { root: 0, nodes, resources: vec![] }
}

pub fn decode_callback_ledger_response(packet: ValuePacket) -> Result<Vec<CallbackLedgerEntry>, String> {
    let ValueNode::Sequence(indices) = packet.nodes.get(packet.root as usize)
        .ok_or_else(|| "callback ledger response root missing".to_string())? else {
        return Err("callback ledger response root mismatch".into());
    };
    let mut entries = Vec::with_capacity(indices.len());
    for index in indices {
        let base = *index as usize;
        match packet.nodes.get(base..base + 5) {
            Some([ValueNode::Fields(fields), ValueNode::Text(source_identity), ValueNode::Text(endpoint_role),
                ValueNode::Text(invocation_identity), ValueNode::Unsigned(ordinal)]) if fields == &vec![
                    ("sourceIdentity".into(), *index + 1), ("endpointRole".into(), *index + 2),
                    ("invocationIdentity".into(), *index + 3), ("ordinal".into(), *index + 4),
                ] => entries.push(CallbackLedgerEntry { source_identity: source_identity.clone(),
                    endpoint_role: endpoint_role.clone(), invocation_identity: invocation_identity.clone(), ordinal: *ordinal }),
            _ => return Err("callback ledger entry shape mismatch".into()),
        }
    }
    Ok(entries)
}

pub fn request(${request.map(([name, type]) => `${name}: ${type === 'string' ? '&str' : '&[u8]'}`).join(', ')}) -> ValuePacket {
    ValuePacket {
        root: 0,
        nodes: vec![
            ValueNode::Fields(vec![${request.map(([name], index) => `(${q(name)}.into(), ${index + 1})`).join(', ')}]),
            ${request.map(([name, type]) => node(name, type)).join(',\n            ')},
        ],
        resources: vec![],
    }
}

pub fn decode_request(packet: ValuePacket) -> Result<(${request.map(([, type]) => type === 'string' ? 'String' : 'Vec<u8>').join(', ')}), String> {
    match packet.nodes.as_slice() {
        [
            ValueNode::Fields(fields),
            ${request.map(([name, type]) => pattern(name, type)).join(',\n            ')},
        ] if packet.root == 0 && fields == &vec![${request.map(([name], index) => `(${q(name)}.into(), ${index + 1})`).join(', ')}] =>
            Ok((${request.map(([name]) => `${name}.clone()`).join(', ')})),
        _ => Err("portable echo request shape mismatch".into()),
    }
}

pub fn response(${response.map(([name, type]) => `${name}: ${type === 'string' ? '&str' : '&[u8]'}`).join(', ')}) -> ValuePacket {
    ValuePacket {
        root: 0,
        nodes: vec![
            ValueNode::Fields(vec![${response.map(([name], index) => `(${q(name)}.into(), ${index + 1})`).join(', ')}]),
            ${response.map(([name, type]) => node(name, type)).join(',\n            ')},
        ],
        resources: vec![],
    }
}

pub fn decode_response(packet: ValuePacket) -> Result<(${response.map(([, type]) => type === 'string' ? 'String' : 'Vec<u8>').join(', ')}), String> {
    match packet.nodes.as_slice() {
        [
            ValueNode::Fields(fields),
            ${response.map(([name, type]) => pattern(name, type)).join(',\n            ')},
        ] if packet.root == 0 && fields == &vec![${response.map(([name], index) => `(${q(name)}.into(), ${index + 1})`).join(', ')}] =>
            Ok((${response.map(([name]) => `${name}.clone()`).join(', ')})),
        _ => Err("portable echo response shape mismatch".into()),
    }
}
${capabilityContracts}
`
}

const output = render(contract, source)
const changed = structuredClone(contract)
changed.request.text = 'bytes'
const changedSource = Buffer.from(JSON.stringify(changed))
const stripDigest = value => value.replace(/schema_sha256: vec!\[[^\n]+/, '')
if (stripDigest(render(changed, changedSource)) === stripDigest(output)) {
  throw new Error('request schema does not affect the generated Wasm codec')
}
const changedCapability = structuredClone(contract)
changedCapability.capabilities.stream.interface = 'changed-stream'
if (stripDigest(render(changedCapability, source)) === stripDigest(output)) {
  throw new Error('capability schema does not affect the generated Wasm binding')
}
const changedControl = structuredClone(contract)
changedControl.streamControl.interface = 'changed-stream-control'
if (stripDigest(render(changedControl, source)) === stripDigest(output)) {
  throw new Error('stream-control schema does not affect the generated Wasm binding')
}
const changedLedger = structuredClone(contract)
changedLedger.callbackLedger.interface = 'changed-callback-ledger'
if (stripDigest(render(changedLedger, source)) === stripDigest(output)) {
  throw new Error('callback-ledger schema does not affect the generated Wasm binding')
}
const invalidLedgerShape = structuredClone(contract)
invalidLedgerShape.callbackLedger.response.sequence.record.ordinal = 'string'
try {
  render(invalidLedgerShape, source)
  throw new Error('callback-ledger shape mutation was accepted')
} catch (error) {
  if (error.message === 'callback-ledger shape mutation was accepted') throw error
}
const invalidMatrixPayload = structuredClone(contract)
invalidMatrixPayload.matrixPayload.variant.matrix.record.bytes = 'string'
try {
  render(invalidMatrixPayload, source)
  throw new Error('matrix payload shape mutation was accepted')
} catch (error) {
  if (error.message === 'matrix payload shape mutation was accepted') throw error
}
for (const mutate of [
  value => { value.streamControl.protocol.destination.owners += 1 },
  value => { value.streamControl.protocol.destination.borrows += 1 },
  value => { value.streamControl.protocol.destination.senders += 1 },
]) {
  const changedProtocol = structuredClone(contract)
  mutate(changedProtocol)
  if (stripDigest(render(changedProtocol, source)) === stripDigest(output)) {
    throw new Error('stream-control protocol semantics do not affect the generated Wasm binding')
  }
}
for (const mutate of [
  value => { value.streamControl.protocol.sourceRetains = 'sender' },
  value => { value.streamControl.protocol.destinationReceives = 'receiver' },
]) {
  const invalidProtocol = structuredClone(contract)
  mutate(invalidProtocol)
  try {
    render(invalidProtocol, source)
    throw new Error('non-canonical stream-half roles were accepted')
  } catch (error) {
    if (!String(error.message).includes('requires sourceRetains=receiver')) throw error
  }
}

if (process.argv.includes('--check')) {
  const existing = await readFile(outputUrl, 'utf8')
  if (existing !== output) {
    console.error(`${fileURLToPath(outputUrl)} is stale`)
    process.exitCode = 1
  }
} else {
  await writeFile(outputUrl, output)
}
