import { createHash } from 'node:crypto'
import { spawnSync } from 'node:child_process'
import { existsSync } from 'node:fs'
import { readFile, writeFile } from 'node:fs/promises'
import { fileURLToPath } from 'node:url'
import { lookupEvents, portableAbi, PORTABLE_SCHEMA_VERSION } from '../fixtures/portable/contracts.schema.mjs'

const root = new URL('../', import.meta.url)
const sourceUrl = new URL('fixtures/portable/lookup.event.json', root)
const outputUrl = new URL('fixtures/portable/generated_lookup.rs', root)
const jsOutputUrl = new URL('../cordis-js-exact-prototype/fixtures/portable/generated-lookup.mjs', root)
const wasmOutputUrl = new URL('../cordis-wasm-prototype/fixtures/rust-guest/src/generated_lookup_event.rs', root)
const source = {
  schemaVersion: PORTABLE_SCHEMA_VERSION,
  abi: { event: portableAbi.event },
  ...structuredClone(lookupEvents),
}
const sourceArtifact = `${JSON.stringify(source, null, 2)}\n`
if (PORTABLE_SCHEMA_VERSION !== 'cordis.portable.contracts/1') throw new Error('unsupported portable schema version')

function q(value) {
  return JSON.stringify(value)
}

function canonical(value) {
  if (Array.isArray(value)) return value.map(canonical)
  if (value && typeof value === 'object') {
    return Object.fromEntries(Object.keys(value).sort().map(key => [key, canonical(value[key])]))
  }
  return value
}

function digest(value) {
  return [...createHash('sha256').update(JSON.stringify(canonical({
    schemaVersion: PORTABLE_SCHEMA_VERSION,
    abi: { event: portableAbi.event },
    contract: value,
  }))).digest()]
}

function validateSide(side, label, allowForbiddenExact = false) {
  for (const key of ['namespace', 'package', 'interface', 'version', 'schema']) {
    if (!side?.[key]) throw new TypeError(`${label}.${key} is required`)
  }
  if (!['text', 'bytes'].includes(side.schema.kind)) {
    throw new TypeError(`${label}.schema.kind ${q(side.schema.kind)} is unsupported`)
  }
  if (side.schema.forbiddenExact !== undefined && (
    !allowForbiddenExact || side.schema.kind !== 'text' || typeof side.schema.forbiddenExact !== 'string'
  )) {
    throw new TypeError(`${label}.schema.forbiddenExact requires text Event output`)
  }
  for (const key of ['code', 'message']) {
    if (!side.errors?.shape?.[key]) throw new TypeError(`${label}.errors.shape.${key} is required`)
    if (side.schema.forbiddenExact !== undefined && !side.errors?.forbiddenExact?.[key]) {
      throw new TypeError(`${label}.errors.forbiddenExact.${key} is required`)
    }
  }
}

function rustType(side) {
  return side.schema.kind === 'text' ? 'String' : 'Vec<u8>'
}

function nodeVariant(side) {
  return side.schema.kind === 'text' ? 'Text' : 'Bytes'
}

function constraintGuard(side) {
  if (side.schema.kind !== 'text' || side.schema.forbiddenExact === undefined) return ''
  return `
        if value == ${q(side.schema.forbiddenExact)} {
            return Err(NativePortableCodecError {
                code: ${q(side.errors.forbiddenExact.code)}.into(),
                message: ${q(side.errors.forbiddenExact.message)}.into(),
            });
        }
`
}

function decodeArm(side) {
  return `Some(PortableValueNode::${nodeVariant(side)}(value)) => {${constraintGuard(side)}
                Ok(value)
            }`
}

function renderContract(side) {
  return `PortableContract::new(
            ${q(side.namespace)},
            ${q(side.package)},
            ${q(side.interface)},
            ${q(side.version)},
            [${digest(side).join(', ')}],
        ).unwrap()`
}

