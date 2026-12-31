#!/usr/bin/env bash
set -euo pipefail
repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root"
mkdir -p "$repo_root/target"
out="$(mktemp -d "$repo_root/target/t100.XXXXXX")"
receipt_log="$out/receipt.log"
component_out="$out/components"
cleanup() {
  rm -- "$receipt_log" \
    "$component_out/rust-guest.component.wasm" \
    "$component_out/SHA256SUMS" 2>/dev/null || true
  rmdir -- "$component_out" "$out" 2>/dev/null || true
}
trap cleanup EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM

inventory="$(cargo test --locked -p cordis-executor --features experimental-foreign \
  --test portable_matrix_t106 -- --list)"
test "$(grep -c ': test$' <<<"$inventory")" -eq 1
grep -Fxq 'all_nine_cells_share_one_catalog_plan_runtime_and_semantic_assertion_set: test' \
  <<<"$inventory"
cargo test --locked -p cordis-executor --features experimental-foreign \
  --test portable_matrix_t106 \
  all_nine_cells_share_one_catalog_plan_runtime_and_semantic_assertion_set \
  -- --exact --nocapture 2>&1 | tee "$receipt_log"
node scripts/verify-t100-receipt.mjs "$receipt_log"

node crates/cordis-js-exact-prototype/scripts/generate-portable-echo.mjs --check
node crates/cordis-executor/scripts/generate-portable-echo-wasm.mjs --check
node crates/cordis-executor/scripts/generate-portable-abi-wit.mjs --check
CORDIS_COMPONENT_OUT="$component_out" \
  bash scripts/build-component-fixtures.sh rust --verify
sha256sum -c - <<'HASHES'
092d386dfd04baa3f2edd95ed9f1301d39aef0d7b86255be5c4210795883a444  crates/cordis-executor/fixtures/portable/contracts.schema.mjs
c30fee12a94739d58589dadd3d1f98483de5efb646d9c5893b2d5128bade9ff7  crates/cordis-js-exact-prototype/fixtures/portable/generated_echo.rs
af2985ce527c5fa45d56bbeb253253dd2582113b9b1729d61e273b29660aeca6  crates/cordis-js-exact-prototype/fixtures/portable/generated-echo.mjs
e384f25a454c83b0ea4d51248df1f36d71addc8d2de39953077ac6306626c73f  crates/cordis-plugin-abi/wit/cordis-plugin.wit
8cc23fd02080d5f2b81ed0c30305d6783778d896dc5a9514ed036b104d297687  crates/cordis-executor/tests/fixtures/rust-guest.component.wasm
HASHES
grep -Fq 'portable_service_contract_mismatch' \
  crates/cordis-js-exact-prototype/src/actor/guest_config.rs
grep -Fq 'command == "portable-consume-mismatch"' \
  crates/cordis-executor/fixtures/rust-guest/src/lib.rs
node <<'NODE'
const fs = require('node:fs')
const slice = (path, start, end) => {
  const source = fs.readFileSync(path, 'utf8')
  const from = source.indexOf(start)
  const to = source.indexOf(end, from + start.length)
  if (from < 0 || to < 0) throw new Error(`missing mismatch boundary in ${path}`)
  return source.slice(from, to)
}
const native = slice(
  'crates/cordis-loader/tests/loader_polyglot_suite/polyglot_conformance_matrix.rs',
  'impl Plugin for NativeMismatch',
  'impl Plugin for NativeConsumer',
)
if (!native.includes('try_native::<WrongEcho>()') || native.includes('.invoke(') || native.includes('GeneratedEchoRequest')) {
  throw new Error('native mismatch must remain lookup-only before value work')
}
const v8 = slice(
  'crates/cordis-js-exact-prototype/src/actor/portable_guest.rs',
  'let mismatch_source = mismatch.then',
  'let source = mismatch_source.unwrap_or_else',
)
if (!v8.includes('resolvePortable(context') || v8.includes('.invoke(')) {
  throw new Error('V8 mismatch must remain lookup-only before value work')
}
const wasm = slice(
  'crates/cordis-executor/fixtures/rust-guest/src/lib.rs',
  'command == "portable-consume-mismatch"',
  'command == "portable-consume"',
)
if (!wasm.includes('portable_service::resolve(') || wasm.includes('.invoke(') || wasm.includes('generated_echo::request(')) {
  throw new Error('Component mismatch must remain lookup-only before value work')
}
if (!wasm.includes('portable_service::Error::ContractMismatch(service)') ||
    !wasm.includes('ValueNode::Text("contractMismatch".into())') ||
    !wasm.includes('ValueNode::Text(service)')) {
  throw new Error('Component mismatch must preserve the generated typed error as a structured receipt')
}
const matrix = fs.readFileSync(
  'crates/cordis-loader/tests/loader_polyglot_suite/polyglot_conformance_matrix.rs',
  'utf8',
)
const javascriptEvidence = slice(
  'crates/cordis-loader/tests/loader_polyglot_suite/polyglot_conformance_matrix.rs',
  'async fn javascript_consumer_evidence(',
  'fn wasm_output(',
)
if (javascriptEvidence.includes('provider.fiber.restart()')) {
  throw new Error('JavaScript evidence must not create a second provider generation transition')
}
const capture = matrix.slice(
  matrix.indexOf('if let Some(checkpoint) = &cell.checkpoint'),
  matrix.indexOf('pub(crate) fn verify_service_realms('),
)
const oldOccurrence = capture.indexOf('cell.retained_occurrence')
const oldOccurrenceValue = capture.indexOf('portable_occurrence(&provider_target)')
const restart = capture.indexOf('provider.restart().await')
const replacementOccurrence = capture.indexOf('cell.replacement_occurrence')
const generationClosing = capture.indexOf('wait_foreign_generation_closing(&provider_generation).await')
const release = capture.indexOf('checkpoint.release()')
if (oldOccurrence < 0 || oldOccurrenceValue < 0 || restart < 0 || replacementOccurrence < 0 ||
    generationClosing < 0 || release < 0 || capture.includes('yield_now()') ||
    !(oldOccurrence < oldOccurrenceValue && oldOccurrenceValue < restart &&
      restart < generationClosing && generationClosing < release && release < replacementOccurrence) ||
    capture.indexOf('provider.restart().await', restart + 1) >= 0) {
  throw new Error('JavaScript stale race must await the Core generation-closing commit before release')
}
NODE
grep -Fq 'Core-owned' docs/prototypes/t100-contract-mismatch-generation-stale.md
bash -n scripts/verify-t100.sh
node --check scripts/verify-t100-receipt.mjs
git diff --check
