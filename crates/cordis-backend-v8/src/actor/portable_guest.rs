//! Portable Service, Event, and Capability projections into a V8 guest.

use super::*;

pub(super) async fn evaluate_portable_service_consumer(
    isolate: &mut JsRuntime,
    instance: u64,
    request_text: &str,
    mismatch: bool,
) -> anyhow::Result<crate::v8_host::FixtureEvaluation> {
    let binding = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/portable/generated-echo.mjs");
    let binding = ModuleSpecifier::from_file_path(binding)
        .map_err(|_| anyhow::anyhow!("generated portable binding path is not a file URL"))?;
    let specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-v8-portable-consumer-{instance}.mjs"
    ))?;
    let mismatch_source = mismatch.then(|| {
        format!(
            r#"import {{ descriptor }} from {};
import {{ resolvePortable }} from 'cordis:internal-portable';
import {{ ops }} from 'cordis:internal-bridge';
const context = ops.op_host_context_factory()(BigInt({}));
let mismatch;
try {{
  resolvePortable(context, {{ ...descriptor, schemaSha256: Array(32).fill(0) }});
}} catch (error) {{
  mismatch = {{ kind: error.kind, service: error.service, message: error.message }};
}}
ops.op_record_trace({{ mismatch }});
"#,
            serde_json::to_string(binding.as_str()).expect("binding URL serializes"),
            serde_json::to_string(&instance.to_string()).expect("instance serializes"),
        )
    });
    let source = mismatch_source.unwrap_or_else(|| {
        let request_text = serde_json::to_string(request_text).expect("request text serializes");
        format!(
            r#"import {{ resolveEcho }} from {};
import {{ ops }} from 'cordis:internal-bridge';
const context = ops.op_host_context_factory()(BigInt({}));
const echo = resolveEcho(context);
globalThis.__cordisPortableEcho = echo;
let response;
let invocationError;
try {{
  response = await echo.invoke({{ text: {request_text}, suffix: [1, 2, 3] }});
}} catch (error) {{
  invocationError = {{
    name: error.name,
    kind: error.kind,
    service: error.service,
    message: error.message,
  }};
}}
let providerError;
if (!invocationError) try {{
  await echo.invoke({{ text: 'domain', suffix: [] }});
}} catch (error) {{
  providerError = {{
    name: error.name,
    kind: error.kind,
    code: error.code,
    message: error.message,
  }};
}}
globalThis.__cordisPortableEvidence = invocationError
  ? {{ invocationError }}
  : {{ portable: response, providerError }};
ops.op_record_trace(globalThis.__cordisPortableEvidence);
"#,
            serde_json::to_string(binding.as_str()).expect("binding URL serializes"),
            serde_json::to_string(&instance.to_string()).expect("instance serializes"),
        )
    });
    evaluate_function_plugin_operation(isolate, specifier, source, "activate").await
}

pub(super) async fn evaluate_retained_portable_service(
    isolate: &mut JsRuntime,
    instance: u64,
) -> anyhow::Result<crate::v8_host::FixtureEvaluation> {
    let specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-v8-portable-consumer-retained-{instance}.mjs"
    ))?;
    let source = r#"import { ops } from 'cordis:internal-bridge';
let stale;
try {
  await globalThis.__cordisPortableEcho.invoke({ text: 'after-replacement', suffix: [] });
} catch (error) {
  stale = {
    name: error.name,
    kind: error.kind,
    service: error.service,
  };
}
ops.op_record_trace({ ...globalThis.__cordisPortableEvidence, stale });
"#
    .to_owned();
    evaluate_function_plugin_operation(isolate, specifier, source, "retained invoke").await
}

pub(super) async fn evaluate_portable_capability(
    isolate: &mut JsRuntime,
    instance: u64,
) -> anyhow::Result<crate::v8_host::FixtureEvaluation> {
    let binding = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/portable/generated-echo.mjs");
    let binding = ModuleSpecifier::from_file_path(binding)
        .map_err(|_| anyhow::anyhow!("generated portable binding path is not a file URL"))?;
    let specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-v8-portable-capability-{instance}.mjs"
    ))?;
    let source = format!(
        r#"import {{ descriptor }} from {};
import {{ issuePortableCapability }} from 'cordis:internal-portable';
import {{ ops }} from 'cordis:internal-bridge';
const context = ops.op_host_context_factory()(BigInt({}));
const unit = {{ root: 0, nodes: [{{ kind: 'unit' }}] }};
const text = value => ({{ root: 0, nodes: [{{ kind: 'text', value }}] }});
let callbackCount = 0;
let malformedContractRejected = false;
try {{
  issuePortableCapability(context, {{ ...descriptor, schemaSha256: [1] }}, async packet => {{
    callbackCount += 1;
    return packet;
  }});
}} catch (error) {{
  malformedContractRejected = /32 bytes/.test(error.message);
}}
const owner = issuePortableCapability(context, descriptor, async packet => {{
  callbackCount += 1;
  return packet;
}});
let malformedPacketRejected = false;
try {{ owner.move({{ root: 0, nodes: [{{ kind: 'sequence', value: [0] }}] }}) }}
catch (error) {{ malformedPacketRejected = error.kind === 'invalidPacket' }}
const moved = owner.move(unit);
let movedSourceRejected = false;
try {{ owner.borrow(context) }} catch (error) {{ movedSourceRejected = /moved/.test(error.message) }}
const reference = moved.borrow(context);
const stream = reference.openStream(1);
const peer = reference.openStream(0);
let crossPairRejected = false;
try {{ await ops.op_context_portable_capability_close_stream(4, 7) }}
catch (error) {{ crossPairRejected = /different stream pairs/.test(error.message) }}
let missingPairRejected = false;
try {{ await ops.op_context_portable_capability_close_stream(999, 5) }}
catch (error) {{ missingPairRejected = /stale capability sender/.test(error.message) }}
await peer.close();
await stream.send(text('first'));
let secondCommitted = false;
const second = stream.send(text('second')).then(() => {{ secondCommitted = true }});
await Promise.resolve();
const blockedBeforeGrant = !secondCommitted;
const first = await stream.recv();
stream.grant(1);
await second;
const secondItem = await stream.recv();
await stream.close();
reference.close();
await moved.release();
for (let index = 0; index < 64; index += 1) {{
  const repeated = issuePortableCapability(context, descriptor, async packet => packet);
  await repeated.release();
}}
const resources = ops.op_context_portable_capability_snapshot(BigInt({}));
ops.op_record_trace({{
  portableCapability: {{
    movedSourceRejected,
    malformedContractRejected,
    malformedPacketRejected,
    callbackCount,
    crossPairRejected,
    missingPairRejected,
    repeatedReleaseCount: 64,
    blockedBeforeGrant,
    first: first.nodes[first.root].value,
    second: secondItem.nodes[secondItem.root].value,
    resources,
  }},
}});
"#,
        serde_json::to_string(binding.as_str())?,
        serde_json::to_string(&instance.to_string())?,
        serde_json::to_string(&instance.to_string())?,
    );
    evaluate_function_plugin_operation(isolate, specifier, source, "activate").await
}