function renderEvent(event) {
  if (!event.rustType || !event.name) throw new TypeError('event rustType and name are required')
  validateSide(event.args, `${event.rustType}.args`)
  validateSide(event.output, `${event.rustType}.output`, true)
  return `
/// Generated native binding for ${event.name}.
pub struct ${event.rustType};

impl NativePortableEvent for ${event.rustType} {
    type Args = ${rustType(event.args)};
    type Output = ${rustType(event.output)};

    fn event_name() -> String { ${q(event.name)}.into() }

    fn args_contract() -> PortableContract {
        ${renderContract(event.args)}
    }

    fn output_contract() -> PortableContract {
        ${renderContract(event.output)}
    }

    fn encode_args(value: Self::Args) -> Result<ValuePacket, NativePortableCodecError> {
        ${constraintGuard(event.args)}
        Ok(ValuePacket { root: 0, nodes: vec![PortableValueNode::${nodeVariant(event.args)}(value)] })
    }

    fn decode_args(packet: ValuePacket) -> Result<Self::Args, NativePortableCodecError> {
        match packet.nodes.into_iter().nth(packet.root as usize) {
            ${decodeArm(event.args)},
            _ => Err(NativePortableCodecError {
                code: ${q(event.args.errors.shape.code)}.into(),
                message: ${q(event.args.errors.shape.message)}.into(),
            }),
        }
    }

    fn encode_output(value: Self::Output) -> Result<ValuePacket, NativePortableCodecError> {
        ${constraintGuard(event.output)}
        Ok(ValuePacket { root: 0, nodes: vec![PortableValueNode::${nodeVariant(event.output)}(value)] })
    }

    fn decode_output(packet: ValuePacket) -> Result<Self::Output, NativePortableCodecError> {
        match packet.nodes.into_iter().nth(packet.root as usize) {
            ${decodeArm(event.output)},
            _ => Err(NativePortableCodecError {
                code: ${q(event.output.errors.shape.code)}.into(),
                message: ${q(event.output.errors.shape.message)}.into(),
            }),
        }
    }
}

impl ${event.rustType} {
    /// Register one generated query responder.
    pub fn on_query<C, Handler, Output>(
        context: &C,
        options: ListenerOptions,
        handler: Handler,
    ) -> Result<ListenerRegistration, NativePortableEventError>
    where
        C: NativePortableEventContextExt + ?Sized,
        Handler: Fn(${rustType(event.args)}) -> Output + Send + Sync + 'static,
        Output: std::future::Future<Output = Result<Option<${rustType(event.output)}>, PortableEventFailure>>
            + Send
            + 'static,
    {
        context.on_native_query::<Self, _, _>(options, handler)
    }

    /// Register one generated observer.
    pub fn on_observer<C, Handler, Output>(
        context: &C,
        options: ListenerOptions,
        handler: Handler,
    ) -> Result<ListenerRegistration, NativePortableEventError>
    where
        C: NativePortableEventContextExt + ?Sized,
        Handler: Fn(${rustType(event.args)}) -> Output + Send + Sync + 'static,
        Output: std::future::Future<Output = Result<(), PortableEventFailure>>
            + Send
            + 'static,
    {
        context.on_native_observer::<Self, _, _>(options, handler)
    }

    /// Register one generated mapper.
    pub fn on_mapper<C, Handler, Output>(
        context: &C,
        options: ListenerOptions,
        handler: Handler,
    ) -> Result<ListenerRegistration, NativePortableEventError>
    where
        C: NativePortableEventContextExt + ?Sized,
        Handler: Fn(${rustType(event.args)}) -> Output + Send + Sync + 'static,
        Output: std::future::Future<Output = Result<${rustType(event.args)}, PortableEventFailure>>
            + Send
            + 'static,
    {
        context.on_native_mapper::<Self, _, _>(options, handler)
    }

    /// Dispatch one generated query.
    pub fn query<'a, C>(
        context: &'a C,
        args: ${rustType(event.args)},
    ) -> ExecutorFuture<'a, Result<QueryOutcome<${rustType(event.output)}>, NativePortableEventError>>
    where
        C: NativePortableEventContextExt + ?Sized,
    {
        context.query_native::<Self>(args)
    }

    /// Register one generated Around listener with an opaque single-use Next.
    pub fn on_around<C, Handler, Output>(
        context: &C,
        options: ListenerOptions,
        handler: Handler,
    ) -> Result<ListenerRegistration, NativePortableEventError>
    where
        C: NativePortableEventContextExt + ?Sized,
        Handler: Fn(${rustType(event.args)}, NativePortableNext<${event.rustType}>) -> Output + Send + Sync + 'static,
        Output: std::future::Future<Output = Result<${rustType(event.output)}, NativePortableEventError>>
            + Send
            + 'static,
    {
        context.on_native_around::<Self, _, _>(options, handler)
    }

    /// Dispatch one generated waterfall with a typed tail.
    pub fn waterfall<'a, C, Tail, Output>(
        context: &'a C,
        args: ${rustType(event.args)},
        tail: Tail,
    ) -> ExecutorFuture<'a, Result<${rustType(event.output)}, NativePortableEventError>>
    where
        C: NativePortableEventContextExt + ?Sized,
        Tail: FnOnce(${rustType(event.args)}) -> Output + Send + 'static,
        Output: std::future::Future<Output = Result<${rustType(event.output)}, PortableEventFailure>>
            + Send
            + 'static,
    {
        context.waterfall_native::<Self, _, _>(args, tail)
    }
}
`
}

