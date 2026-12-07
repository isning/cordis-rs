#!/usr/bin/env bash
set -euo pipefail

workspace="$(cd "${1:?pass the staged or committed checkout}" && pwd)"
output_dir="$(cd "${2:?pass an existing evidence directory}" && pwd)"
exec node "$workspace/scripts/p5-wasm-allocation-evidence.mjs" "$workspace" "$output_dir"