pub(super) async fn evaluate_portable_capability_retained(
    isolate: &mut JsRuntime,
    instance: u64,
) -> anyhow::Result<crate::v8_host::FixtureEvaluation> {
    let binding = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/portable/generated-echo.mjs");
    let binding = ModuleSpecifier::from_file_path(binding)
        .map_err(|_| anyhow::anyhow!("generated portable binding path is not a file URL"))?;
    let specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-v8-portable-capability-retained-{instance}.mjs"
    ))?;
    let source = format!(
        r#"import {{ descriptor }} from {};
import {{ issuePortableCapability }} from 'cordis:internal-portable';
import {{ ops }} from 'cordis:internal-bridge';
const context = ops.op_host_context_factory()(BigInt({}));
issuePortableCapability(context, descriptor, async packet => packet);
ops.op_record_trace({{ portableCapabilityRetained: true }});
"#,
        serde_json::to_string(binding.as_str())?,
        serde_json::to_string(&instance.to_string())?,
    );
    evaluate_function_plugin_operation(isolate, specifier, source, "activate").await
}

pub(super) async fn evaluate_portable_capability_call_provider(
    isolate: &mut JsRuntime,
    instance: u64,
) -> anyhow::Result<crate::v8_host::FixtureEvaluation> {
    let binding = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/portable/generated-echo.mjs");
    let binding = ModuleSpecifier::from_file_path(binding)
        .map_err(|_| anyhow::anyhow!("generated portable binding path is not a file URL"))?;
    let specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-v8-portable-capability-call-provider-{instance}.mjs"
    ))?;
    let source = format!(
        r#"import {{ provideEcho }} from {};
import {{ ops }} from 'cordis:internal-bridge';
const context = ops.op_host_context_factory()(BigInt({}));
provideEcho(context, async (request, claims) => {{
  const owner = claims.owners[0];
  const reference = owner.borrow(context);
  const invoked = await reference.invoke({{ root: 0, nodes: [{{ kind: 'text', value: request.text }}] }});
  const stream = reference.openStream(0);
  let committed = false;
  const sending = stream.send({{ root: 0, nodes: [{{ kind: 'text', value: 'stream:v8-provider' }}] }})
    .then(() => {{ committed = true }});
  await ops.op_context_portable_capability_wait_checkpoint(BigInt({}), 1, 0);
  const blockedBeforeCredit = !committed;
  stream.grant(1);
  await sending;
  const streamed = await stream.recv();
  await stream.close();
  reference.close();
  await owner.release();
  return {{
    text: `${{invoked.nodes[invoked.root].value}}:${{streamed.nodes[streamed.root].value}}:${{blockedBeforeCredit}}`,
    bytes: request.suffix,
  }};
}});
ops.op_record_trace({{ portableCapabilityCallProvider: 'ready' }});
"#,
        serde_json::to_string(binding.as_str())?,
        serde_json::to_string(&instance.to_string())?,
        serde_json::to_string(&instance.to_string())?,
    );
    evaluate_function_plugin_operation(isolate, specifier, source, "activate").await
}