function render(input) {
  if (!Array.isArray(input.events) || input.events.length === 0) {
    throw new TypeError('events must be a non-empty array')
  }
  const source = `// Generated by scripts/generate-portable-event.mjs. Do not edit.\n${input.events.map(renderEvent).join('')}`
  const formatted = spawnSync('rustfmt', ['--edition', '2024', '--emit', 'stdout'], {
    encoding: 'utf8',
    input: source,
  })
  if (formatted.status !== 0) throw new Error(`rustfmt failed: ${formatted.stderr}`)
  return formatted.stdout
}

function renderJsSide(side) {
  return `Object.freeze({
    namespace: ${q(side.namespace)},
    package: ${q(side.package)},
    interface: ${q(side.interface)},
    version: ${q(side.version)},
    schemaSha256: Object.freeze([${digest(side).join(', ')}]),
  })`
}

function renderJsEvent(event) {
  const suffix = event.rustType
  const encode = event.args.schema.kind === 'text'
    ? `function encode${suffix}Args(value) {
  if (typeof value !== 'string') throw portableEventCodecError(${q(event.args.errors.shape.code)}, ${q(event.args.errors.shape.message)})
  return { root: 0, nodes: [{ kind: 'text', value }] }
}`
    : `function encode${suffix}Args(value) {
  if (!Array.isArray(value)) throw portableEventCodecError(${q(event.args.errors.shape.code)}, ${q(event.args.errors.shape.message)})
  return { root: 0, nodes: [{ kind: 'bytes', value }] }
}`
  const outputKind = event.output.schema.kind
  const argsKind = event.args.schema.kind
  const decodeArgs = `function decode${suffix}Args(packet) {
  const node = packet.nodes[packet.root]
  if (node?.kind !== ${q(argsKind)}) throw portableEventCodecError(${q(event.args.errors.shape.code)}, ${q(event.args.errors.shape.message)})
  return node.value
}`
  const encodeOutput = `function encode${suffix}Output(value) {
  ${outputKind === 'text' ? `if (typeof value !== 'string')` : `if (!Array.isArray(value))`} throw portableEventCodecError(${q(event.output.errors.shape.code)}, ${q(event.output.errors.shape.message)})
  ${event.output.schema.forbiddenExact === undefined ? '' : `if (value === ${q(event.output.schema.forbiddenExact)}) {
    throw portableEventCodecError(${q(event.output.errors.forbiddenExact.code)}, ${q(event.output.errors.forbiddenExact.message)})
  }`}
  return { root: 0, nodes: [{ kind: ${q(outputKind)}, value }] }
}`
  const decode = `function decode${suffix}Output(packet) {
  const node = packet.nodes[packet.root]
  if (node?.kind !== ${q(outputKind)}) throw portableEventCodecError(${q(event.output.errors.shape.code)}, ${q(event.output.errors.shape.message)})
  ${event.output.schema.forbiddenExact === undefined ? '' : `if (node.value === ${q(event.output.schema.forbiddenExact)}) {
    throw portableEventCodecError(${q(event.output.errors.forbiddenExact.code)}, ${q(event.output.errors.forbiddenExact.message)})
  }`}
  return node.value
}`
  return `
export const ${suffix}Descriptor = Object.freeze({
  event: ${q(event.name)},
  args: ${renderJsSide(event.args)},
  output: ${renderJsSide(event.output)},
})

${encode}

${decodeArgs}

${encodeOutput}

${decode}

export async function query${suffix}(ctx, value) {
  const outcome = await queryPortableEvent(ctx, ${suffix}Descriptor, encode${suffix}Args(value))
  return outcome.status === 'miss'
    ? undefined
    : decode${suffix}Output(outcome.packet)
}

export async function waterfall${suffix}(ctx, value, tail) {
  const packet = await waterfallPortableEvent(ctx, ${suffix}Descriptor, encode${suffix}Args(value),
    async packet => encode${suffix}Output(await tail(decode${suffix}Args(packet))))
  return decode${suffix}Output(packet)
}

export function on${suffix}Query(ctx, handler) {
  return onPortableEventQuery(ctx, ${suffix}Descriptor, async packet => {
    const output = await handler(decode${suffix}Args(packet))
    return output === undefined ? undefined : encode${suffix}Output(output)
  })
}

export function on${suffix}Observer(ctx, handler) {
  return onPortableEventObserver(ctx, ${suffix}Descriptor, async packet => {
    await handler(decode${suffix}Args(packet))
  })
}

export function on${suffix}Mapper(ctx, handler) {
  return onPortableEventMapper(ctx, ${suffix}Descriptor, async packet =>
    encode${suffix}Args(await handler(decode${suffix}Args(packet))))
}

export function on${suffix}Around(ctx, handler) {
  return onPortableEventAround(ctx, ${suffix}Descriptor, async (packet, nextPacket) => {
    const value = decode${suffix}Args(packet)
    const next = Object.freeze({
      call: async nextValue => decode${suffix}Output(await nextPacket(encode${suffix}Args(nextValue))),
    })
    const output = await handler(value, next)
    return encode${suffix}Output(output)
  })
}
`
}

