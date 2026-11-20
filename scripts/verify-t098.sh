#!/usr/bin/env bash
set -euo pipefail
repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root"

inventory="$(cargo test --locked -p cordis-wasm-prototype --features test-support --test portable_wasm -- --list)"
for name in \
  one_catalog_load_plan_owns_all_nine_generated_capability_cells \
  generated_wasm_stream_waiting_sender_joins_provider_disposal \
  generated_wasm_stream_hard_interrupt_joins_waiting_sender_and_preserves_peer \
  generated_wasm_stream_restart_stales_old_sender_without_rebinding \
  generated_wasm_stream_caller_cancel_releases_waiting_send \
  harness_shutdown_joins_zero_credit_sender; do
  grep -Fxq "$name: test" <<<"$inventory"
done

log="$repo_root/target/t098/manifest.log"
next_log="$repo_root/target/t098/next.log"
mkdir -p "$(dirname "$log")"
cargo test --locked -p cordis-wasm-prototype --features test-support --test portable_wasm \
  one_catalog_load_plan_owns_all_nine_generated_capability_cells -- --exact --nocapture 2>&1 | tee "$log"
cargo test --locked -p cordis-executor --features experimental-foreign --test portable_event \
  native_around_uses_one_core_owned_single_use_next_capability -- --exact --nocapture 2>&1 | tee "$next_log"
node scripts/verify-t128-manifest.mjs "$log"
node scripts/verify-t098-ownership.mjs "$log" "$next_log" | tee "$repo_root/target/t098/receipt.log"
node - "$repo_root/target/t098/receipt.log" <<'NODE'
const fs = require('node:fs')
const crypto = require('node:crypto')
const line = fs.readFileSync(process.argv[2], 'utf8').split('\n').find(v => v.startsWith('T098_RECEIPT='))
if (!line) throw new Error('T098 receipt is absent')
const receipt = JSON.parse(line.slice('T098_RECEIPT='.length))
const identity = path => ({path,sha256:crypto.createHash('sha256').update(fs.readFileSync(path)).digest('hex')})
const schema = 'crates/cordis-executor/fixtures/portable/contracts.schema.mjs'
const echoGenerator = 'crates/cordis-js-exact-prototype/scripts/generate-portable-echo.mjs'
const witGenerator = 'crates/cordis-wasm-prototype/scripts/generate-portable-abi-wit.mjs'
const wasmGenerator = 'crates/cordis-wasm-prototype/scripts/generate-portable-echo-wasm.mjs'
const eventGenerator = 'crates/cordis-executor/scripts/generate-portable-event.mjs'
const wit = 'crates/cordis-wasm-prototype/wit/world.wit'
const echoContract = 'crates/cordis-js-exact-prototype/fixtures/portable/echo.contract.json'
const lookupContract = 'crates/cordis-executor/fixtures/portable/lookup.event.json'
const rustBinding = 'crates/cordis-js-exact-prototype/fixtures/portable/generated_echo.rs'
const v8Binding = 'crates/cordis-js-exact-prototype/fixtures/portable/generated-echo.mjs'
const component = 'crates/cordis-wasm-prototype/tests/fixtures/rust-guest.component.wasm'
const guestInputs = [
  'crates/cordis-wasm-prototype/fixtures/rust-guest/Cargo.lock',
  'crates/cordis-wasm-prototype/fixtures/rust-guest/Cargo.toml',
  'crates/cordis-wasm-prototype/fixtures/rust-guest/src/generated_echo.rs',
  'crates/cordis-wasm-prototype/fixtures/rust-guest/src/generated_lookup_event.rs',
  'crates/cordis-wasm-prototype/fixtures/rust-guest/src/lib.rs',
]
const expected = {
  rust:{...identity(rustBinding),generator:`node ${echoGenerator} --check`,sourceChain:[schema,echoGenerator,rustBinding].map(identity)},
  v8:{...identity(v8Binding),generator:`node ${echoGenerator} --check`,sourceChain:[schema,echoGenerator,v8Binding].map(identity)},
  wasm:{...identity(component),generator:'bash scripts/build-component-fixtures.sh rust --verify',sourceChain:[schema,echoGenerator,echoContract,witGenerator,wit,wasmGenerator,eventGenerator,lookupContract,'scripts/build-component-fixtures.sh',...guestInputs,component].map(identity)},
  wit:{...identity(wit),generator:`node ${witGenerator} --check`,sourceChain:[schema,witGenerator,wit].map(identity)},
}
if (JSON.stringify(Object.keys(receipt.bindings).sort()) !== JSON.stringify(['rust','v8','wasm','wit'])) throw new Error('T098 binding provenance inventory differs')
if (JSON.stringify(receipt.bindings) !== JSON.stringify(expected)) throw new Error('T098 binding provenance differs')
if (JSON.stringify(receipt.componentBuild) !== JSON.stringify({script:'scripts/build-component-fixtures.sh',sha256:'53e8326b9e293eb0968788a5cf1f034db7ee32c0446ce81821a0f24aab310500',nixpkgs:'d4f25a3e562008648d45bcf2d70bcc7422cad84e',narHash:'sha256-x9sADJvoVG0L6RejZB+/BB4YiGZFBZrfTlhF4uBq1tQ='})) throw new Error('T098 pinned Component builder identity differs')
NODE

