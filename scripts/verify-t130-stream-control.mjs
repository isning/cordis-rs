#!/usr/bin/env node

import { readFileSync } from 'node:fs'

const source = readFileSync(new URL('../crates/cordis-executor/tests/wasm_runtime_suite/wasm_sdk_dual_build.rs', import.meta.url), 'utf8')
const actor = readFileSync(new URL('../crates/cordis-js-exact-prototype/src/actor/portable_guest.rs', import.meta.url), 'utf8')
const v8Test = readFileSync(new URL('../crates/cordis-js-exact-prototype/tests/portable_capability_v8.rs', import.meta.url), 'utf8')
const core = readFileSync(new URL('../crates/cordis-core/src/capability/tests.rs', import.meta.url), 'utf8')
const wasmGuest = readFileSync(new URL('../crates/cordis-executor/fixtures/rust-guest/src/lib.rs', import.meta.url), 'utf8')
const schema = JSON.parse(readFileSync(new URL('../crates/cordis-js-exact-prototype/fixtures/portable/echo.contract.json', import.meta.url)))
const required = [
  'exercise_generated_wasm_stream',
  'generated_capability_adapters_complete_all_nine_provider_consumer_cells',
  'one_catalog_load_plan_owns_all_nine_generated_capability_cells',
  'generated_wasm_stream_waiting_sender_joins_provider_disposal',
  'generated_wasm_stream_hard_interrupt_joins_waiting_sender_and_preserves_peer',
  'generated_wasm_stream_restart_stales_old_sender_without_rebinding',
  'generated_wasm_stream_controller_restart_and_interrupt_require_fresh_bootstrap',
  'generated_rust_stream_controller_restart_and_interrupt_require_fresh_bootstrap',
  'generated_v8_stream_controller_restart_and_interrupt_require_fresh_bootstrap',
  'generated_wasm_stream_caller_cancel_releases_waiting_send',
  'harness_shutdown_joins_zero_credit_sender',
  'harness_shutdown_joins_pending_source_control_receive_after_zero_credit_checkpoint',
]

function body(name) {
  const start = source.indexOf(`fn ${name}(`)
  if (start < 0) throw new Error(`T130 required path is absent: ${name}`)
  const open = source.indexOf('{', start)
  let depth = 0
  for (let offset = open; offset < source.length; offset += 1) {
    if (source[offset] === '{') depth += 1
    if (source[offset] === '}' && --depth === 0) return source.slice(open, offset + 1)
  }
  throw new Error(`T130 path has no complete body: ${name}`)
}

if (source.includes('fn poll_once') || source.includes('poll_once(')) {
  throw new Error('T130 native readiness uses a noop poll instead of a Core checkpoint')
}
const matrixProviderStart = actor.indexOf('async fn evaluate_portable_capability_matrix_provider')
const matrixProviderEnd = actor.indexOf('async fn evaluate_portable_capability_matrix_source', matrixProviderStart)
if (matrixProviderStart < 0 || matrixProviderEnd < 0) throw new Error('T130 V8 matrix provider boundary is absent')
const matrixProvider = actor.slice(matrixProviderStart, matrixProviderEnd)
if (!matrixProvider.includes('op_context_portable_capability_wait_checkpoint') || matrixProvider.includes('await Promise.resolve()')) {
  throw new Error('T130 V8 destination readiness lacks the retained Core checkpoint')
}
const protocol = schema.streamControl?.protocol
if (JSON.stringify(protocol?.bootstrap) !== JSON.stringify({ owners: 1, borrows: 1, senders: 0, receivers: 0 }) ||
    JSON.stringify(protocol?.control) !== JSON.stringify({ owners: 0, borrows: 0, senders: 0, receivers: 0 }) ||
    JSON.stringify(protocol?.destination) !== JSON.stringify({ owners: 1, borrows: 1, senders: 1, receivers: 0 }) ||
    protocol?.sourceRetains !== 'receiver' || protocol?.destinationReceives !== 'sender') {
  throw new Error('T130 canonical stream-control protocol semantics are absent')
}
for (const evidence of [
  'assignStreamControlHalves',
  'streamDestinationClaims',
  "phase === 'bootstrap'",
  "phase !== 'control'",
]) {
  if (!actor.includes(evidence)) throw new Error(`T130 V8 adapter ignores generated protocol semantics: ${evidence}`)
}
for (const evidence of [
  'generated_assign_stream_control_halves',
  'GENERATED_STREAM_DESTINATION_SENDERS',
]) {
  if (!source.includes(evidence)) throw new Error(`T130 native/Wasm adapter ignores generated protocol semantics: ${evidence}`)
}
for (const evidence of [
  'generated_echo::assign_stream_control_halves',
  'generated_echo::StreamControlPhase::Destination',
]) {
  if (!wasmGuest.includes(evidence)) throw new Error(`T130 Wasm adapter ignores generated protocol semantics: ${evidence}`)
}
const halfTestStart = core.indexOf('async fn portable_call_moves_one_stream_half_and_cross_generation_credit_unblocks_send')
const halfTestEnd = core.indexOf('\n#[tokio::test]', halfTestStart + 10)
if (halfTestStart < 0 || halfTestEnd < 0) throw new Error('T130 typed half test boundary is absent')
const halfTest = core.slice(halfTestStart, halfTestEnd)
for (const evidence of ['attach_stream_sender', 'attach_stream_receiver', 'rollback()', 'destination owns sender', 'destination owns receiver']) {
  if (!halfTest.includes(evidence)) throw new Error(`T130 typed half evidence is absent: ${evidence}`)
}
for (const evidence of ['crossPairRejected', 'missingPairRejected', 'different stream pairs', 'stale capability sender']) {
  if (!actor.includes(evidence)) throw new Error(`T130 crossed/missing pair refusal is absent: ${evidence}`)
}
for (const evidence of ['portableCapabilityTypedRefusals', '"crossPairRejected": true', '"missingPairRejected": true']) {
  if (!v8Test.includes(evidence)) throw new Error(`T130 executed typed-refusal assertion is absent: ${evidence}`)
}

for (const name of required) {
  const text = body(name)
  if (/yield_now|sleep\(|timeout\(|while\s+.*waiting_senders/s.test(text)) {
    throw new Error(`T130 path uses polling or time as correctness: ${name}`)
  }
}

const exercise = body('exercise_generated_wasm_stream')
if (!exercise.includes('wait_for_portable_stream_waiters(1, 0)')) {
  throw new Error('T130 ordered stream path lacks the retained zero-credit checkpoint')
}
if (!exercise.includes('for index in 0..2')) {
  throw new Error('T130 ordered stream path no longer proves two-item ordering')
}

const matrix = body('one_catalog_load_plan_owns_all_nine_generated_capability_cells')
for (const evidence of ['catalog.bindings().len(), 20', 'outcome.entries().len(), 20', 'verify_capability_shutdown(']) {
  if (!matrix.includes(evidence)) throw new Error(`T130 combined graph evidence is absent: ${evidence}`)
}

if (!body('verify_capability_shutdown').includes('T128_EVIDENCE_MANIFEST=')) {
  throw new Error('T130 combined graph is missing the shutdown manifest')
}

console.log('PASS T130 generated stream-control source contract')
