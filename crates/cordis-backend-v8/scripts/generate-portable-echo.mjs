import { createHash } from 'node:crypto'
import { spawnSync } from 'node:child_process'
import { readFile, writeFile } from 'node:fs/promises'
import { fileURLToPath } from 'node:url'
import { echoContract, portableAbi, PORTABLE_SCHEMA_VERSION } from '../../cordis-foreign/fixtures/portable/contracts.schema.mjs'

const args = process.argv.slice(2)
const check = args.length === 1 && args[0] === '--check'
if (args.length !== 0 && !check) throw new Error('usage: node generate-portable-echo.mjs [--check]')

const root = new URL('../', import.meta.url)
const sourceUrl = new URL('fixtures/portable/echo.contract.json', root)
const jsOutputUrl = new URL('fixtures/portable/generated-echo.mjs', root)
const rustOutputUrl = new URL('fixtures/portable/generated_echo.rs', root)
const contract = structuredClone(echoContract)
const source = Buffer.from(`${JSON.stringify(contract, null, 2)}\n`)
if (PORTABLE_SCHEMA_VERSION !== 'cordis.portable.contracts/1') throw new Error('unsupported portable schema version')
const q = value => JSON.stringify(value)

const normalize = value => Array.isArray(value)
  ? value.map(normalize)
  : value && typeof value === 'object'
    ? Object.fromEntries(Object.keys(value).sort().map(key => [key, normalize(value[key])]))
    : value
const semanticDigest = (coordinate, shape) => [...createHash('sha256').update(JSON.stringify(normalize({
  schemaVersion: PORTABLE_SCHEMA_VERSION,
  coordinate: {
    namespace: coordinate.namespace, package: coordinate.package, interface: coordinate.interface,
    version: coordinate.version,
  },
  shape,
}))).digest()]

const supportedTypes = new Set(['string', 'bytes'])

function capabilities(value) {
  const expected = ['owner', 'borrow', 'stream']
  if (!value || Object.keys(value).join(',') !== expected.join(',')) {
    throw new TypeError('capabilities must declare owner, borrow, and stream in canonical order')
  }
  return Object.fromEntries(expected.map(name => {
    const item = value[name]
    if (!item?.service || !item?.namespace || !item?.package || !item?.interface || !item?.version || item.abi !== 'capability') {
      throw new TypeError(`capabilities.${name} is invalid`)
    }
    return [name, {
      service: item.service,
      namespace: item.namespace,
      package: item.package,
      interface: item.interface,
      version: item.version,
      schemaSha256: semanticDigest(item, portableAbi.capability),
    }]
  }))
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
  return value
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
    return Object.fromEntries(expected.map(name => [name, item[name]]))
  }
  if (protocol?.sourceRetains !== 'receiver' || protocol?.destinationReceives !== 'sender') {
    throw new TypeError('streamControl.protocol requires sourceRetains=receiver and destinationReceives=sender')
  }
  return Object.freeze({
    bootstrap: shape('bootstrap'),
    control: shape('control'),
    destination: shape('destination'),
    sourceRetains: protocol.sourceRetains,
    destinationReceives: protocol.destinationReceives,
  })
}

function fields(value, side) {
  if (!value || typeof value !== 'object' || Array.isArray(value)) {
    throw new TypeError(`${side} must be a record`)
  }
  const entries = Object.entries(value)
  for (const [name, type] of entries) {
    if (!name || !supportedTypes.has(type)) {
      throw new TypeError(`${side}.${name || '<empty>'} has unsupported type ${q(type)}`)
    }
  }
  return entries
}

function rustType(type) {
  return type === 'string' ? 'String' : 'Vec<u8>'
}

function rustNode(type, value) {
  return type === 'string'
    ? `PortableValueNode::Text(${value})`
    : `PortableValueNode::Bytes(${value}.into())`
}

function rustMatch(type, name) {
  const variant = type === 'string' ? 'Text' : 'Bytes'
  return `PortableValueNode::${variant}(${name})`
}

