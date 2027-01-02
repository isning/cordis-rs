import { assertAuditedCases, assertEvidenceTree } from './conformance-authority.mjs'
import { createHash } from 'node:crypto'
import { execFileSync } from 'node:child_process'
import { readFile } from 'node:fs/promises'
import { dirname, resolve } from 'node:path'

export const p4Owner = 'interop-stage'
export const p4Path = 'crates/cordis-conformance/tests/cross_backend_suite/polyglot_conformance_matrix_part1.rs'
export const p4Test = 'unified_plan_routes_all_artifact_lanes_and_drains_cleanly'
export const p4Command = ['cargo', 'test', '--locked', '-p', 'cordis-conformance', '--test', 'cross_backend_suite', p4Test]
export const p4Scopes = ['native', 'js', 'wasm'].map((backend) => ({
  caseId: `requirement/P4/${backend}`,
  profileId: { native: 'native-rust', js: 'js-minimal-exact', wasm: 'wasm-trusted' }[backend],
  testId: p4Test,
}))
export const p4Catalog = '5c24a451c738ba6a4426c7d747d28692a468c0b6bbe8552793c82714ffd2279d'
export const p4Platform = 'linux-x86_64-canonical'
export const p4Completion = 'P4_VERIFIER_EXIT=0'
export const sha256 = (bytes) => createHash('sha256').update(bytes).digest('hex')
export const git = (root, ...args) => execFileSync('git', args, { cwd: root, encoding: 'utf8' }).trim()

export async function canonicalToolchain(root) {
  return (await readFile(resolve(root, 'rust-toolchain.toml'), 'utf8')).match(/^channel = "([^"]+)"$/m)[1]
}

function isCanonicalCompiler(lines, toolchain) {
  return lines.includes(`release: ${toolchain}`) && lines.includes('host: x86_64-unknown-linux-gnu')
    && lines.includes('commit-hash: 48a229ceaefd4985c50990b14116b6d856af0985')
}

export async function canonicalCompiler(root) {
  const toolchain = await canonicalToolchain(root)
  const env = {
    ...process.env, RUSTUP_TOOLCHAIN: toolchain, RUSTC: 'rustc',
    CARGO_BUILD_TARGET: 'x86_64-unknown-linux-gnu',
  }
  const version = execFileSync('rustc', ['-vV'], { cwd: root, env, encoding: 'utf8' })
  if (process.platform !== 'linux' || process.arch !== 'x64'
      || !isCanonicalCompiler(version.split('\n'), toolchain)) {
    throw new Error(`Expected canonical rustc ${toolchain} on Linux x86_64, got ${version.split('\n')[0]}`)
  }
  const cargo = execFileSync('cargo', ['-vV'], { cwd: root, env, encoding: 'utf8' }).split('\n')
  if (!cargo.includes(`release: ${toolchain}`) || !cargo.includes('host: x86_64-unknown-linux-gnu')) {
    throw new Error(`Expected canonical Cargo ${toolchain} on Linux x86_64, got ${cargo[0]}`)
  }
  return { toolchain, env, version }
}

function readWitness(lines, label) {
  const prefix = `${label}=`
  const entries = lines.filter((line) => line.startsWith(prefix))
  if (entries.length !== 1) throw new Error(`P4 log lacks unique ${label} evidence`)
  return JSON.parse(entries[0].slice(prefix.length))
}

function assertPairs(cells, from, to, javascript, terminal) {
  const backends = ['rust', javascript, 'wasm']
  const expected = backends.flatMap((source) => backends.map((destination) => `${source}/${destination}`)).sort()
  if (!Array.isArray(cells)
      || JSON.stringify(cells.map((cell) => `${cell[from]}/${cell[to]}`).sort()) !== JSON.stringify(expected)
      || !cells.every(terminal)) {
    throw new Error('P4 log lacks exact backend pairs and terminal evidence')
  }
}

export function assertP4Log(log, toolchain) {
  const lines = log.toString().split(/\r?\n/)
  if (!isCanonicalCompiler(lines, toolchain)) {
    throw new Error('P4 log lacks canonical compiler evidence')
  }
  if (lines.some((line) => /^\s*error: test failed\b/.test(line))) {
    throw new Error('P4 log contains a Cargo test failure')
  }
  const markers = lines.filter((line) => line.startsWith('D7 LoadPlan passed for catalog '))
  if (markers.length !== 1 || markers[0] !== `D7 LoadPlan passed for catalog ${p4Catalog}`) {
    throw new Error('P4 log lacks the single-plan catalog witness')
  }
  const services = readWitness(lines, 'T100_RECEIPT')
  assertPairs(services.cells, 'provider', 'consumer', 'javascript',
    (cell) => cell.terminal?.fibers === 'zero' && cell.terminal?.adapter === 'zero')
  if (services.core?.services !== 'zero' || services.core?.fibers !== 'root-only') {
    throw new Error('P4 log lacks the ServiceStore and Registry terminal evidence')
  }
  const capabilities = readWitness(lines, 'T128_EVIDENCE_MANIFEST')
  assertPairs(capabilities.cells, 'source', 'destination', 'v8',
    (cell) => cell.assertions?.some(({ class: kind, fact }) => kind === 'terminal-zero'
      && fact === 'cell-executor-and-retained-ledgers-zero'))
  if (!['runtime-snapshot-has-only-root', 'core-capability-ledger-zero'].every((expected) =>
    capabilities.matrix?.some(({ fact, passed }) => fact === expected && passed === true))) {
    throw new Error('P4 log lacks the capability matrix terminal evidence')
  }
  if (lines.filter((line) => line.startsWith('P4_VERIFIER_EXIT=')).length !== 1
      || log.toString().trimEnd().split(/\r?\n/).at(-1) !== p4Completion) {
    throw new Error('P4 log lacks the successful verifier completion record')
  }
}

export async function validateP4Receipt(root, path) {
  const receipt = JSON.parse(await readFile(path, 'utf8'))
  if (receipt.schemaVersion !== 2 || receipt.ownerId !== p4Owner
      || receipt.platformId !== p4Platform || receipt.catalog !== p4Catalog
      || JSON.stringify(receipt.command) !== JSON.stringify(p4Command)
      || !Array.isArray(receipt.scopes) || receipt.scopes.length !== p4Scopes.length
      || p4Scopes.some((expected) => receipt.scopes.filter((scope) => scope?.caseId === expected.caseId
        && scope.profileId === expected.profileId && scope.testId === expected.testId).length !== 1)) {
    throw new Error('invalid P4 owner receipt scope')
  }
  const authoritySha256 = await assertAuditedCases(root)
  if (receipt.authoritySha256 !== authoritySha256
      || typeof receipt.sourceTree !== 'string' || receipt.sourceTree !== assertEvidenceTree(root)) {
    throw new Error('stale P4 evidence tree or authority')
  }
  const log = await readFile(resolve(dirname(path), 'd7-load-plan.log'))
  if (sha256(log) !== receipt.logSha256) throw new Error('P4 log digest drift')
  assertP4Log(log, await canonicalToolchain(root))
  return new Set(p4Scopes.map(({ caseId }) => caseId))
}
