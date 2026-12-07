#!/usr/bin/env bash
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)"
cd "$repo_root"

inventory="$(cargo test --locked -p cordis-js-exact-prototype --features test-support \
  --test t094_rust_provider_v8_consumer -- --list)"
test "$(grep -c ': test$' <<<"$inventory")" -eq 3
grep -Fxq \
  'load_plan_rust_provider_serves_generated_v8_consumer_through_core: test' \
  <<<"$inventory"

for cancellation in \
  cancelled_checkpoint_does_not_resume_portable_service_consumer \
  v8_consumer_cancellation_leaves_admitted_rust_work_owned_by_provider
do
  grep -Fxq "$cancellation: test" <<<"$inventory"
  cargo test --locked -p cordis-js-exact-prototype --features test-support \
    --test t094_rust_provider_v8_consumer "$cancellation" -- --exact
done

mkdir -p "$repo_root/target/t094"
receipt_log=$(mktemp "$repo_root/target/t094/receipt.XXXXXXXX.log")
cargo test --locked -p cordis-js-exact-prototype --features test-support \
  --test t094_rust_provider_v8_consumer \
  load_plan_rust_provider_serves_generated_v8_consumer_through_core \
  -- --exact --nocapture 2>&1 | tee "$receipt_log"

node - "$receipt_log" <<'NODE'
const fs = require('node:fs')
const lines = fs.readFileSync(process.argv[2], 'utf8').split('\n')
  .filter(line => line.startsWith('T094_RECEIPT='))
if (lines.length !== 1) throw new Error('expected exactly one T094 structured receipt')
const [line] = lines
const receipt = JSON.parse(line.slice('T094_RECEIPT='.length))
const expected = {
  ticket: 'T094',
  authority: 'core-service-event-stores',
  eventConsumerArtifactSha256: '6ddbf5086424b1eab3f5cb17a3639b1ef9d27da9dd90291a335c36c6863da9c3',
  serviceResponse: {text: 'v8!', bytes: [3, 2, 1]},
  eventQueryResult: 'native:v8',
  providerError: {
    name: 'PortableServiceError',
    kind: 'provider',
    code: 'echo/rejected',
    message: 'domain request rejected',
  },
  staleOccurrence: {
    name: 'PortableServiceError',
    kind: 'staleOccurrence',
    service: 'cordis.test.generated.echo',
  },
  loaderShutdowns: [
    {occurrence: 'initial-provider', claim: 'won', finalState: 'disposed', cleanupFailures: 0},
    {occurrence: 'event-consumer', claim: 'won', finalState: 'disposed', cleanupFailures: 0},
    {occurrence: 'service-consumer', claim: 'won', finalState: 'disposed', cleanupFailures: 0},
    {occurrence: 'replacement-provider', claim: 'won', finalState: 'disposed', cleanupFailures: 0},
  ],
  eventStore: {registered: 2, unregistered: 2, live: 0},
  terminalFibers: 1,
  terminalServices: 0,
  terminalV8Instances: 0,
  terminalV8EventCallbacks: 0,
  terminalV8EventRegistrations: 0,
  terminalV8Threads: 0,
}
if (JSON.stringify(Object.keys(receipt)) !== JSON.stringify(Object.keys(expected))) {
  throw new Error(`T094 receipt keys differ: ${JSON.stringify(Object.keys(receipt))}`)
}
for (const [key, value] of Object.entries(expected)) {
  if (JSON.stringify(receipt[key]) !== JSON.stringify(value)) {
    throw new Error(`T094 receipt ${key}: expected ${JSON.stringify(value)}, got ${JSON.stringify(receipt[key])}`)
  }
}
NODE

node crates/cordis-js-exact-prototype/scripts/generate-portable-echo.mjs --check
node crates/cordis-executor/scripts/generate-portable-event.mjs --check
sha256sum -c - <<'HASHES'
6e2b38940b6a1b52ffbde6064c26e57db60becd01eead4ce60bf69802581c027  crates/cordis-js-exact-prototype/fixtures/portable/echo.contract.json
af2985ce527c5fa45d56bbeb253253dd2582113b9b1729d61e273b29660aeca6  crates/cordis-js-exact-prototype/fixtures/portable/generated-echo.mjs
c30fee12a94739d58589dadd3d1f98483de5efb646d9c5893b2d5128bade9ff7  crates/cordis-js-exact-prototype/fixtures/portable/generated_echo.rs
6ddbf5086424b1eab3f5cb17a3639b1ef9d27da9dd90291a335c36c6863da9c3  crates/cordis-js-exact-prototype/fixtures/portable/generated-lookup.mjs
HASHES
if rg -n 'JSON\.parse|JSON\.stringify' \
  crates/cordis-js-exact-prototype/fixtures/portable/generated-echo.mjs; then
  echo 'generated portable bindings must not use JSON serialization' >&2
  exit 1
else
  [[ $? -eq 1 ]]
fi
if rg -n 'JSON\.parse|JSON\.stringify' \
  crates/cordis-js-exact-prototype/fixtures/portable/generated-lookup.mjs; then
  echo 'generated portable bindings must not use JSON serialization' >&2
  exit 1
else
  [[ $? -eq 1 ]]
fi
grep -Fq 'Core' docs/prototypes/t094-rust-provider-v8-consumer.md
grep -Fq 'LoadPlan' docs/prototypes/t094-rust-provider-v8-consumer.md
git diff --check