pub(super) async fn evaluate_portable_capability_matrix_provider(
    isolate: &mut JsRuntime,
    instance: u64,
) -> anyhow::Result<crate::v8_host::FixtureEvaluation> {
    let binding = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/portable/generated-echo.mjs");
    let binding = ModuleSpecifier::from_file_path(binding)
        .map_err(|_| anyhow::anyhow!("generated portable binding path is not a file URL"))?;
    let specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-v8-portable-capability-matrix-provider-{instance}.mjs"
    ))?;
    let source = format!(
        r#"import {{ descriptor, provideEcho }} from {};
import {{ providePortable }} from 'cordis:internal-portable';
import {{ ops }} from 'cordis:internal-bridge';
const context = ops.op_host_context_factory()(BigInt({}));
const trigger = Object.freeze({{ ...descriptor, service: 'cordis.test.generated.capability-trigger' }});
let retained;
const invokeRetained = async (text, suffix) => {{
  if (!retained) throw new Error('matrix provider has no retained capability');
  const ownerTransfers = retained.owner ? 1 : 0;
  const borrowedCalls = retained.reference ? 1 : 0;
  let futurePending = 1;
  const callbackFuture = retained.reference.invoke({{
    root: 0, nodes: [
      {{ kind: 'variant', value: ['matrix', 1] }},
      {{ kind: 'fields', value: [['text', 2], ['bytes', 3]] }},
      {{ kind: 'text', value: text }},
      {{ kind: 'bytes', value: [9, 8, 7] }},
    ],
  }});
  const invoked = await callbackFuture;
  let futuresSettled = 1;
  futurePending -= 1;
  let payloadValidations = 0;
  if (invoked.nodes[0]?.kind !== 'variant' || invoked.nodes[0].value[0] !== 'matrix' ||
      invoked.nodes[2]?.value !== text || invoked.nodes[3]?.value.join(',') !== '9,8,7') {{
    throw new Error('matrix callback record/variant/bytes mismatch');
  }}
  const callbackReceipt = invoked.nodes.at(-1)?.value;
  const receiptParts = callbackReceipt?.split('|');
  if (receiptParts?.length !== 5 || receiptParts[0] !== 'callback-entry' ||
      !receiptParts[1] || receiptParts[2] !== 'borrow' ||
      receiptParts[3] !== text || receiptParts[4] !== '1') {{
    throw new Error('matrix callback did not return the submitted borrow receipt');
  }}
  payloadValidations += 1;
  const stream = retained.reference.openStream(0);
  const peer = retained.reference.openStream(0);
  const typedRefusals = ops.op_context_portable_capability_pair_refusals();
  ops.op_record_trace({{ portableCapabilityTypedRefusals: typedRefusals }});
  await peer.close();
  let blockedBeforeCredit = true;
  let zeroCreditCheckpoints = 0;
  const streamed = [];
  for (const item of ['stream:v8-provider', 'stream:v8-provider:second']) {{
    let committed = false;
    const sending = stream.send({{
      root: 0, nodes: [{{ kind: 'text', value: item }}],
    }}).then(() => {{ committed = true }});
    await ops.op_context_portable_capability_wait_checkpoint(BigInt({}), 1, 0);
    zeroCreditCheckpoints += 1;
    blockedBeforeCredit &&= !committed;
    stream.grant(1);
    await sending;
    streamed.push(await stream.recv());
  }}
  if (streamed.map(packet => packet.nodes[packet.root].value).join(',') !==
      'stream:v8-provider,stream:v8-provider:second') {{
    throw new Error('matrix stream ordering mismatch');
  }}
  const pendingReceive = stream.recv();
  await ops.op_context_portable_capability_wait_checkpoint(BigInt({instance}), 0, 1);
  await stream.close();
  if (await pendingReceive !== undefined) throw new Error('closed stream returned a pending item');
  retained.reference.close();
  await retained.owner.release();
  retained = undefined;
  ops.op_record_trace({{
    portableCapabilityTypedRefusals: typedRefusals,
    portableCapabilityMatrixObservation: {{
    ownerTransfers, borrowedCalls, payloadValidations, callbackReceipt,
    futurePending, futuresSettled, zeroCreditCheckpoints, orderedItems: streamed.length,
    }}
  }});
  return {{
    text: `${{invoked.nodes[2].value}}:${{streamed[0].nodes[streamed[0].root].value}}:${{blockedBeforeCredit}}`,
    bytes: suffix,
  }};
}};
provideEcho(context, async (request, claims) => {{
  const owner = claims.owners[0];
  const reference = claims.borrows[0];
  if (!owner || !reference) throw new Error('matrix provider requires exact owner and borrow claims');
  retained = {{ owner, reference }};
  return {{ text: 'retained:v8', bytes: request.suffix }};
}});
providePortable(context, trigger, async packet => {{
  const text = packet.nodes[1].value;
  const suffix = packet.nodes[2].value;
  const response = await invokeRetained(text, suffix);
  return {{ root: 0, nodes: [
    {{ kind: 'fields', value: [['text', 1], ['bytes', 2]] }},
    {{ kind: 'text', value: response.text }},
    {{ kind: 'bytes', value: response.bytes }},
  ] }};
}});
ops.op_record_trace({{ portableCapabilityMatrixProvider: 'ready' }});
"#,
        serde_json::to_string(binding.as_str())?,
        serde_json::to_string(&instance.to_string())?,
        serde_json::to_string(&instance.to_string())?,
    );
    evaluate_function_plugin_operation(isolate, specifier, source, "activate").await
}

pub(super) async fn evaluate_portable_capability_matrix_source(
    isolate: &mut JsRuntime,
    instance: u64,
    source_identity: &str,
) -> anyhow::Result<crate::v8_host::FixtureEvaluation> {
    let binding = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/portable/generated-echo.mjs");
    let binding = ModuleSpecifier::from_file_path(binding)
        .map_err(|_| anyhow::anyhow!("generated portable binding path is not a file URL"))?;
    let specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-v8-portable-capability-matrix-source-{instance}.mjs"
    ))?;
    let source = format!(
        r#"import {{ capabilityContracts, resolveEcho }} from {};
import {{ issuePortableCapability }} from 'cordis:internal-portable';
import {{ ops }} from 'cordis:internal-bridge';
const context = ops.op_host_context_factory()(BigInt({}));
const target = resolveEcho(context);
const sourceIdentity = {};
let callbackOrdinal = 0;
const callback = role => async packet => {{
  const root = packet.nodes[packet.root];
  const textIndex = root.kind === 'fields'
    ? root.value.find(([name]) => name === 'text')?.[1]
    : 2;
  const text = packet.nodes[textIndex]?.value;
  if (typeof text !== 'string') throw new TypeError('matrix callback has no generated text');
  const receipt = `callback-entry|${{sourceIdentity}}|${{role}}|${{text}}|${{++callbackOrdinal}}`;
  ops.op_record_trace({{ portableCapabilityMatrixCallbackEntry: {{
    sourceIdentity, invocationIdentity: text, ordinal: callbackOrdinal, role,
  }} }});
  return {{
    ...packet,
    nodes: [...packet.nodes, {{ kind: 'text', value: receipt }}],
  }};
}};
const owner = issuePortableCapability(context, capabilityContracts.owner, callback('owner'));
const borrowOwner = issuePortableCapability(context, capabilityContracts.borrow, callback('borrow'));
const borrowed = borrowOwner.borrow(context);
const response = await target.invokeCall(
  {{ text: 'v8-source', suffix: [1, 2, 3] }},
  {{ owners: [owner], borrows: [borrowed] }},
);
ops.op_record_trace({{ portableCapabilityMatrixSource: response }});
"#,
        serde_json::to_string(binding.as_str())?,
        serde_json::to_string(&instance.to_string())?,
        serde_json::to_string(source_identity)?,
    );
    evaluate_function_plugin_operation(isolate, specifier, source, "activate").await
}