function renderJs(input) {
  const request = fields(input.request, 'request')
  const response = fields(input.response, 'response')
  const capabilityDescriptors = capabilities(input.capabilities)
  const streamControl = service(input.streamControl, 'streamControl')
  const callbackLedger = callbackLedgerService(input.callbackLedger)
  matrixPayload(input.matrixPayload)
  const protocol = streamProtocol(input.streamControl)
  const serviceDigest = semanticDigest(input, { abi: portableAbi.service, request: input.request, response: input.response, matrixPayload: input.matrixPayload })
  const streamControlDigest = semanticDigest(streamControl, { abi: portableAbi.service, protocol })
  const callbackLedgerDigest = semanticDigest(callbackLedger, { abi: portableAbi.service, request: callbackLedger.request, response: callbackLedger.response })
  return `// Generated by scripts/generate-portable-echo.mjs. Do not edit.
import { providePortable, resolvePortable } from 'cordis:internal-portable'

export const descriptor = Object.freeze({
  service: ${q(input.service)},
  namespace: ${q(input.namespace)},
  package: ${q(input.package)},
  interface: ${q(input.interface)},
  version: ${q(input.version)},
  schemaSha256: Object.freeze(${q(serviceDigest)}),
})

export const capabilityContracts = Object.freeze(${q(capabilityDescriptors)})
export const streamControlDescriptor = Object.freeze({
  service: ${q(streamControl.service)},
  namespace: ${q(streamControl.namespace)},
  package: ${q(streamControl.package)},
  interface: ${q(streamControl.interface)},
  version: ${q(streamControl.version)},
  schemaSha256: Object.freeze(${q(streamControlDigest)}),
})
export const callbackLedgerDescriptor = Object.freeze({
  service: ${q(callbackLedger.service)},
  namespace: ${q(callbackLedger.namespace)},
  package: ${q(callbackLedger.package)},
  interface: ${q(callbackLedger.interface)},
  version: ${q(callbackLedger.version)},
  schemaSha256: Object.freeze(${q(callbackLedgerDigest)}),
})
export const streamControlProtocol = Object.freeze(${q(protocol)})

export function encodeMatrixPayload(text, bytes = [9, 8, 7]) {
  return { root: 0, nodes: [
    { kind: 'variant', value: ['matrix', 1] },
    { kind: 'fields', value: [['text', 2], ['bytes', 3]] },
    { kind: 'text', value: text }, { kind: 'bytes', value: [...bytes] },
  ] }
}

export function streamControlPhase(claims) {
  const counts = {
    owners: claims.owners.length,
    borrows: claims.borrows.length,
    senders: claims.senders.length,
    receivers: claims.receivers.length,
  }
  for (const phase of ['bootstrap', 'control', 'destination']) {
    if (Object.entries(streamControlProtocol[phase]).every(([name, count]) => counts[name] === count)) {
      return phase
    }
  }
  throw new TypeError('generated stream-control claim shape mismatch')
}

export function assignStreamControlHalves(parts) {
  return Object.freeze({
    source: parts[streamControlProtocol.sourceRetains],
    destination: parts[streamControlProtocol.destinationReceives],
  })
}

export function streamDestinationClaims(owner, borrow, halves) {
  const claims = { owners: [owner], borrows: [borrow], senders: [], receivers: [] }
  claims[\`${'${'}streamControlProtocol.destinationReceives}s\`].push(halves.destination)
  if (streamControlPhase(claims) !== 'destination') throw new TypeError('generated destination claim shape mismatch')
  return claims
}

const requestFields = Object.freeze(${q(request)})
const responseFields = Object.freeze(${q(response)})

function encodeRecord(value, schema) {
  return {
    root: 0,
    nodes: [
      { kind: 'fields', value: schema.map(([name], index) => [name, index + 1]) },
      ...schema.map(([name, type]) => type === 'string'
        ? { kind: 'text', value: value[name] }
        : { kind: 'bytes', value: [...value[name]] }),
    ],
  }
}

function decodeRecord(packet, schema, label) {
  const root = packet.nodes[packet.root]
  if (packet.root !== 0 || root?.kind !== 'fields' || root.value.length !== schema.length) {
    throw new TypeError(\`generated echo \${label} shape mismatch\`)
  }
  const result = {}
  for (let index = 0; index < schema.length; index += 1) {
    const [name, type] = schema[index]
    const [actualName, nodeIndex] = root.value[index]
    const node = packet.nodes[nodeIndex]
    const expectedKind = type === 'string' ? 'text' : 'bytes'
    if (actualName !== name || nodeIndex !== index + 1 || node?.kind !== expectedKind) {
      throw new TypeError(\`generated echo \${label} shape mismatch\`)
    }
    result[name] = node.value
  }
  return result
}

export function resolveEcho(ctx) {
  const reference = resolvePortable(ctx, descriptor)
  return Object.freeze({
    invoke: async request => decodeRecord(
      await reference.invoke(encodeRecord(request, requestFields)),
      responseFields,
      'response',
    ),
    invokeCall: async (request, claims) => decodeRecord(
      await reference.invokeCall(encodeRecord(request, requestFields), claims),
      responseFields,
      'response',
    ),
  })
}

export function provideEcho(ctx, handler) {
  providePortable(ctx, descriptor, async (packet, claims) => encodeRecord(
    await handler(decodeRecord(packet, requestFields, 'request'), claims),
    responseFields,
  ))
}

// Explicit adapter for a local object implementing the Echo operation.
export function provideEchoFromLocal(ctx, serviceName) {
  const local = ctx.get(serviceName, false)
  provideEcho(ctx, ({ text, suffix }) => local.echo(text, suffix))
}

export function resolveStreamControl(ctx) {
  const reference = resolvePortable(ctx, streamControlDescriptor)
  return Object.freeze({
    invoke: async request => decodeRecord(
      await reference.invoke(encodeRecord(request, requestFields)),
      responseFields,
      'stream-control response',
    ),
    invokeCall: async (request, claims) => decodeRecord(
      await reference.invokeCall(encodeRecord(request, requestFields), claims),
      responseFields,
      'stream-control response',
    ),
  })
}

export function provideStreamControl(ctx, handler) {
  providePortable(ctx, streamControlDescriptor, async (packet, claims) => encodeRecord(
    await handler(decodeRecord(packet, requestFields, 'stream-control request'), claims),
    responseFields,
  ))
}

export function resolveCallbackLedger(ctx) {
  const reference = resolvePortable(ctx, callbackLedgerDescriptor)
  return Object.freeze({
    invoke: async request => decodeCallbackLedgerResponse(
      await reference.invoke(encodeCallbackLedgerRequest(request)),
    ),
  })
}

export function provideCallbackLedger(ctx, handler) {
  providePortable(ctx, callbackLedgerDescriptor, async packet =>
    encodeCallbackLedgerResponse(await handler(decodeCallbackLedgerRequest(packet))))
}

function encodeCallbackLedgerRequest(value) {
  return { root: 0, nodes: [
    { kind: 'fields', value: [['sourceIdentity', 1]] },
    { kind: 'text', value: value.sourceIdentity },
  ] }
}

function decodeCallbackLedgerRequest(packet) {
  const root = packet.nodes[packet.root]
  const field = root?.kind === 'fields' && root.value.length === 1 && root.value[0]
  const source = field?.[0] === 'sourceIdentity' && packet.nodes[field[1]]
  if (source?.kind !== 'text') throw new TypeError('callback-ledger request shape mismatch')
  return { sourceIdentity: source.value }
}

function encodeCallbackLedgerResponse(value) {
  const nodes = [{ kind: 'sequence', value: [] }]
  for (const entry of value.entries) {
    const record = nodes.length
    nodes[0].value.push(record)
    nodes.push({ kind: 'fields', value: [
      ['sourceIdentity', record + 1], ['endpointRole', record + 2],
      ['invocationIdentity', record + 3], ['ordinal', record + 4],
    ] })
    nodes.push({ kind: 'text', value: entry.sourceIdentity })
    nodes.push({ kind: 'text', value: entry.endpointRole })
    nodes.push({ kind: 'text', value: entry.invocationIdentity })
    nodes.push({ kind: 'unsigned', value: entry.ordinal })
  }
  return { root: 0, nodes }
}

function decodeCallbackLedgerResponse(packet) {
  const root = packet.nodes[packet.root]
  if (root?.kind !== 'sequence') throw new TypeError('callback-ledger response shape mismatch')
  return { entries: root.value.map(index => {
    const record = packet.nodes[index]
    if (record?.kind !== 'fields' || record.value.length !== 4) throw new TypeError('callback-ledger entry shape mismatch')
    const values = Object.fromEntries(record.value.map(([name, child]) => [name, packet.nodes[child]]))
    if (values.sourceIdentity?.kind !== 'text' || values.endpointRole?.kind !== 'text' ||
        values.invocationIdentity?.kind !== 'text' || values.ordinal?.kind !== 'unsigned') {
      throw new TypeError('callback-ledger entry value mismatch')
    }
    return { sourceIdentity: values.sourceIdentity.value, endpointRole: values.endpointRole.value,
      invocationIdentity: values.invocationIdentity.value, ordinal: values.ordinal.value }
  }) }
}
`
}

