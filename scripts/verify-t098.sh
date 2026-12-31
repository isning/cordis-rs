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
node scripts/verify-t098-ownership.mjs "$log" "$next_log" | tee "$repo_root/target/t098/receipt.log"
node - "$repo_root/target/t098/receipt.log" <<'NODE'
const fs = require('node:fs')
const crypto = require('node:crypto')
const prefix = 'T098_RECEIPT='
const lines = fs.readFileSync(process.argv[2], 'utf8').split(/\r?\n/)
  .filter(line => line.startsWith(prefix))
if (lines.length !== 1) throw new Error('T098 requires exactly one receipt')
const receipt = JSON.parse(lines[0].slice(prefix.length))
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
if (JSON.stringify(receipt.componentBuild) !== JSON.stringify({script:'scripts/build-component-fixtures.sh',sha256:'2d68f5d561e8ceea1661cc991a459a8806571e0160268a56b439797ae181e8d9',nixpkgs:'d4f25a3e562008648d45bcf2d70bcc7422cad84e',narHash:'sha256-x9sADJvoVG0L6RejZB+/BB4YiGZFBZrfTlhF4uBq1tQ='})) throw new Error('T098 pinned Component builder identity differs')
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
grep -Fq 'd4f25a3e562008648d45bcf2d70bcc7422cad84e?narHash=sha256-x9sADJvoVG0L6RejZB%2B%2FBB4YiGZFBZrfTlhF4uBq1tQ%3D' scripts/build-component-fixtures.sh
if [[ "${CORDIS_T098_REBUILD_FIXTURE:-0}" == "1" ]]; then
  bash scripts/build-component-fixtures.sh rust --verify
fi
grep -Fq 'Core-owned' docs/prototypes/t098-portable-ownership.md
git diff --check