pub(super) async fn evaluate_portable_capability_matrix_stream_controller(
    isolate: &mut JsRuntime,
    instance: u64,
) -> anyhow::Result<crate::v8_host::FixtureEvaluation> {
    let binding = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/portable/generated-echo.mjs");
    let binding = ModuleSpecifier::from_file_path(binding)
        .map_err(|_| anyhow::anyhow!("generated portable binding path is not a file URL"))?;
    let specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-v8-portable-capability-matrix-stream-controller-{instance}.mjs"
    ))?;
    let source = format!(
        r#"import {{ assignStreamControlHalves, provideStreamControl, resolveEcho, streamControlPhase, streamDestinationClaims }} from {};
import {{ ops }} from 'cordis:internal-bridge';
const context = ops.op_host_context_factory()(BigInt({}));
const target = resolveEcho(context);
let receiver;
provideStreamControl(context, async (request, claims) => {{
  const phase = streamControlPhase(claims);
  if (phase === 'bootstrap') {{
    if (receiver) throw new Error('matrix stream controller was initialized twice');
    const owner = claims.owners[0];
    const halves = assignStreamControlHalves(owner.borrow(context).openStream(0).split());
    receiver = halves.source;
    return await target.invokeCall(request, streamDestinationClaims(owner, claims.borrows[0], halves));
  }}
  if (phase !== 'control' || !receiver) throw new Error('matrix stream controller is not initialized');
  receiver.grant(1);
  const item = await receiver.recv();
  if (!item || item.nodes[item.root]?.kind !== 'text') {{
    throw new Error('matrix stream controller expected one text item');
  }}
  return {{ text: item.nodes[item.root].value, bytes: request.suffix }};
}});
ops.op_record_trace({{ portableCapabilityMatrixStreamController: 'ready' }});
"#,
        serde_json::to_string(binding.as_str())?,
        serde_json::to_string(&instance.to_string())?,
    );
    evaluate_function_plugin_operation(isolate, specifier, source, "activate").await
}

pub(super) async fn evaluate_portable_capability_matrix_stream_bootstrap(
    isolate: &mut JsRuntime,
    instance: u64,
    source_identity: &str,
) -> anyhow::Result<crate::v8_host::FixtureEvaluation> {
    let binding = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/portable/generated-echo.mjs");
    let binding = ModuleSpecifier::from_file_path(binding)
        .map_err(|_| anyhow::anyhow!("generated portable binding path is not a file URL"))?;
    let specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-v8-portable-capability-matrix-stream-bootstrap-{instance}.mjs"
    ))?;
    let source = format!(
        r#"import {{ capabilityContracts, resolveStreamControl }} from {};
import {{ issuePortableCapability }} from 'cordis:internal-portable';
import {{ ops }} from 'cordis:internal-bridge';
const context = ops.op_host_context_factory()(BigInt({}));
const control = resolveStreamControl(context);
const sourceIdentity = {};
let callbackOrdinal = 0;
const callback = role => async packet => {{
  const root = packet.nodes[packet.root];
  const textIndex = root.value.find(([name]) => name === 'text')?.[1];
  const text = packet.nodes[textIndex]?.value;
  if (typeof text !== 'string') throw new TypeError('matrix stream callback has no generated text');
  const receipt = `callback-entry|${{sourceIdentity}}|${{role}}|${{text}}|${{++callbackOrdinal}}`;
  ops.op_record_trace({{ portableCapabilityMatrixCallbackEntry: {{
    sourceIdentity, invocationIdentity: text, ordinal: callbackOrdinal, role,
  }} }});
  return {{
    ...packet,
    nodes: [...packet.nodes, {{ kind: 'text', value: receipt }}],
  }};
}};
const owner = issuePortableCapability(context, capabilityContracts.owner, callback('owner'));
const borrowOwner = issuePortableCapability(context, capabilityContracts.borrow, callback('borrow'));
const borrowed = borrowOwner.borrow(context);
const response = await control.invokeCall(
  {{ text: 'v8-source', suffix: [1, 2, 3] }},
  {{ owners: [owner], borrows: [borrowed] }},
);
ops.op_record_trace({{ portableCapabilityMatrixStreamBootstrap: response }});
"#,
        serde_json::to_string(binding.as_str())?,
        serde_json::to_string(&instance.to_string())?,
        serde_json::to_string(source_identity)?,
    );
    evaluate_function_plugin_operation(isolate, specifier, source, "activate").await
}