function renderRustSource(input) {
  const request = fields(input.request, 'request')
  const response = fields(input.response, 'response')
  const capabilityDescriptors = capabilities(input.capabilities)
  const streamControl = service(input.streamControl, 'streamControl')
  const callbackLedger = callbackLedgerService(input.callbackLedger)
  matrixPayload(input.matrixPayload)
  const protocol = streamProtocol(input.streamControl)
  const digest = semanticDigest(input, { abi: portableAbi.service, request: input.request, response: input.response, matrixPayload: input.matrixPayload })
  const streamDigest = semanticDigest(streamControl, { abi: portableAbi.service, protocol })
  const ledgerDigest = semanticDigest(callbackLedger, { abi: portableAbi.service, request: callbackLedger.request, response: callbackLedger.response })
  const capabilityFunctions = Object.entries(capabilityDescriptors).map(([name, value]) => `
fn generated_capability_${name}_contract() -> PortableContract {
    PortableContract::new(
        ${q(value.namespace)},
        ${q(value.package)},
        ${q(value.interface)},
        ${q(value.version)},
        [${value.schemaSha256.join(', ')}],
    )
    .unwrap()
}`).join('\n')
  const requestStruct = request.map(([name, type]) => `    ${name}: ${rustType(type)},`).join('\n')
  const responseStruct = response.map(([name, type]) => `    ${name}: ${rustType(type)},`).join('\n')
  const requestFields = request.map(([name], index) => `("${name}".into(), ${index + 1})`).join(', ')
  const responseFields = response.map(([name], index) => `("${name}".into(), ${index + 1})`).join(', ')
  const requestNodes = request.map(([name, type]) => `            ${rustNode(type, `request.${name}`)},`).join('\n')
  const responseNodes = response.map(([name, type]) => `            ${rustNode(type, `response.${name}`)},`).join('\n')
  const requestPatterns = request.map(([name, type]) => `                ${rustMatch(type, name)},`).join('\n')
  const responsePatterns = response.map(([name, type]) => `                ${rustMatch(type, name)},`).join('\n')
  const requestInit = request.map(([name, type]) => `                    ${name}: ${type === 'string' ? `${name}.clone()` : `${name}.to_vec()`},`).join('\n')
  const responseInit = response.map(([name, type]) => `                    ${name}: ${type === 'string' ? `${name}.clone()` : `${name}.to_vec()`},`).join('\n')
  return `// Generated by scripts/generate-portable-echo.mjs. Do not edit.
struct GeneratedEcho;

fn generated_matrix_payload(text: &str) -> ValuePacket {
    ValuePacket { root: 0, nodes: vec![
        PortableValueNode::Variant("matrix".into(), Some(1)),
        PortableValueNode::Fields(vec![("text".into(), 2), ("bytes".into(), 3)]),
        PortableValueNode::Text(text.into()), PortableValueNode::Bytes(vec![9, 8, 7].into()),
    ] }
}

#[derive(Debug, PartialEq)]
struct GeneratedEchoRequest {
${requestStruct}
}

#[derive(Debug, PartialEq)]
struct GeneratedEchoResponse {
${responseStruct}
}

impl NativePortableService for GeneratedEcho {
    type Request = GeneratedEchoRequest;
    type Response = GeneratedEchoResponse;

    fn service_name() -> ServiceName {
        ServiceName::new(${q(input.service)})
    }

    fn contract() -> PortableContract {
        PortableContract::new(
            ${q(input.namespace)},
            ${q(input.package)},
            ${q(input.interface)},
            ${q(input.version)},
            [${digest.join(', ')}],
        )
        .unwrap()
    }

    fn encode_request(request: Self::Request) -> Result<ValuePacket, NativePortableCodecError> {
        Ok(ValuePacket {
            root: 0,
            nodes: vec![
                PortableValueNode::Fields(vec![${requestFields}]),
${requestNodes}
            ],
        })
    }

    fn decode_request(packet: ValuePacket) -> Result<Self::Request, NativePortableCodecError> {
        match packet.nodes.as_slice() {
            [
                PortableValueNode::Fields(fields),
${requestPatterns}
            ] if packet.root == 0 && fields == &vec![${requestFields}] => Ok(GeneratedEchoRequest {
${requestInit}
            }),
            _ => Err(codec_error("request-shape", "echo request shape mismatch")),
        }
    }

    fn encode_response(response: Self::Response) -> Result<ValuePacket, NativePortableCodecError> {
        Ok(ValuePacket {
            root: 0,
            nodes: vec![
                PortableValueNode::Fields(vec![${responseFields}]),
${responseNodes}
            ],
        })
    }

    fn decode_response(packet: ValuePacket) -> Result<Self::Response, NativePortableCodecError> {
        match packet.nodes.as_slice() {
            [
                PortableValueNode::Fields(fields),
${responsePatterns}
            ] if packet.root == 0 && fields == &vec![${responseFields}] => Ok(GeneratedEchoResponse {
${responseInit}
            }),
            _ => Err(codec_error("response-shape", "echo response shape mismatch")),
        }
    }
}

struct GeneratedStreamControl;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GeneratedStreamControlPhase { Bootstrap, Control, Destination }

fn generated_stream_control_phase(owners: usize, borrows: usize, senders: usize, receivers: usize) -> Result<GeneratedStreamControlPhase, NativePortableCodecError> {
    match (owners, borrows, senders, receivers) {
        (${protocol.bootstrap.owners}, ${protocol.bootstrap.borrows}, ${protocol.bootstrap.senders}, ${protocol.bootstrap.receivers}) => Ok(GeneratedStreamControlPhase::Bootstrap),
        (${protocol.control.owners}, ${protocol.control.borrows}, ${protocol.control.senders}, ${protocol.control.receivers}) => Ok(GeneratedStreamControlPhase::Control),
        (${protocol.destination.owners}, ${protocol.destination.borrows}, ${protocol.destination.senders}, ${protocol.destination.receivers}) => Ok(GeneratedStreamControlPhase::Destination),
        _ => Err(codec_error("stream-control-claims", "stream-control claim shape mismatch")),
    }
}

const GENERATED_STREAM_SOURCE_RETAINS: &str = ${q(protocol.sourceRetains)};
const GENERATED_STREAM_DESTINATION_RECEIVES: &str = ${q(protocol.destinationReceives)};
const GENERATED_STREAM_DESTINATION_OWNERS: usize = ${protocol.destination.owners};
const GENERATED_STREAM_DESTINATION_BORROWS: usize = ${protocol.destination.borrows};
const GENERATED_STREAM_DESTINATION_SENDERS: usize = ${protocol.destination.senders};
const GENERATED_STREAM_DESTINATION_RECEIVERS: usize = ${protocol.destination.receivers};

fn generated_assign_stream_control_halves<S, R>(sender: S, receiver: R) -> (R, S) {
    (receiver, sender)
}

impl NativePortableService for GeneratedStreamControl {
    type Request = GeneratedEchoRequest;
    type Response = GeneratedEchoResponse;

    fn service_name() -> ServiceName {
        ServiceName::new(${q(streamControl.service)})
    }

    fn contract() -> PortableContract {
        PortableContract::new(
            ${q(streamControl.namespace)},
            ${q(streamControl.package)},
            ${q(streamControl.interface)},
            ${q(streamControl.version)},
            [${streamDigest.join(', ')}],
        )
        .unwrap()
    }

    fn encode_request(request: Self::Request) -> Result<ValuePacket, NativePortableCodecError> {
        GeneratedEcho::encode_request(request)
    }
    fn decode_request(packet: ValuePacket) -> Result<Self::Request, NativePortableCodecError> {
        GeneratedEcho::decode_request(packet)
    }
    fn encode_response(response: Self::Response) -> Result<ValuePacket, NativePortableCodecError> {
        GeneratedEcho::encode_response(response)
    }
    fn decode_response(packet: ValuePacket) -> Result<Self::Response, NativePortableCodecError> {
        GeneratedEcho::decode_response(packet)
    }
}

struct GeneratedCallbackLedger;

#[derive(Debug, PartialEq)]
struct GeneratedCallbackLedgerRequest { source_identity: String }

#[derive(Clone, Debug, PartialEq, Eq)]
struct GeneratedCallbackLedgerEntry {
    source_identity: String,
    endpoint_role: String,
    invocation_identity: String,
    ordinal: u64,
}

#[derive(Debug, PartialEq)]
struct GeneratedCallbackLedgerResponse { entries: Vec<GeneratedCallbackLedgerEntry> }

impl NativePortableService for GeneratedCallbackLedger {
    type Request = GeneratedCallbackLedgerRequest;
    type Response = GeneratedCallbackLedgerResponse;

    fn service_name() -> ServiceName {
        ServiceName::new(${q(callbackLedger.service)})
    }

    fn contract() -> PortableContract {
        PortableContract::new(
            ${q(callbackLedger.namespace)},
            ${q(callbackLedger.package)},
            ${q(callbackLedger.interface)},
            ${q(callbackLedger.version)},
            [${ledgerDigest.join(', ')}],
        )
        .unwrap()
    }

    fn encode_request(request: Self::Request) -> Result<ValuePacket, NativePortableCodecError> {
        Ok(ValuePacket { root: 0, nodes: vec![
            PortableValueNode::Fields(vec![("sourceIdentity".into(), 1)]),
            PortableValueNode::Text(request.source_identity),
        ] })
    }
    fn decode_request(packet: ValuePacket) -> Result<Self::Request, NativePortableCodecError> {
        match packet.nodes.as_slice() {
            [PortableValueNode::Fields(fields), PortableValueNode::Text(source_identity)]
                if packet.root == 0 && fields == &vec![("sourceIdentity".into(), 1)] =>
                Ok(GeneratedCallbackLedgerRequest { source_identity: source_identity.clone() }),
            _ => Err(codec_error("callback-ledger-request", "callback ledger request shape mismatch")),
        }
    }
    fn encode_response(response: Self::Response) -> Result<ValuePacket, NativePortableCodecError> {
        let mut nodes = vec![PortableValueNode::Sequence(Vec::new())];
        for entry in response.entries {
            let record = u32::try_from(nodes.len()).unwrap();
            if let PortableValueNode::Sequence(items) = &mut nodes[0] { items.push(record); }
            nodes.push(PortableValueNode::Fields(vec![
                ("sourceIdentity".into(), record + 1), ("endpointRole".into(), record + 2),
                ("invocationIdentity".into(), record + 3), ("ordinal".into(), record + 4),
            ]));
            nodes.push(PortableValueNode::Text(entry.source_identity));
            nodes.push(PortableValueNode::Text(entry.endpoint_role));
            nodes.push(PortableValueNode::Text(entry.invocation_identity));
            nodes.push(PortableValueNode::Unsigned(entry.ordinal));
        }
        Ok(ValuePacket { root: 0, nodes })
    }
    fn decode_response(packet: ValuePacket) -> Result<Self::Response, NativePortableCodecError> {
        let PortableValueNode::Sequence(indices) = packet.nodes.get(packet.root as usize)
            .ok_or_else(|| codec_error("callback-ledger-response", "callback ledger response root missing"))? else {
            return Err(codec_error("callback-ledger-response", "callback ledger response root mismatch"));
        };
        let mut entries = Vec::with_capacity(indices.len());
        for index in indices {
            let base = *index as usize;
            match packet.nodes.get(base..base + 5) {
                Some([PortableValueNode::Fields(fields), PortableValueNode::Text(source_identity),
                    PortableValueNode::Text(endpoint_role), PortableValueNode::Text(invocation_identity),
                    PortableValueNode::Unsigned(ordinal)]) if fields == &vec![
                        ("sourceIdentity".into(), *index + 1), ("endpointRole".into(), *index + 2),
                        ("invocationIdentity".into(), *index + 3), ("ordinal".into(), *index + 4),
                    ] => entries.push(GeneratedCallbackLedgerEntry {
                        source_identity: source_identity.clone(), endpoint_role: endpoint_role.clone(),
                        invocation_identity: invocation_identity.clone(), ordinal: *ordinal,
                    }),
                _ => return Err(codec_error("callback-ledger-entry", "callback ledger entry shape mismatch")),
            }
        }
        Ok(GeneratedCallbackLedgerResponse { entries })
    }
}
${capabilityFunctions}

const _: fn(bool) = {
    fn touch(run: bool) {
        if run {
            let echo_req = GeneratedEchoRequest {
                ${Object.entries(input.request).map(([k, t]) => `${k}: ${t === 'string' ? 'String::new()' : 'Vec::new()'}`).join(',\n                ')},
            };
            let echo_res = GeneratedEchoResponse {
                ${Object.entries(input.response).map(([k, t]) => `${k}: ${t === 'string' ? 'String::new()' : 'Vec::new()'}`).join(',\n                ')},
            };
            let ledger_req = GeneratedCallbackLedgerRequest {
                source_identity: String::new(),
            };
            let ledger_entry = GeneratedCallbackLedgerEntry {
                source_identity: String::new(),
                endpoint_role: String::new(),
                invocation_identity: String::new(),
                ordinal: 0,
            };
            let ledger_res = GeneratedCallbackLedgerResponse {
                entries: vec![ledger_entry.clone()],
            };
            let _ = (
                GeneratedEcho,
                GeneratedStreamControl,
                GeneratedCallbackLedger,
                ${Object.keys(input.request).map(k => `echo_req.${k}`).join(', ')},
                ${Object.keys(input.response).map(k => `echo_res.${k}`).join(', ')},
                ledger_req.source_identity,
                ledger_entry.source_identity,
                ledger_entry.endpoint_role,
                ledger_entry.invocation_identity,
                ledger_entry.ordinal,
                ledger_res.entries,
                GeneratedStreamControlPhase::Bootstrap,
                GeneratedStreamControlPhase::Control,
                GeneratedStreamControlPhase::Destination,
                generated_matrix_payload(""),
                generated_stream_control_phase(0, 0, 0, 0),
                generated_assign_stream_control_halves((), ()),
                GENERATED_STREAM_SOURCE_RETAINS,
                GENERATED_STREAM_DESTINATION_RECEIVES,
                GENERATED_STREAM_DESTINATION_OWNERS,
                GENERATED_STREAM_DESTINATION_BORROWS,
                GENERATED_STREAM_DESTINATION_SENDERS,
                GENERATED_STREAM_DESTINATION_RECEIVERS,
                generated_capability_owner_contract(),
                generated_capability_borrow_contract(),
                generated_capability_stream_contract(),
            );
        }
    }
    touch
};
`
}

