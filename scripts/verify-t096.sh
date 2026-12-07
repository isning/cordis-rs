#!/usr/bin/env bash
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root"

inventory="$(cargo test --locked -p cordis-wasm-prototype --features test-support \
  --test t096_rust_wasm_bidirectional -- --list)"
test "$(grep -c ': test$' <<<"$inventory")" -eq 1
grep -Fxq \
  'generated_native_and_component_adapters_interoperate_both_directions: test' \
  <<<"$inventory"

receipt_log="$repo_root/target/t096/receipt.log"
mkdir -p "$(dirname "$receipt_log")"
cargo test --locked -p cordis-wasm-prototype --features test-support \
  --test t096_rust_wasm_bidirectional \
  generated_native_and_component_adapters_interoperate_both_directions \
  -- --exact --nocapture 2>&1 | tee "$receipt_log"

node - "$receipt_log" <<'NODE'
const fs = require('node:fs')
const line = fs.readFileSync(process.argv[2], 'utf8').split('\n')
  .find(line => line.startsWith('T096_RECEIPT='))
if (!line) throw new Error('T096 structured receipt is absent')
const receipt = JSON.parse(line.slice('T096_RECEIPT='.length))
const shutdowns = [
  'native-service-provider', 'component-service-consumer',
  'replacement-native-service-provider', 'component-event-consumer',
  'component-event-error-consumer', 'native-event-provider',
  'component-service-provider', 'native-service-consumer',
  'replacement-component-service-provider', 'component-event-provider',
  'native-event-consumer', 'replacement-component-event-provider',
  'observation-owner',
  'post-cleanup-observation-probe',
].map(occurrence => ({occurrence, claim: 'won', finalState: 'disposed', cleanupFailures: 0}))
const expected = {
  ticket: 'T096',
  authority: 'core-service-event-stores',
  artifacts: {
    component: '405df3b5d4a2d1b533c3f8a8617f98a55800c837e1a56be3c5a63d58d5f64f06',
    world: '2f50d1670fbf5a0cbf8e69d429d766291a2ffc46d8d49cf710365837d38107c6',
    serviceBinding: '5f9b25f102f85da5b2ff2626cb84687101d13a2f00cd53c7910627d280b97373',
    eventBinding: '3107492f6f191347a471c386649e7db6d23f6355d9e41e0461860cdde1e130c3',
  },
  contracts: {
    service: {namespace: 'cordis.test', package: 'generated', interface: 'echo', version: '1.0.0', schemaSha256: '3857e2358d9a8b771cf95b483f10d3f9cecc8a03e09e5d4d0546cca36c5ebc52'},
    eventArgs: {namespace: 'cordis.test', package: 'events', interface: 'lookup-args', version: '1.0.0', schemaSha256: '688565152ac6617bbb2e9cb1640b303e22abe679fe2aae91f31915f67be0c973'},
    eventOutput: {namespace: 'cordis.test', package: 'events', interface: 'lookup-output', version: '1.0.0', schemaSha256: '82f0ef16576d66063a4d1394ffcb442f449a527a67669daf3f0cb8be6610afbc'},
  },
  forward: {
    service: {text: 'from-wasm!', bytes: [3, 2, 1]},
    serviceError: 'provider:echo/refused:requested Component domain failure',
    staleOccurrence: 'portable:stale-occurrence',
    event: 'from-wasm-event:native',
    eventError: {kind: 'returned-error', code: 'lookup/native-refused', message: 'native responder refused the lookup'},
  },
  reverse: {
    service: {text: 'from-native!', bytes: [3, 2, 1]},
    serviceError: {kind: 'provider', code: 'echo/wasm-refused', message: 'requested Wasm provider failure'},
    staleOccurrence: {kind: 'staleOccurrence', service: 'cordis.test.generated.echo'},
    replacementService: {text: 'fresh!', bytes: [8, 7]},
    event: 'from-native:wasm',
    eventError: {kind: 'returnedError', code: 'lookup/wasm-refused', message: 'Wasm responder refused the lookup'},
    replacementEvent: 'replacement:wasm',
  },
  loaderShutdowns: shutdowns,
  eventStore: {registered: 3, unregistered: 3, live: 0},
  observerCleanup: {deliveredBeforeCleanup: 6, captureDropped: true, postCleanupDeliveries: 0},
  terminalFibers: 1,
  terminalServices: 0,
  terminalWasm: {stores: 0, instances: 0, futures: 0, streams: 0, handles: 0, resources: 0, waterfallSuspensions: 0},
}
if (JSON.stringify(receipt) !== JSON.stringify(expected)) {
  throw new Error(`T096 receipt differs\nexpected=${JSON.stringify(expected)}\nactual=${JSON.stringify(receipt)}`)
}
NODE

node crates/cordis-js-exact-prototype/scripts/generate-portable-echo.mjs --check
node crates/cordis-executor/scripts/generate-portable-event.mjs --check
node crates/cordis-wasm-prototype/scripts/generate-portable-echo-wasm.mjs --check
node crates/cordis-wasm-prototype/scripts/generate-portable-abi-wit.mjs --check
sha256sum -c - <<'HASHES'
405df3b5d4a2d1b533c3f8a8617f98a55800c837e1a56be3c5a63d58d5f64f06  crates/cordis-wasm-prototype/tests/fixtures/rust-guest.component.wasm
2f50d1670fbf5a0cbf8e69d429d766291a2ffc46d8d49cf710365837d38107c6  crates/cordis-wasm-prototype/wit/world.wit
5f9b25f102f85da5b2ff2626cb84687101d13a2f00cd53c7910627d280b97373  crates/cordis-js-exact-prototype/fixtures/portable/generated_echo.rs
3107492f6f191347a471c386649e7db6d23f6355d9e41e0461860cdde1e130c3  crates/cordis-executor/fixtures/portable/generated_lookup.rs
HASHES

if [[ "${CORDIS_T096_REBUILD_FIXTURE:-0}" == "1" ]]; then
  bash scripts/build-component-fixtures.sh rust --verify
fi
grep -Fq 'Core' docs/prototypes/t096-rust-wasm-bidirectional.md
grep -Fq 'LoadPlan' docs/prototypes/t096-rust-wasm-bidirectional.md
git diff --check