pub(super) async fn evaluate_portable_capability_call_source(
    isolate: &mut JsRuntime,
    instance: u64,
) -> anyhow::Result<crate::v8_host::FixtureEvaluation> {
    #[cfg(feature = "test-support")]
    let callback_checkpoint = "await ops.op_context_portable_capability_callback_checkpoint();";
    #[cfg(not(feature = "test-support"))]
    let callback_checkpoint = "";
    let binding = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/portable/generated-echo.mjs");
    let binding = ModuleSpecifier::from_file_path(binding)
        .map_err(|_| anyhow::anyhow!("generated portable binding path is not a file URL"))?;
    let specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-v8-portable-capability-call-source-{instance}.mjs"
    ))?;
    let source = format!(
        r#"import {{ descriptor }} from {};
import {{ issuePortableCapability, providePortable, resolvePortable }} from 'cordis:internal-portable';
import {{ ops }} from 'cordis:internal-bridge';
const context = ops.op_host_context_factory()(BigInt({}));
const cycle = Object.freeze({{ ...descriptor, service: 'cordis.test.generated.cycle-source' }});
const target = resolvePortable(context, descriptor);
let callbackCount = 0;
const callback = async packet => {{
  callbackCount += 1;
  {callback_checkpoint}
  const text = packet.nodes[packet.root].value;
  if (text === 'domain-error') {{
    const error = new Error('fixture callback domain failure');
    error.code = 'fixture/callback-domain';
    throw error;
  }}
  if (text === 'callback-throw') throw new Error('fixture callback throw');
  if (text === 'codec-error') return {{ root: 9, nodes: [] }};
  return packet;
}};
providePortable(context, cycle, async packet => {{
  const owner = issuePortableCapability(context, descriptor, callback);
  const response = await target.invokeCall(packet, {{ owners: [owner] }});
  ops.op_record_trace({{ portableCapabilityCycleSource: {{ callbackCount }} }});
  return response;
}});
ops.op_record_trace({{ portableCapabilityCycleSource: {{ ready: true }} }});
"#,
        serde_json::to_string(binding.as_str())?,
        serde_json::to_string(&instance.to_string())?,
    );
    evaluate_function_plugin_operation(isolate, specifier, source, "activate").await
}

pub(super) async fn evaluate_portable_capability_call_consumer(
    isolate: &mut JsRuntime,
    instance: u64,
    request_text: &str,
) -> anyhow::Result<crate::v8_host::FixtureEvaluation> {
    let binding = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/portable/generated-echo.mjs");
    let binding = ModuleSpecifier::from_file_path(binding)
        .map_err(|_| anyhow::anyhow!("generated portable binding path is not a file URL"))?;
    let specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-v8-portable-capability-call-consumer-{instance}.mjs"
    ))?;
    let source = format!(
        r#"import {{ descriptor }} from {};
import {{ resolvePortable }} from 'cordis:internal-portable';
import {{ ops }} from 'cordis:internal-bridge';
const context = ops.op_host_context_factory()(BigInt({}));
const cycle = Object.freeze({{ ...descriptor, service: 'cordis.test.generated.cycle-source' }});
const service = resolvePortable(context, cycle);
const request = {{ root: 0, nodes: [
  {{ kind: 'fields', value: [['text', 1], ['suffix', 2]] }},
  {{ kind: 'text', value: {} }},
  {{ kind: 'bytes', value: [1, 2, 3] }},
] }};
let responsePacket;
try {{
  responsePacket = await service.invoke(request);
}} catch (error) {{
  ops.op_record_trace({{ portableCapabilityCallError: {{
    code: error.code,
    message: error.message,
    receipt: error.receipt,
  }} }});
  throw error;
}}
const response = {{
  text: responsePacket.nodes[1].value,
  bytes: responsePacket.nodes[2].value,
}};
const resources = ops.op_context_portable_capability_snapshot(BigInt({}));
ops.op_record_trace({{
  portableCapabilityCall: {{ response, resources }},
}});
"#,
        serde_json::to_string(binding.as_str())?,
        serde_json::to_string(&instance.to_string())?,
        serde_json::to_string(request_text)?,
        serde_json::to_string(&instance.to_string())?,
    );
    evaluate_function_plugin_operation(isolate, specifier, source, "activate").await
}

pub(super) async fn evaluate_portable_event_query_consumer(
    isolate: &mut JsRuntime,
    instance: u64,
    mode: V8PortableEventMode,
) -> anyhow::Result<crate::v8_host::FixtureEvaluation> {
    let binding = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/portable/generated-lookup.mjs");
    let binding = ModuleSpecifier::from_file_path(binding)
        .map_err(|_| anyhow::anyhow!("generated portable Event binding path is not a file URL"))?;
    let specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-v8-portable-event-consumer-{instance}.mjs"
    ))?;
    let (binding_name, value, raw_packet, context_instance) = match mode {
        V8PortableEventMode::Success => ("queryLookup", serde_json::json!("v8"), false, instance),
        V8PortableEventMode::ContractMismatch => (
            "queryIncompatibleLookup",
            serde_json::json!("v8"),
            false,
            instance,
        ),
        V8PortableEventMode::DomainFailure => {
            ("queryLookup", serde_json::json!("domain"), false, instance)
        }
        V8PortableEventMode::ListenerPanic => {
            ("queryLookup", serde_json::json!("panic"), false, instance)
        }
        V8PortableEventMode::CodecFailure => {
            ("queryLookup", serde_json::json!(17), false, instance)
        }
        V8PortableEventMode::CoreInvalidPacket => {
            ("queryLookup", serde_json::json!("unused"), true, instance)
        }
        V8PortableEventMode::MissingContext => {
            ("queryLookup", serde_json::json!("unused"), true, u64::MAX)
        }
    };
    let source = if raw_packet {
        format!(
            r#"import {{ LookupDescriptor }} from {};
import {{ PortableEventError }} from 'cordis:internal-portable';
import {{ ops }} from 'cordis:internal-bridge';
try {{
  const result = await ops.op_context_portable_event_query(BigInt({}), LookupDescriptor,
    {{ root: 0, nodes: [{{ kind: 'sequence', value: [999] }}] }});
  if (result.status === 'error') throw new PortableEventError(result.error);
}} catch (error) {{
  ops.op_record_trace({{ portableEventError: {{ name: error.name, kind: error.kind,
    code: error.code, message: error.message, diagnostic: error.diagnostic, receipt: error.receipt }} }});
}}
"#,
            serde_json::to_string(binding.as_str())?,
            serde_json::to_string(&context_instance.to_string())?,
        )
    } else {
        format!(
            r#"import {{ {} }} from {};
import {{ ops }} from 'cordis:internal-bridge';
const context = ops.op_host_context_factory()(BigInt({}));
try {{
  const answer = await {}(context, {});
  ops.op_record_trace({{ portableEvent: answer }});
}} catch (error) {{
  ops.op_record_trace({{ portableEventError: {{ name: error.name, kind: error.kind,
    code: error.code, message: error.message, diagnostic: error.diagnostic, receipt: error.receipt }} }});
}}
"#,
            binding_name,
            serde_json::to_string(binding.as_str())?,
            serde_json::to_string(&context_instance.to_string())?,
            binding_name,
            serde_json::to_string(&value)?,
        )
    };
    evaluate_function_plugin_operation(isolate, specifier, source, "activate").await
}

