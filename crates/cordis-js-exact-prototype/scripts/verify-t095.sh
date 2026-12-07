#!/usr/bin/env bash
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)"
cd "$repo_root"

inventory="$(cargo test --locked -p cordis-js-exact-prototype --features test-support \
  --test t095_v8_provider_rust_consumer -- --list)"
test "$(grep -c ': test$' <<<"$inventory")" -eq 1
grep -Fxq \
  'load_plan_v8_providers_serve_generated_rust_consumers_through_core: test' \
  <<<"$inventory"

mkdir -p "$repo_root/target/t095"
receipt_log=$(mktemp "$repo_root/target/t095/receipt.XXXXXXXX.log")
cargo test --locked -p cordis-js-exact-prototype --features test-support \
  --test t095_v8_provider_rust_consumer \
  load_plan_v8_providers_serve_generated_rust_consumers_through_core \
  -- --exact --nocapture 2>&1 | tee "$receipt_log"

node - "$receipt_log" <<'NODE'
const fs = require('node:fs')
const lines = fs.readFileSync(process.argv[2], 'utf8').split('\n')
  .filter(line => line.startsWith('T095_RECEIPT='))
if (lines.length !== 1) throw new Error('expected exactly one T095 structured receipt')
const [line] = lines
const receipt = JSON.parse(line.slice('T095_RECEIPT='.length))
const expected = {
  ticket: 'T095',
  authority: 'core-service-event-stores',
  artifacts: {
    serviceProvider: 'af2985ce527c5fa45d56bbeb253253dd2582113b9b1729d61e273b29660aeca6',
    eventProvider: '6ddbf5086424b1eab3f5cb17a3639b1ef9d27da9dd90291a335c36c6863da9c3',
    serviceConsumer: 'c30fee12a94739d58589dadd3d1f98483de5efb646d9c5893b2d5128bade9ff7',
    eventConsumer: '8f56adf744f9f3974002d75ffb804a8a5472092a6b0d38fbe8e272c770441a40',
  },
  serviceResponse: {text: 'rust:primary', bytes: [3, 2, 1]},
  eventQueryResult: 'v8:rust',
  providerError: {
    kind: 'provider',
    code: 'echo/rejected',
    message: 'domain request rejected by primary',
  },
  eventError: {
    kind: 'returnedError',
    code: 'lookup/v8-refused',
    message: 'V8 responder refused the lookup',
  },
  staleOccurrence: {kind: 'staleOccurrence', service: 'cordis.test.generated.echo'},
  replacement: {service: 'fresh:replacement', event: 'v8:replacement'},
  loaderShutdowns: [
    {occurrence: 'initial-service-provider', claim: 'won', finalState: 'disposed', cleanupFailures: 0},
    {occurrence: 'initial-event-provider', claim: 'won', finalState: 'disposed', cleanupFailures: 0},
    {occurrence: 'service-consumer', claim: 'won', finalState: 'disposed', cleanupFailures: 0},
    {occurrence: 'event-consumer', claim: 'won', finalState: 'disposed', cleanupFailures: 0},
    {occurrence: 'replacement-service-provider', claim: 'won', finalState: 'disposed', cleanupFailures: 0},
    {occurrence: 'replacement-event-provider', claim: 'won', finalState: 'disposed', cleanupFailures: 0},
  ],
  eventStore: {registered: 2, unregistered: 2, live: 0},
  terminalFibers: 1,
  terminalServices: 0,
  terminalV8Instances: 0,
  terminalV8Providers: 0,
  terminalV8EventCallbacks: 0,
  terminalV8EventRegistrations: 0,
  terminalV8Threads: 0,
}
if (JSON.stringify(receipt) !== JSON.stringify(expected)) {
  throw new Error(`T095 receipt differs\nexpected=${JSON.stringify(expected)}\nactual=${JSON.stringify(receipt)}`)
}
NODE

node crates/cordis-js-exact-prototype/scripts/generate-portable-echo.mjs --check
node crates/cordis-executor/scripts/generate-portable-event.mjs --check
sha256sum -c - <<'HASHES'
af2985ce527c5fa45d56bbeb253253dd2582113b9b1729d61e273b29660aeca6  crates/cordis-js-exact-prototype/fixtures/portable/generated-echo.mjs
6ddbf5086424b1eab3f5cb17a3639b1ef9d27da9dd90291a335c36c6863da9c3  crates/cordis-js-exact-prototype/fixtures/portable/generated-lookup.mjs
c30fee12a94739d58589dadd3d1f98483de5efb646d9c5893b2d5128bade9ff7  crates/cordis-js-exact-prototype/fixtures/portable/generated_echo.rs
8f56adf744f9f3974002d75ffb804a8a5472092a6b0d38fbe8e272c770441a40  crates/cordis-executor/fixtures/portable/generated_lookup.rs
HASHES
if rg -n 'JSON\.parse|JSON\.stringify' \
  crates/cordis-js-exact-prototype/fixtures/portable/generated-echo.mjs \
  crates/cordis-js-exact-prototype/fixtures/portable/generated-lookup.mjs; then
  echo 'generated portable bindings must not use JSON serialization' >&2
  exit 1
else
  [[ $? -eq 1 ]]
fi
grep -Fq 'Core' docs/prototypes/t095-v8-provider-rust-consumer.md
grep -Fq 'LoadPlan' docs/prototypes/t095-v8-provider-rust-consumer.md
git diff --check