function renderJs(input) {
  return `// Generated by scripts/generate-portable-event.mjs. Do not edit.
import { onPortableEventAround, onPortableEventMapper, onPortableEventObserver, onPortableEventQuery, queryPortableEvent, waterfallPortableEvent } from 'cordis:internal-portable'
function portableEventCodecError(code, message) {
  const error = new TypeError(message)
  error.name = 'PortableEventCodecError'
  error.code = code
  return error
}
${input.events.map(renderJsEvent).join('')}`
}

function snake(value) {
  return value.replace(/([a-z0-9])([A-Z])/g, '$1_$2').toLowerCase()
}

function rustBytes(value) {
  return `[${digest(value).join(', ')}]`
}

function renderWasmEvent(event) {
  const moduleName = snake(event.rustType)
  const argsVariant = nodeVariant(event.args)
  const outputVariant = nodeVariant(event.output)
  const outputConstraint = event.output.schema.forbiddenExact === undefined
    ? ''
    : `
                    if value == ${q(event.output.schema.forbiddenExact)} {
                        return Err(portable_event::Error::CodecFailure(
                            portable_event::CodecFailure {
                                code: ${q(event.output.errors.forbiddenExact.code)}.into(),
                                message: ${q(event.output.errors.forbiddenExact.message)}.into(),
                            },
                        ));
                    }`
  const continuationOutputConstraint = event.output.schema.forbiddenExact === undefined
    ? ''
    : `
                    if value == ${q(event.output.schema.forbiddenExact)} {
                        return Err(portable_event::ContinuationError::CodecFailure(
                            portable_event::CodecFailure {
                                code: ${q(event.output.errors.forbiddenExact.code)}.into(),
                                message: ${q(event.output.errors.forbiddenExact.message)}.into(),
                            },
                        ));
                    }`
  const argsConstraint = event.args.schema.forbiddenExact === undefined
    ? ''
    : `
                    if value == ${q(event.args.schema.forbiddenExact)} {
                        return Err(portable_event::Error::CodecFailure(
                            portable_event::CodecFailure {
                                code: ${q(event.args.errors.forbiddenExact.code)}.into(),
                                message: ${q(event.args.errors.forbiddenExact.message)}.into(),
                            },
                        ));
                    }`
  return `
pub mod ${moduleName} {
    use crate::cordis::plugin::context::Context;
    use crate::cordis::plugin::portable_event::{self, EventContract, QueryOutcome};
    use crate::cordis::plugin::portable_event_registration;
    use crate::cordis::plugin::portable_service::Contract;
    use crate::cordis::plugin::types::{ValueNode, ValuePacket};

    pub fn contract() -> EventContract {
        EventContract {
            name: ${q(event.name)}.into(),
            args: Contract {
                namespace: ${q(event.args.namespace)}.into(),
                package_name: ${q(event.args.package)}.into(),
                interface_name: ${q(event.args.interface)}.into(),
                exact_version: ${q(event.args.version)}.into(),
                schema_sha256: ${rustBytes(event.args)}.into(),
            },
            output: Contract {
                namespace: ${q(event.output.namespace)}.into(),
                package_name: ${q(event.output.package)}.into(),
                interface_name: ${q(event.output.interface)}.into(),
                exact_version: ${q(event.output.version)}.into(),
                schema_sha256: ${rustBytes(event.output)}.into(),
            },
        }
    }

    pub fn query(ctx: &Context, value: ${rustType(event.args)}) -> Result<Option<${rustType(event.output)}>, portable_event::Error> {
        let packet = encode_args(value);
        match portable_event::query(ctx, &contract(), &packet)? {
            QueryOutcome::Unanswered => Ok(None),
            QueryOutcome::Answer(packet) => match packet.nodes.into_iter().nth(packet.root as usize) {
                Some(ValueNode::${outputVariant}(value)) => {${outputConstraint}
                    Ok(Some(value))
                },
                _ => Err(portable_event::Error::CodecFailure(
                    portable_event::CodecFailure {
                        code: ${q(event.output.errors.shape.code)}.into(),
                        message: ${q(event.output.errors.shape.message)}.into(),
                    },
                )),
            },
        }
    }

    pub struct ListenerRegistration {
        inner: portable_event::ListenerRegistration,
    }

    impl ListenerRegistration {
        pub fn remove(&self) -> Result<(), portable_event::ListenerRegistrationError> {
            self.inner.remove()
        }
    }

    pub fn on_query(ctx: &Context, callback: u32) -> Result<ListenerRegistration, portable_event::Error> {
        portable_event::register_query(ctx, &contract(), callback)
            .map(|inner| ListenerRegistration { inner })
    }

    pub fn on_observer(ctx: &Context, callback: u32) -> Result<ListenerRegistration, portable_event::Error> {
        portable_event_registration::register_observer(ctx, &contract(), callback)
            .map(|inner| ListenerRegistration { inner })
    }

    pub fn on_mapper(ctx: &Context, callback: u32) -> Result<ListenerRegistration, portable_event::Error> {
        portable_event_registration::register_mapper(ctx, &contract(), callback)
            .map(|inner| ListenerRegistration { inner })
    }

    pub fn waterfall(
        ctx: &Context,
        value: ${rustType(event.args)},
        tail: impl FnOnce(${rustType(event.args)}) -> Result<${rustType(event.output)}, portable_event::Error>,
    ) -> Result<${rustType(event.output)}, portable_event::Error> {
        let packet = encode_args(value);
        let suspended = portable_event::start_waterfall(ctx, &contract(), &packet)?;
        let outcome = match decode_args(suspended.args).and_then(tail).and_then(encode_output) {
            Ok(output) => portable_event::WaterfallOutcome::Success(output),
            Err(error) => portable_event::WaterfallOutcome::Failure(
                crate::portable_event_callback_error(error),
            ),
        };
        let packet = suspended.suspension.resume(&outcome)?;
        match packet.nodes.into_iter().nth(packet.root as usize) {
            Some(ValueNode::${outputVariant}(value)) => {${outputConstraint}
                Ok(value)
            },
            _ => Err(portable_event::Error::CodecFailure(
                portable_event::CodecFailure {
                    code: ${q(event.output.errors.shape.code)}.into(),
                    message: ${q(event.output.errors.shape.message)}.into(),
                },
            )),
        }
    }

    pub struct Next {
        inner: portable_event::Continuation,
    }

    impl Next {
        pub fn from_resource(inner: portable_event::Continuation) -> Self {
            Self { inner }
        }

        pub fn call(&self, value: ${rustType(event.args)}) -> Result<${rustType(event.output)}, portable_event::ContinuationError> {
            let packet = encode_args(value);
            let packet = self.inner.call(&packet)?;
            match packet.nodes.into_iter().nth(packet.root as usize) {
                Some(ValueNode::${outputVariant}(value)) => {${continuationOutputConstraint}
                    Ok(value)
                },
                _ => Err(portable_event::ContinuationError::CodecFailure(
                    portable_event::CodecFailure {
                        code: ${q(event.output.errors.shape.code)}.into(),
                        message: ${q(event.output.errors.shape.message)}.into(),
                    },
                )),
            }
        }
    }

    pub fn on_around(ctx: &Context, callback: u32) -> Result<ListenerRegistration, portable_event::Error> {
        portable_event::register_around(ctx, &contract(), callback)
            .map(|inner| ListenerRegistration { inner })
    }

    pub fn encode_args(value: ${rustType(event.args)}) -> ValuePacket {
        ValuePacket { root: 0, nodes: vec![ValueNode::${argsVariant}(value)], resources: vec![] }
    }

    pub fn decode_args(packet: ValuePacket) -> Result<${rustType(event.args)}, portable_event::Error> {
        match packet.nodes.into_iter().nth(packet.root as usize) {
            Some(ValueNode::${argsVariant}(value)) => {${argsConstraint}
                Ok(value)
            },
            _ => Err(portable_event::Error::CodecFailure(
                portable_event::CodecFailure {
                    code: ${q(event.args.errors.shape.code)}.into(),
                    message: ${q(event.args.errors.shape.message)}.into(),
                },
            )),
        }
    }

    pub fn encode_output(value: ${rustType(event.output)}) -> Result<ValuePacket, portable_event::Error> {${outputConstraint}
        Ok(ValuePacket { root: 0, nodes: vec![ValueNode::${outputVariant}(value)], resources: vec![] })
    }
}
`
}

