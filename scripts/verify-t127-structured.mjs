#!/usr/bin/env node

import { readFileSync } from 'node:fs'

const read = path => readFileSync(new URL(`../${path}`, import.meta.url), 'utf8')
const sources = {
  core: read('crates/cordis-core/src/events/types.rs'),
  foreign: read('crates/cordis-executor/src/foreign.rs'),
  v8Host: read('crates/cordis-js-exact-prototype/src/host.js'),
  v8Bridge: read('crates/cordis-js-exact-prototype/src/v8_host.rs') + read('crates/cordis-js-exact-prototype/src/portable_ops/event.rs'),
  wasmBridge: read('crates/cordis-executor/src/wasm_executor.rs') + read('crates/cordis-executor/src/wasm_executor.rs'),
  guest: read('crates/cordis-executor/fixtures/rust-guest/src/lib.rs'),
  matrix: read('crates/cordis-loader/tests/loader_polyglot_suite/polyglot_conformance_matrix.rs'),
}

function requireText(source, text, label) {
  if (!source.includes(text)) throw new Error(`T127 structured verifier: missing ${label}`)
}

requireText(sources.core, 'Invocation(InvocationFailure)', 'Core Invocation failure variant')
requireText(sources.foreign, 'pub async fn resume_invocation(', 'foreign typed resume seam')
requireText(sources.v8Host, "status: 'next', receipt: error.nextReceipt", 'V8 opaque failure receipt')
requireText(sources.v8Host, 'portableEventFailure(record, completed.error)', 'V8 structured waterfall failure path')
requireText(sources.v8Host, 'op_context_portable_event_consume_failure_receipt(record.foreign, error.receipt)', 'V8 structured waterfall receipt consumption')
requireText(sources.v8Bridge, 'fn project_waterfall_error(', 'V8 structured waterfall projection')
requireText(sources.v8Bridge, 'failure.registration_id().cloned()', 'V8 exact listener identity')
requireText(sources.wasmBridge, 'WasmWaterfallFailureObservation', 'Wasm structured failure observation')
requireText(sources.guest, 'Error::InvocationFailure(failure)', 'generated WIT invocation failure')
requireText(sources.guest, 'ValueNode::Fields(vec![', 'guest structured query failure packet')
requireText(sources.matrix, 'assert_eq!(failure.receipt, original_provider_id)', 'nine-cell exact Around receipt')
requireText(sources.matrix, 'assert_eq!(receipt.failure.receipt, receipt.provider_id)', 'matrix receipt assertion')

const forbiddenRustCalls = [
  ['strip_prefix', /\.strip_prefix\s*\(/],
  ['split_once', /\.(?:r?split_once)\s*\(/],
  ['numeric parse', /\.parse\s*(?:::\s*<[^>]+>)?\s*\(/],
]
for (const [name, pattern] of forbiddenRustCalls) {
  for (const lane of ['guest', 'matrix']) {
    if (pattern.test(sources[lane])) {
      throw new Error(`T127 structured verifier: ${lane} reconstructs failure via ${name}`)
    }
  }
}

const forbiddenBoundaryReconstruction = [
  /diagnostic\s*\.\s*(?:split|match|replace|slice|substring)\s*\(/,
  /JSON\.parse\s*\(/,
  /serde_json::from_str/,
]
for (const pattern of forbiddenBoundaryReconstruction) {
  for (const lane of ['core', 'foreign', 'v8Host', 'v8Bridge', 'wasmBridge']) {
    if (pattern.test(sources[lane])) {
      throw new Error(`T127 structured verifier: ${lane} reconstructs a boundary failure`)
    }
  }
}

console.log('PASS T127 structured failure schema and no-reconstruction rivals')