pub(super) async fn evaluate_portable_event_waterfall_consumer(
    isolate: &mut JsRuntime,
    instance: u64,
    mode: V8PortableWaterfallMode,
) -> anyhow::Result<crate::v8_host::FixtureEvaluation> {
    let binding = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/portable/generated-lookup.mjs");
    let binding = ModuleSpecifier::from_file_path(binding)
        .map_err(|_| anyhow::anyhow!("generated portable Event binding path is not a file URL"))?;
    let specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-v8-portable-event-waterfall-consumer-{instance}.mjs"
    ))?;
    let tail = match mode {
        V8PortableWaterfallMode::Success => "async value => `v8-tail:${value}`".to_owned(),
        V8PortableWaterfallMode::ListenerFailure
        | V8PortableWaterfallMode::ListenerCodec
        | V8PortableWaterfallMode::ListenerPanic =>
            "async value => `v8-tail:${value}`".to_owned(),
        V8PortableWaterfallMode::NextAlreadyUsed => "async value => `v8-tail:${value}`".to_owned(),
        V8PortableWaterfallMode::DomainFailure => {
            "async () => { const error = new Error('generated V8 tail domain refusal'); error.kind = 'listenerDomain'; error.code = 'fixture/v8-tail-domain'; throw error }".to_owned()
        }
        V8PortableWaterfallMode::CodecFailure => "async () => 'invalid-output'".to_owned(),
        V8PortableWaterfallMode::RuntimeThrow => {
            "async () => { throw new Error('generated V8 tail runtime throw') }".to_owned()
        }
        #[cfg(feature = "test-support")]
        V8PortableWaterfallMode::Pending => format!("async () => {{ ops.op_context_portable_waterfall_checkpoint(BigInt('{instance}')); while (true) {{}} }}"),
    };
    let listener_failure_input = match mode {
        V8PortableWaterfallMode::ListenerFailure => Some("matrix-failure"),
        V8PortableWaterfallMode::ListenerCodec => Some("matrix-codec"),
        V8PortableWaterfallMode::ListenerPanic => Some("matrix-panic"),
        _ => None,
    };
    let invocation = if let Some(input) = listener_failure_input {
        format!(
            r#"try {{
  await waterfallLookup(context, {input}, {tail});
  throw new Error('expected portable Event listener failure');
}} catch (error) {{
  ops.op_record_trace({{ portableEventWaterfallError: {{ name: error.name, kind: error.kind,
    code: error.code, message: error.message, diagnostic: error.diagnostic, receipt: error.receipt }} }});
}}"#,
            input = serde_json::to_string(input)?,
            tail = tail,
        )
    } else if matches!(mode, V8PortableWaterfallMode::NextAlreadyUsed) {
        format!(
            "const output = await waterfallLookup(context, 'double-next', {tail});\nops.op_record_trace({{ portableEventNextAlreadyUsed: output }});",
            tail = tail,
        )
    } else {
        format!(
            "const output = await waterfallLookup(context, 'v8', {tail});\nops.op_record_trace({{ portableEventWaterfall: output }});",
            tail = tail,
        )
    };
    let source = format!(
        r#"import {{ waterfallLookup }} from {};
import {{ ops }} from 'cordis:internal-bridge';
const context = ops.op_host_context_factory()(BigInt({}));
{invocation}
"#,
        serde_json::to_string(binding.as_str())?,
        serde_json::to_string(&instance.to_string())?,
        invocation = invocation,
    );
    evaluate_function_plugin_operation(isolate, specifier, source, "activate").await
}