function renderWasm(input) {
  const source = `// Generated by scripts/generate-portable-event.mjs. Do not edit.\n${input.events.map(renderWasmEvent).join('')}`
  const formatted = spawnSync('rustfmt', ['--edition', '2024', '--emit', 'stdout'], {
    encoding: 'utf8',
    input: source,
  })
  if (formatted.status !== 0) throw new Error(`rustfmt failed: ${formatted.stderr}`)
  return formatted.stdout
}

const output = render(source)
const jsOutput = renderJs(source)
const wasmOutput = renderWasm(source)
const stripRustDigests = value => value.replace(/\[[\d,\s]+\](,\n\s*\)\.unwrap\(\))/g, '[]$1')
const stripJsDigests = value => value.replace(/schemaSha256: Object\.freeze\(\[[\d,\s]+\]\)/g, 'schemaSha256: Object.freeze([])')
const stripWasmDigests = value => value.replace(/schema_sha256: \[[\d,\s]+\]\s*\.into\(\)/g, 'schema_sha256: [].into()')
const discriminants = [
  ['schema', input => { input.events[0].args.schema.kind = 'bytes' }],
  ['name', input => { input.events[0].name = 'cordis.test.changed-lookup' }],
  ['interface', input => { input.events[0].args.interface = 'changed-lookup-args' }],
  ['shape error code', input => {
    input.events[0].output.errors.shape.code = 'fixture/changed-output-shape'
  }],
  ['shape error message', input => {
    input.events[0].output.errors.shape.message = 'changed output shape'
  }],
  ['forbidden value', input => {
    input.events[0].output.schema.forbiddenExact = 'changed-forbidden-output'
  }],
  ['forbidden error code', input => {
    input.events[0].output.errors.forbiddenExact.code = 'fixture/changed-forbidden-output'
  }],
  ['forbidden error message', input => {
    input.events[0].output.errors.forbiddenExact.message = 'changed forbidden output'
  }],
]
for (const [label, mutate] of discriminants) {
  const changed = structuredClone(source)
  mutate(changed)
  if (stripRustDigests(render(changed)) === stripRustDigests(output)) {
    throw new Error(`Event ${label} does not affect the generated native binding`)
  }
  if (stripJsDigests(renderJs(changed)) === stripJsDigests(jsOutput)) {
    throw new Error(`Event ${label} does not affect the generated JavaScript binding`)
  }
  if (stripWasmDigests(renderWasm(changed)) === stripWasmDigests(wasmOutput)) {
    throw new Error(`Event ${label} does not affect the generated Wasm binding`)
  }
}

const artifacts = [
  [sourceUrl, sourceArtifact],
  [outputUrl, output],
]
// The backend introduction commits add their own generated fixtures.
if (existsSync(new URL('../cordis-js-exact-prototype/Cargo.toml', root))) {
  artifacts.push([jsOutputUrl, jsOutput])
}
if (existsSync(new URL('../cordis-wasm-prototype/Cargo.toml', root))) {
  artifacts.push([wasmOutputUrl, wasmOutput])
}

const check = process.argv.includes('--check')
for (const [url, content] of artifacts) {
  if (check) {
    if (await readFile(url, 'utf8') !== content) {
      console.error(`${fileURLToPath(url)} is stale`)
      process.exitCode = 1
    }
  } else {
    await writeFile(url, content)
  }
}
