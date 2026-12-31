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
const lines = fs.readFileSync(process.argv[2], 'utf8').split(/\r?\n/)
  .filter(line => line.startsWith('T096_RECEIPT='))
if (lines.length !== 1) throw new Error('T096 requires exactly one structured receipt')
const receipt = JSON.parse(lines[0].slice('T096_RECEIPT='.length))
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
    component: '8cc23fd02080d5f2b81ed0c30305d6783778d896dc5a9514ed036b104d297687',
    world: 'e384f25a454c83b0ea4d51248df1f36d71addc8d2de39953077ac6306626c73f',
    serviceBinding: 'c30fee12a94739d58589dadd3d1f98483de5efb646d9c5893b2d5128bade9ff7',
    eventBinding: '8f56adf744f9f3974002d75ffb804a8a5472092a6b0d38fbe8e272c770441a40',
  },
  contracts: {
    service: {namespace: 'cordis.test', package: 'generated', interface: 'echo', version: '1.0.0', schemaSha256: '3857e2358d9a8b771cf95b483f10d3f9cecc8a03e09e5d4d0546cca36c5ebc52'},
    eventArgs: {namespace: 'cordis.test', package: 'events', interface: 'lookup-args', version: '1.0.0', schemaSha256: '26acea4f5e350d349c7bcbaad3af9e7144e7fe71c83b19089a7008a3d490a54e'},
    eventOutput: {namespace: 'cordis.test', package: 'events', interface: 'lookup-output', version: '1.0.0', schemaSha256: '6e056ced03dd062bcab89aec132204ecba4f9eacebf6b822eb107ee029be5fad'},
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
if command -v sha256sum >/dev/null 2>&1; then
  sha256_check=(sha256sum -c -)
else
  sha256_check=(shasum -a 256 -c -)
fi
"${sha256_check[@]}" <<'HASHES'
8cc23fd02080d5f2b81ed0c30305d6783778d896dc5a9514ed036b104d297687  crates/cordis-wasm-prototype/tests/fixtures/rust-guest.component.wasm
e384f25a454c83b0ea4d51248df1f36d71addc8d2de39953077ac6306626c73f  crates/cordis-wasm-prototype/wit/world.wit
c30fee12a94739d58589dadd3d1f98483de5efb646d9c5893b2d5128bade9ff7  crates/cordis-js-exact-prototype/fixtures/portable/generated_echo.rs
8f56adf744f9f3974002d75ffb804a8a5472092a6b0d38fbe8e272c770441a40  crates/cordis-executor/fixtures/portable/generated_lookup.rs
HASHES

if [[ "${CORDIS_T096_REBUILD_FIXTURE:-0}" == "1" ]]; then
  bash scripts/build-component-fixtures.sh rust --verify
fi
grep -Fq 'Core' docs/prototypes/t096-rust-wasm-bidirectional.md
grep -Fq 'LoadPlan' docs/prototypes/t096-rust-wasm-bidirectional.md
git diff --check