pub(super) async fn evaluate_portable_event_listener(
    isolate: &mut JsRuntime,
    instance: u64,
    mode: V8PortableEventListenerMode,
) -> anyhow::Result<crate::v8_host::FixtureEvaluation> {
    let binding = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/portable/generated-lookup.mjs");
    let binding = ModuleSpecifier::from_file_path(binding)
        .map_err(|_| anyhow::anyhow!("generated portable Event binding path is not a file URL"))?;
    let specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-v8-portable-event-listener-{instance}.mjs"
    ))?;
    let (registration, handler, label) = match mode {
        V8PortableEventListenerMode::Observer => (
            "onLookupObserver",
            "async value => { if (value === 'observe-error') { const error = new Error('V8 observer received the arguments'); error.kind = 'listenerDomain'; error.code = 'lookup/v8-observed'; throw error; } }",
            "observer",
        ),
        V8PortableEventListenerMode::Mapper => (
            "onLookupMapper",
            "async value => `${value}:v8-mapped`",
            "mapper",
        ),
        V8PortableEventListenerMode::Query => (
            "onLookupQuery",
            "async value => { globalThis.__portablePendingResolve?.(); delete globalThis.__portablePendingResolve; if (value === 'domain-v8-provider' || value === 'domain' || value === 'domain-wasm') { const error = new Error('V8 responder refused the lookup'); error.kind = 'listenerDomain'; error.code = 'lookup/v8-refused'; throw error; } return `v8:${value}` }",
            "query",
        ),
        V8PortableEventListenerMode::QueryPanic => (
            "onLookupQuery",
            "async () => { throw new Error('V8 query provider panic') }",
            "query-panic",
        ),
        V8PortableEventListenerMode::PendingQuery => (
            "onLookupQuery",
            "async () => { ops.op_context_portable_event_checkpoint(); return new Promise(resolve => { globalThis.__portablePendingResolve = () => resolve('stale') }) }",
            "pending-query",
        ),
        V8PortableEventListenerMode::Around => (
            "onLookupAround",
            "async (value, next) => `${await next.call(`${value}:v8`)}:return`",
            "around",
        ),
        V8PortableEventListenerMode::AroundDoubleNext => (
            "onLookupAround",
            "async (value, next) => { await next.call(`${value}:v8`); return next.call(value) }",
            "around-double-next",
        ),
        V8PortableEventListenerMode::ControlledAround => (
            "onLookupAround",
            "async (value, next) => { const output = await next.call(`${value}:v8`); await globalThis.__portableListenerRegistration.remove(); let repeat; try { await globalThis.__portableListenerRegistration.remove() } catch (error) { repeat = error.kind } return `${output}:removed:${repeat}` }",
            "controlled-around",
        ),
        V8PortableEventListenerMode::RestartProbe => (
            "onLookupAround",
            "async (value, next) => { const output = await next.call(`${value}:v8`); if (value === 'double-next') { try { await next.call(value); throw new Error('second Next unexpectedly succeeded') } catch (error) { if (error.kind !== 'nextAlreadyUsed') throw error; return `${output}:second=${error.kind}` } } if (value === 'matrix-failure') { const error = new Error('V8 Around provider refused after Next'); error.kind = 'listenerDomain'; error.code = 'matrix/around-v8'; throw error; } if (value === 'matrix-codec') return 'invalid-output'; if (value === 'matrix-panic') throw new Error('V8 Around provider panic'); return `${output}:return` }",
            "restart-probe",
        ),
        #[cfg(feature = "test-support")]
        V8PortableEventListenerMode::UnavailableQuery => (
            "onLookupQuery",
            "async value => `unreachable:${value}`",
            "unavailable-query",
        ),
        #[cfg(feature = "test-support")]
        V8PortableEventListenerMode::UnavailableAround => (
            "onLookupAround",
            "async (value, next) => next.call(value)",
            "unavailable-around",
        ),
        #[cfg(feature = "test-support")]
        V8PortableEventListenerMode::ClosedQuery => (
            "onLookupQuery",
            "async value => `unreachable:${value}`",
            "closed-query",
        ),
        #[cfg(feature = "test-support")]
        V8PortableEventListenerMode::ClosedAround => (
            "onLookupAround",
            "async (value, next) => next.call(value)",
            "closed-around",
        ),
        #[cfg(feature = "test-support")]
        V8PortableEventListenerMode::PendingAround => (
            "onLookupAround",
            "async (value, next) => { const tail = next.call(`${value}:v8`); ops.op_context_portable_event_checkpoint(); await tail; return new Promise(() => {}) }",
            "pending-around",
        ),
    };
    let source = format!(
        r#"import {{ {} }} from {};
import {{ ops }} from 'cordis:internal-bridge';
const context = ops.op_host_context_factory()(BigInt({}));
const previousRegistration = globalThis.__portableListenerRegistration;
globalThis.__portableListenerRegistration = {}(context, {});
const label = {};
const trace = {{ portableEventListener: label }};
if (label === 'restart-probe' && previousRegistration !== undefined) {{
  try {{ await previousRegistration.remove(); trace.previousRegistration = 'removed' }}
  catch (error) {{ trace.previousRegistration = error.kind }}
}}
ops.op_record_trace(trace);
"#,
        registration,
        serde_json::to_string(binding.as_str())?,
        serde_json::to_string(&instance.to_string())?,
        registration,
        handler,
        serde_json::to_string(label)?,
    );
    #[cfg(feature = "test-support")]
    let unavailable = matches!(
        mode,
        V8PortableEventListenerMode::UnavailableQuery
            | V8PortableEventListenerMode::UnavailableAround
    );
    #[cfg(feature = "test-support")]
    if unavailable {
        isolate
            .op_state()
            .borrow_mut()
            .borrow_mut::<crate::v8_host::DomainState>()
            .portable_event_unavailable_instances
            .insert(instance);
    }
    let result = evaluate_function_plugin_operation(isolate, specifier, source, "activate").await;
    #[cfg(feature = "test-support")]
    if unavailable {
        isolate
            .op_state()
            .borrow_mut()
            .borrow_mut::<crate::v8_host::DomainState>()
            .portable_event_unavailable_instances
            .remove(&instance);
    }
    result
}

#[cfg(feature = "test-support")]
fn test_active_waterfall_label(label: &str) -> bool {
    matches!(label, "active-waterfall" | "active-waterfall-double")
}

#[cfg(not(feature = "test-support"))]
fn test_active_waterfall_label(_: &str) -> bool {
    false
}

pub(super) fn test_guest_provider_checkpoint(label: &str) -> bool {
    test_active_waterfall_label(label)
        || (cfg!(feature = "test-support") && label == "pending-provider")
}