function renderRust(input) {
  const source = renderRustSource(input)
  const formatted = spawnSync('rustfmt', ['--edition', '2024', '--emit', 'stdout'], {
    encoding: 'utf8',
    input: source,
  })
  if (formatted.status !== 0) {
    throw new Error(`rustfmt failed for generated Rust binding: ${formatted.stderr}`)
  }
  return formatted.stdout
}

const jsOutput = renderJs(contract)
const rustOutput = renderRust(contract)

// Distinguish schema-derived codecs from a template whose only
// schema-dependent output is the digest.
const changed = structuredClone(contract)
changed.request.text = 'bytes'
const stripDigest = value => value.replace(/schemaSha256: Object\.freeze\([^\n]+/, '')
const stripRustDigest = value => value.replace(
  /(PortableContract::new\([\s\S]*?\n\s*"[^"]+",\n\s*)\[[\s\S]*?\](,\n\s*\)\n\s*\.unwrap\(\))/,
  '$1[]$2',
)
if (stripDigest(renderJs(changed)) === stripDigest(jsOutput)) {
  throw new Error('request schema does not affect the generated JavaScript codec')
}
if (stripRustDigest(renderRust(changed)) === stripRustDigest(rustOutput)) {
  throw new Error('request schema does not affect the generated Rust codec')
}
const changedCapability = structuredClone(contract)
changedCapability.capabilities.owner.interface = 'changed-owner'
if (stripDigest(renderJs(changedCapability)) === stripDigest(jsOutput)) {
  throw new Error('capability schema does not affect the generated JavaScript binding')
}
if (stripRustDigest(renderRust(changedCapability)) === stripRustDigest(rustOutput)) {
  throw new Error('capability schema does not affect the generated Rust binding')
}
const changedControl = structuredClone(contract)
changedControl.streamControl.interface = 'changed-stream-control'
if (stripDigest(renderJs(changedControl)) === stripDigest(jsOutput)) {
  throw new Error('stream-control schema does not affect the generated JavaScript binding')
}
const changedLedger = structuredClone(contract)
changedLedger.callbackLedger.interface = 'changed-callback-ledger'
if (stripDigest(renderJs(changedLedger)) === stripDigest(jsOutput) ||
    stripRustDigest(renderRust(changedLedger)) === stripRustDigest(rustOutput)) {
  throw new Error('callback-ledger schema does not affect generated bindings')
}
const invalidLedgerShape = structuredClone(contract)
invalidLedgerShape.callbackLedger.response.sequence.record.ordinal = 'string'
try {
  renderJs(invalidLedgerShape)
  throw new Error('callback-ledger shape mutation was accepted')
} catch (error) {
  if (error.message === 'callback-ledger shape mutation was accepted') throw error
}
const invalidMatrixPayload = structuredClone(contract)
invalidMatrixPayload.matrixPayload.variant.matrix.record.bytes = 'string'
for (const render of [renderJs, renderRust]) {
  try {
    render(invalidMatrixPayload)
    throw new Error('matrix payload shape mutation was accepted')
  } catch (error) {
    if (error.message === 'matrix payload shape mutation was accepted') throw error
  }
}
if (stripRustDigest(renderRust(changedControl)) === stripRustDigest(rustOutput)) {
  throw new Error('stream-control schema does not affect the generated Rust binding')
}
for (const mutate of [
  value => { value.streamControl.protocol.destination.owners += 1 },
  value => { value.streamControl.protocol.destination.borrows += 1 },
  value => { value.streamControl.protocol.destination.senders += 1 },
]) {
  const changedProtocol = structuredClone(contract)
  mutate(changedProtocol)
  if (renderJs(changedProtocol) === jsOutput || renderRust(changedProtocol) === rustOutput) {
    throw new Error('stream-control protocol semantics do not affect generated bindings')
  }
}
for (const mutate of [
  value => { value.streamControl.protocol.sourceRetains = 'sender' },
  value => { value.streamControl.protocol.destinationReceives = 'receiver' },
]) {
  const invalidProtocol = structuredClone(contract)
  mutate(invalidProtocol)
  for (const render of [renderJs, renderRust]) {
    try {
      render(invalidProtocol)
      throw new Error('non-canonical stream-half roles were accepted')
    } catch (error) {
      if (!String(error.message).includes('requires sourceRetains=receiver')) throw error
    }
  }
}

if (check) {
  const [existingSchema, existingJs, existingRust] = await Promise.all([
    readFile(sourceUrl, 'utf8'),
    readFile(jsOutputUrl, 'utf8'),
    readFile(rustOutputUrl, 'utf8'),
  ])
  for (const [url, existing, expected] of [
    [sourceUrl, existingSchema, source.toString()],
    [jsOutputUrl, existingJs, jsOutput],
    [rustOutputUrl, existingRust, rustOutput],
  ]) {
    if (existing !== expected) {
      console.error(`${fileURLToPath(url)} is stale`)
      process.exitCode = 1
    }
  }
} else {
  await Promise.all([
    writeFile(sourceUrl, source),
    writeFile(jsOutputUrl, jsOutput),
    writeFile(rustOutputUrl, rustOutput),
  ])
}
