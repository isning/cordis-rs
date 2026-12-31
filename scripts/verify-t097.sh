#!/usr/bin/env bash
set -euo pipefail
repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root"

inventory="$(cargo test --locked -p cordis-wasm-prototype --features test-support --test t097_v8_wasm_bidirectional -- --list)"
test "$(grep -c ': test$' <<<"$inventory")" -eq 3
grep -Fxq 'generated_v8_and_component_adapters_interoperate_both_directions: test' <<<"$inventory"
for cancellation in \
  wasm_consumer_cancellation_leaves_admitted_v8_work_owned_by_provider \
  v8_consumer_cancellation_leaves_admitted_wasm_work_owned_by_provider
do
  grep -Fxq "$cancellation: test" <<<"$inventory"
  cargo test --locked -p cordis-wasm-prototype --features test-support \
    --test t097_v8_wasm_bidirectional "$cancellation" -- --exact
done
log="$repo_root/target/t097/receipt.log"
mkdir -p "$(dirname "$log")"
cargo test --locked -p cordis-wasm-prototype --features test-support \
  --test t097_v8_wasm_bidirectional \
  generated_v8_and_component_adapters_interoperate_both_directions \
  -- --exact --nocapture 2>&1 | tee "$log"

node - "$log" <<'NODE'
const fs = require('node:fs')
const lines = fs.readFileSync(process.argv[2], 'utf8').split(/\r?\n/)
  .filter(line => line.startsWith('T097_RECEIPT='))
if (lines.length !== 1) throw new Error('T097 requires exactly one structured receipt')
const r = JSON.parse(lines[0].slice('T097_RECEIPT='.length))
const shutdowns = [
  'v8-service-provider','wasm-service-consumer','replacement-v8-service-provider',
  'wasm-event-consumer','wasm-event-error','v8-event-provider','wasm-service-provider',
  'v8-service-consumer','replacement-wasm-service-provider','v8-event-consumer',
  'v8-event-error','wasm-event-provider','post-cleanup-probe',
].map(occurrence => ({occurrence,claim:'won',finalState:'disposed',cleanupFailures:0}))
const contract = (namespace,pkg,iface,digest) => ({namespace,package:pkg,interface:iface,version:'1.0.0',schemaSha256:digest})
const expected = {
  ticket:'T097',authority:'core-service-event-stores',
  artifacts:{
    component:{path:'crates/cordis-wasm-prototype/tests/fixtures/rust-guest.component.wasm',sha256:'8cc23fd02080d5f2b81ed0c30305d6783778d896dc5a9514ed036b104d297687'},
    world:{path:'crates/cordis-wasm-prototype/wit/world.wit',sha256:'e384f25a454c83b0ea4d51248df1f36d71addc8d2de39953077ac6306626c73f'},
    serviceBinding:{path:'crates/cordis-js-exact-prototype/fixtures/portable/generated-echo.mjs',sha256:'af2985ce527c5fa45d56bbeb253253dd2582113b9b1729d61e273b29660aeca6'},
    eventBinding:{path:'crates/cordis-js-exact-prototype/fixtures/portable/generated-lookup.mjs',sha256:'6ddbf5086424b1eab3f5cb17a3639b1ef9d27da9dd90291a335c36c6863da9c3'},
  },
  contracts:{
    service:contract('cordis.test','generated','echo','3857e2358d9a8b771cf95b483f10d3f9cecc8a03e09e5d4d0546cca36c5ebc52'),
    eventArgs:contract('cordis.test','events','lookup-args','26acea4f5e350d349c7bcbaad3af9e7144e7fe71c83b19089a7008a3d490a54e'),
    eventOutput:contract('cordis.test','events','lookup-output','6e056ced03dd062bcab89aec132204ecba4f9eacebf6b822eb107ee029be5fad'),
  },
  forward:{service:{text:'from-wasm:primary',bytes:[3,2,1]},serviceError:'provider:echo/rejected:domain request rejected by primary',staleOccurrence:'portable:stale-occurrence',event:'v8:from-wasm-event',eventError:{kind:'returned-error',code:'lookup/v8-refused',message:'V8 responder refused the lookup'}},
  reverse:{service:{text:'v8!',bytes:[3,2,1]},serviceError:{name:'PortableServiceError',kind:'provider',code:'echo/wasm-refused',message:'requested Wasm provider failure'},staleOccurrence:{name:'PortableServiceError',kind:'staleOccurrence',service:'cordis.test.generated.echo'},event:'v8:wasm',eventError:{name:'PortableEventError',kind:'listenerDomain',code:'lookup/wasm-refused',message:'Wasm responder refused the lookup',diagnostic:'lookup/wasm-refused: Wasm responder refused the lookup',receipt:1}},
  loaderShutdowns:shutdowns,
  eventStore:{terminalQuery:'miss'},
  terminal:{fibers:1,services:0,v8Actor:'closed',v8Instances:0,v8Callbacks:0,v8Registrations:0,v8ForeignContexts:0,v8IsolateHandles:0,v8Threads:0,wasm:{stores:0,instances:0,futures:0,streams:0,handles:0,resources:0,waterfallSuspensions:0}},
}
if (JSON.stringify(r) !== JSON.stringify(expected)) throw new Error(`T097 receipt differs\nexpected=${JSON.stringify(expected)}\nactual=${JSON.stringify(r)}`)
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
af2985ce527c5fa45d56bbeb253253dd2582113b9b1729d61e273b29660aeca6  crates/cordis-js-exact-prototype/fixtures/portable/generated-echo.mjs
6ddbf5086424b1eab3f5cb17a3639b1ef9d27da9dd90291a335c36c6863da9c3  crates/cordis-js-exact-prototype/fixtures/portable/generated-lookup.mjs
HASHES
if [[ "${CORDIS_T097_REBUILD_FIXTURE:-0}" == "1" ]]; then
  bash scripts/build-component-fixtures.sh rust --verify
fi
grep -Fq 'Core' docs/prototypes/t097-v8-wasm-bidirectional.md
grep -Fq 'LoadPlan' docs/prototypes/t097-v8-wasm-bidirectional.md
git diff --check