pub(super) async fn evaluate_portable_service_provider(
    isolate: &mut JsRuntime,
    instance: u64,
    label: &str,
) -> anyhow::Result<crate::v8_host::FixtureEvaluation> {
    let binding = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/portable/generated-echo.mjs");
    let binding = ModuleSpecifier::from_file_path(binding)
        .map_err(|_| anyhow::anyhow!("generated portable binding path is not a file URL"))?;
    let specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-v8-portable-provider-{instance}.mjs"
    ))?;
    let event_binding = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/portable/generated-lookup.mjs");
    let event_binding = ModuleSpecifier::from_file_path(event_binding)
        .map_err(|_| anyhow::anyhow!("generated portable Event binding path is not a file URL"))?;
    #[cfg(feature = "test-support")]
    if label == "active-waterfall-double" {
        isolate
            .op_state()
            .borrow_mut()
            .borrow_mut::<crate::v8_host::DomainState>()
            .test_double_waterfall_resume = true;
    }
    #[cfg(feature = "test-support")]
    let test_behavior = if label == "pending-provider" {
        format!(
            "ops.op_context_portable_pending_provider_checkpoint(BigInt('{instance}')); return new Promise(() => {{}});"
        )
    } else if label == "releasable-provider" {
        "await ops.op_context_portable_capability_callback_checkpoint();".into()
    } else if test_active_waterfall_label(label) {
        format!(
            r#"if (label === 'active-waterfall' || label === 'active-waterfall-double') {{
    const text = await waterfallLookup(context, request.text, async value => {{
      ops.op_context_portable_waterfall_checkpoint(BigInt('{instance}'));
      return `${{value}}:v8-active-tail`;
    }});
    return {{ text, bytes: request.suffix }};
  }}"#
        )
    } else {
        String::new()
    };
    #[cfg(not(feature = "test-support"))]
    let test_behavior = String::new();
    let source = format!(
        r#"import {{ provideEcho }} from {};
import {{ waterfallLookup }} from {};
import {{ ops }} from 'cordis:internal-bridge';
const context = ops.op_host_context_factory()(BigInt({}));
const label = {};
provideEcho(context, async request => {{
  {test_behavior}
  if (request.text === 'domain' || request.text === 'fail-wasm') {{
    const error = new Error(`domain request rejected by ${{label}}`);
    error.code = 'echo/rejected';
    throw error;
  }}
  return {{
    text: `${{request.text}}:${{label}}`,
    bytes: [...request.suffix].reverse(),
  }};
}});
ops.op_record_trace({{ portableProvider: label }});
"#,
        serde_json::to_string(binding.as_str())?,
        serde_json::to_string(event_binding.as_str())?,
        serde_json::to_string(&instance.to_string())?,
        serde_json::to_string(label)?,
    );
    evaluate_function_plugin_operation(isolate, specifier, source, "activate").await
}

pub(super) async fn evaluate_portable_event_callback(
    isolate: &mut JsRuntime,
    callback: u32,
    args: ValuePacket,
    next: Option<PortableNext>,
    mut cancelled: oneshot::Receiver<()>,
    checkpoint: Option<&V8ActorBarrier>,
) -> anyhow::Result<Option<crate::v8_host::PortableEventCallbackOutcome>> {
    let request = crate::v8_host::PortablePacketProjection::try_from(args)?;
    let (dispatcher, invocation_id) = {
        let state = isolate.op_state();
        let mut state = state.borrow_mut();
        let domain = state.borrow_mut::<crate::v8_host::DomainState>();
        let dispatcher = domain
            .portable_event_dispatcher
            .clone()
            .ok_or_else(|| anyhow::anyhow!("portable Event dispatcher is absent"))?;
        if domain.portable_event_invocation.is_some() {
            anyhow::bail!("portable Event invocation slot is occupied");
        }
        let invocation_id = domain
            .next_portable_event_invocation
            .checked_add(1)
            .context("portable Event invocation overflow")?;
        let owner_instance = domain
            .portable_event_callbacks
            .get(&callback)
            .map_or(0, |record| record.instance);
        let next_handle = match next {
            Some(next) => {
                let handle = domain
                    .next_portable_event_next
                    .checked_add(1)
                    .context("portable Event Next handle overflow")?;
                domain.next_portable_event_next = handle;
                let previous =
                    domain.insert_portable_event_next(handle, invocation_id, owner_instance, next);
                assert!(previous.is_none(), "portable Event Next handle collision");
                Some(handle)
            }
            None => None,
        };
        domain.next_portable_event_invocation = invocation_id;
        domain.portable_event_invocation =
            Some(crate::v8_host::PortableEventInvocationProjection {
                invocation: invocation_id,
                callback,
                request,
                next: next_handle,
            });
        domain.portable_event_active_next = next_handle;
        (dispatcher, invocation_id)
    };
    let dispatched = {
        let interrupted = async {
            match checkpoint {
                Some(checkpoint) => checkpoint.wait_released().await,
                None => std::future::pending().await,
            }
        };
        let evaluation = async {
            let call = isolate.call(&dispatcher);
            let result = isolate
                .with_event_loop_promise(call, deno_core::PollEventLoopOptions::default())
                .await;
            if checkpoint.is_some_and(|checkpoint| checkpoint.inner.state.lock().entered)
                && matches!(
                    &result,
                    Err(error)
                        if matches!(
                            *error.0,
                            deno_core::error::CoreErrorKind::PendingPromiseResolution
                        )
                )
            {
                return std::future::pending().await;
            }
            result.context("evaluate portable Event listener invocation")
        };
        tokio::select! {
            result = evaluation => Some(result),
            _ = interrupted => Some(Err(anyhow::anyhow!("portable Event listener execution interrupted"))),
            _ = &mut cancelled => None,
        }
    };
    let outcome = {
        let state = isolate.op_state();
        let mut state = state.borrow_mut();
        let domain = state.borrow_mut::<crate::v8_host::DomainState>();
        domain.portable_event_invocation.take();
        domain.portable_event_active_invocation.take();
        domain.portable_event_active_callback.take();
        domain.portable_event_active_next.take();
        domain.remove_portable_event_next_for_invocation(invocation_id);
        domain.portable_event_outcome.take()
    };
    let Some(dispatched) = dispatched else {
        return Ok(None);
    };
    dispatched?;
    outcome
        .map(Some)
        .ok_or_else(|| anyhow::anyhow!("portable Event listener produced no outcome"))
}
