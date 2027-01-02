import { readFile } from 'node:fs/promises'
import { resolve } from 'node:path'
import { assertAuditedCases, assertEvidenceTree } from './conformance-authority.mjs'
import { canonicalCompiler } from './interop-conformance-evidence.mjs'

export async function verifyVersionCoordinates(root, profiles, exact) {
  const tree = assertEvidenceTree(root)
  await assertAuditedCases(root)
  const coordinates = exact.coordinates
  const { toolchain } = await canonicalCompiler(root)
  const js = profiles.profiles.find(({ id }) => id === 'js-minimal-exact')
  const wasm = profiles.profiles.find(({ id }) => id === 'wasm-trusted')
  const [lock, wit, stage] = await Promise.all([
    'Cargo.lock',
    'crates/cordis-plugin-abi/wit/cordis-plugin.wit',
    'docs/prototypes/t092-wasm-stage-gate.md',
  ].map(path => readFile(resolve(root, path), 'utf8')))
  const packageName = wit.match(/^package ([^;]+);$/m)?.[1]
  const world = wit.match(/^world ([\w-]+) \{$/m)?.[1]
  const [packageId, witVersion] = packageName?.split('@') ?? []
  const witAbi = `${packageId}/${world}@${witVersion}`
  const engine = lock.match(/^name = "wasmtime"\nversion = "([^"]+)"$/m)?.[1]
  if (js.semanticProfile !== `cordis-${coordinates.cordis.version}`
      || js.environmentProfile !== exact.profile
      || !exact.profileBoundary.included.includes(js.environmentProfile)) {
    throw new Error('D14 JS semantic and environment coordinates drift')
  }
  if (!engine || wasm.engineBuild !== `wasmtime-${engine}` || wasm.witAbi !== witAbi
      || !stage.split('\n').includes(witAbi) || !stage.split('\n').includes(`wasmtime ${engine}`)) {
    throw new Error('D14 Wasmtime engine and WIT ABI coordinates drift')
  }
  assertEvidenceTree(root, tree)
  console.log(`D14_COORDINATES=${JSON.stringify({ tree, rust: toolchain, cordis: coordinates.cordis,
    jsEnvironment: js.environmentProfile, wasmEngine: wasm.engineBuild, witAbi })}`)
}