for name in \
  generated_wasm_stream_waiting_sender_joins_provider_disposal \
  generated_wasm_stream_hard_interrupt_joins_waiting_sender_and_preserves_peer \
  generated_wasm_stream_restart_stales_old_sender_without_rebinding \
  generated_wasm_stream_caller_cancel_releases_waiting_send \
  harness_shutdown_joins_zero_credit_sender; do
  cargo test --locked -p cordis-wasm-prototype --features test-support --test portable_wasm "$name" -- --exact
done
cargo test --locked -p cordis-core --features 'internal-api experimental-foreign' --lib \
  capability::tests::portable_call_moves_one_stream_half_and_cross_generation_credit_unblocks_send -- --exact
cargo test --locked -p cordis-executor --features experimental-foreign \
  --test portable_capability_native caller_cancel_and_provider_teardown_have_one_terminal_winner -- --exact

node crates/cordis-js-exact-prototype/scripts/generate-portable-echo.mjs --check
node crates/cordis-wasm-prototype/scripts/generate-portable-echo-wasm.mjs --check
node crates/cordis-wasm-prototype/scripts/generate-portable-abi-wit.mjs --check
expected_guest_sources=$'crates/cordis-wasm-prototype/fixtures/rust-guest/src/generated_echo.rs\ncrates/cordis-wasm-prototype/fixtures/rust-guest/src/generated_lookup_event.rs\ncrates/cordis-wasm-prototype/fixtures/rust-guest/src/lib.rs'
actual_guest_sources="$(find crates/cordis-wasm-prototype/fixtures/rust-guest/src -maxdepth 1 -type f -print | sort)"
[[ "$actual_guest_sources" == "$expected_guest_sources" ]] || {
  echo 'T098 Rust guest source inventory differs' >&2
  diff -u <(printf '%s\n' "$expected_guest_sources") <(printf '%s\n' "$actual_guest_sources") || true
  exit 1
}
sha256sum -c - <<'HASHES'
bacce1dde9776c7a907d6625aabbd7bbd5860ddc123701e98a3063591d643257  crates/cordis-executor/fixtures/portable/contracts.schema.mjs
2df78d9c77cfe004816d76cca77d83af28db2f0c7cc26629bdec845774072ecf  crates/cordis-js-exact-prototype/scripts/generate-portable-echo.mjs
a8cfb8775f18f2aea6c206282d75df44e9d56fa17e3f51db24cda7faa700d878  crates/cordis-wasm-prototype/scripts/generate-portable-echo-wasm.mjs
0d473985c4f5292e36efa437144d977c78957fbf1561d510990d512dd1bd3cd3  crates/cordis-wasm-prototype/scripts/generate-portable-abi-wit.mjs
33db32e57e762479d5ec92e5830383f41f0e53e73a01808199a163873fcc80a6  crates/cordis-executor/scripts/generate-portable-event.mjs
6e2b38940b6a1b52ffbde6064c26e57db60becd01eead4ce60bf69802581c027  crates/cordis-js-exact-prototype/fixtures/portable/echo.contract.json
fca51c6c8c3c165ef59d6b808ba6f0948ee89cca2dfe9659be74b4dd37f345ff  crates/cordis-executor/fixtures/portable/lookup.event.json
5f9b25f102f85da5b2ff2626cb84687101d13a2f00cd53c7910627d280b97373  crates/cordis-js-exact-prototype/fixtures/portable/generated_echo.rs
02be6299179d9d01f3ea63b6c5d90bc3048bc9a14e4cca7e974d966b2e8dd2a7  crates/cordis-js-exact-prototype/fixtures/portable/generated-echo.mjs
2f50d1670fbf5a0cbf8e69d429d766291a2ffc46d8d49cf710365837d38107c6  crates/cordis-wasm-prototype/wit/world.wit
4720d3a5c997f7ddd7f3e356af4db9cfa4c18bc48040d2195253329d77363935  crates/cordis-wasm-prototype/fixtures/rust-guest/Cargo.toml
37eaa49c038e82db1e55bddfdb66f94802c03b1d116826ed03e9d45eb18d23de  crates/cordis-wasm-prototype/fixtures/rust-guest/Cargo.lock
15e0f5eb44255954b224f8c2dfc2fb7ed53f3906bd7785736b90c0109e8ce870  crates/cordis-wasm-prototype/fixtures/rust-guest/src/generated_echo.rs
4172715f0d2a2ca8d6e0f7c28118ae151c821713e19fb2e5d7e1f622cfbe22bc  crates/cordis-wasm-prototype/fixtures/rust-guest/src/generated_lookup_event.rs
155a846f4bf7e0305cdc4658ae1406db3af31db6d2da35af3eb3c1a04b78dad3  crates/cordis-wasm-prototype/fixtures/rust-guest/src/lib.rs
405df3b5d4a2d1b533c3f8a8617f98a55800c837e1a56be3c5a63d58d5f64f06  crates/cordis-wasm-prototype/tests/fixtures/rust-guest.component.wasm
53e8326b9e293eb0968788a5cf1f034db7ee32c0446ce81821a0f24aab310500  scripts/build-component-fixtures.sh
HASHES
grep -Fq 'd4f25a3e562008648d45bcf2d70bcc7422cad84e?narHash=sha256-x9sADJvoVG0L6RejZB%2B%2FBB4YiGZFBZrfTlhF4uBq1tQ%3D' scripts/build-component-fixtures.sh
if [[ "${CORDIS_T098_REBUILD_FIXTURE:-0}" == "1" ]]; then
  bash scripts/build-component-fixtures.sh rust --verify
fi
grep -Fq 'Core-owned' docs/prototypes/t098-portable-ownership.md
git diff --check
