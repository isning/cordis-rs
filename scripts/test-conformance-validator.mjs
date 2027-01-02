import { fileURLToPath } from 'node:url'
import { assertAuditedCases, assertEvidenceTree } from './conformance-authority.mjs'
import assert from 'node:assert/strict'
import { assertExactResult } from './exact-conformance-evidence.mjs'
import { mkdir, mkdtemp, readFile, rm, writeFile } from 'node:fs/promises'
import { dirname, join, resolve } from 'node:path'
import { spawnSync } from 'node:child_process'
import { p4Catalog, p4Command, p4Owner, p4Platform, p4Scopes, canonicalToolchain, sha256 } from './interop-conformance-evidence.mjs'

const root = resolve(dirname(fileURLToPath(import.meta.url)), '..')
const original = JSON.parse(await readFile(join(root, 'conformance/matrix.json'), 'utf8'))
const runMutant = async (name, expected, mutate) => {
  const dir = join(root, 'target', 'conformance-validator-mutants', String(process.pid))
  await mkdir(dir, { recursive: true })
  const path = join(dir, `${name.replaceAll(' ', '-')}.json`)
  try {
    const matrix = structuredClone(original)
    mutate(matrix)
    await writeFile(path, `${JSON.stringify(matrix, null, 2)}\n`)
    const result = spawnSync(process.execPath, ['scripts/validate-conformance.mjs', 'structure', path], { cwd: root, encoding: 'utf8' })
    assert.equal(result.status, 1, `unexpected exit for ${name}: ${result.error ?? result.stderr}`)
    assert.match(result.stderr, expected, `wrong rejection for ${name}`)
  } finally {
    await rm(path)
  }
}

await runMutant('deleted exact row', /R5 row set mismatch/, (matrix) => matrix.cases.splice(matrix.cases.findIndex(({ id }) => id.startsWith('R5/')), 1))
await runMutant('equal-cardinality decoy', /R5 row set mismatch/, (matrix) => { matrix.cases.find(({ id }) => id.startsWith('R5/')).sourceRowId = 'R999-decoy' })
await runMutant('deleted owner requirement', /requirement inventory mismatch/, (matrix) => { matrix.requirements.pop() })
await runMutant('deleted authority input', /authority input inventory mismatch/, (matrix) => { matrix.authorityInputs.pop() })
await runMutant('mandatory waiver green', /profile applicability drift/, (matrix) => {
  const row = matrix.cases.find(({ applicability }) => applicability === 'out-of-profile')
  row.applicability = 'applicable'; row.status = 'pass'
})

await runMutant('semantic pass label', /semantic case mapping drift/, (matrix) => {
  matrix.cases.find(({ id }) => id === 'requirement/P5/native').status = 'pass'
})
await runMutant('semantic waiver', /semantic case mapping drift/, (matrix) => {
  const row = matrix.cases.find(({ id }) => id === 'requirement/D07/native')
  row.mandatory = false
  row.applicability = 'out-of-profile'
})
await runMutant('wrong platform', /semantic case mapping drift/, (matrix) => {
  matrix.cases.find(({ id }) => id === 'requirement/P4/js').platformId = 'linux-aarch64'
})

const dir = await mkdtemp(join(root, 'target', 'conformance-validator-mutants', 'receipt-'))
const compiler = `release: ${await canonicalToolchain(root)}\nhost: x86_64-unknown-linux-gnu\ncommit-hash: 48a229ceaefd4985c50990b14116b6d856af0985\n`
const witness = Buffer.from(`${compiler}D7 LoadPlan passed for catalog ${p4Catalog}\n`)
const template = {
  schemaVersion: 2, ownerId: p4Owner, platformId: p4Platform, catalog: p4Catalog,
  sourceTree: assertEvidenceTree(root), authoritySha256: await assertAuditedCases(root), command: p4Command, scopes: p4Scopes,
  logSha256: sha256(witness),
}
const rejectsReceipt = async (name, receipt, expected, log = witness) => {
  const path = join(dir, 'receipt.json')
  await writeFile(path, JSON.stringify(receipt))
  await writeFile(join(dir, 'd7-load-plan.log'), log)
  const result = spawnSync(process.execPath, [
    'scripts/validate-conformance.mjs', 'release', 'conformance/matrix.json', path,
  ], { cwd: root, encoding: 'utf8' })
  if (result.status !== 1 || !result.stderr.includes(expected)) {
    throw new Error(`wrong rejection for ${name}: ${result.stderr}`)
  }
}
await rejectsReceipt('generic execution receipt', {
  schemaVersion: 1, selectedOwners: [p4Owner],
  results: [{ id: p4Owner, executionStatus: 'command-succeeded', semanticStatus: 'unverified' }],
}, 'invalid P4 owner receipt scope')
await rejectsReceipt('duplicate case scope', {
  ...template, scopes: [p4Scopes[0], p4Scopes[0], p4Scopes[2]],
}, 'invalid P4 owner receipt scope')
await rejectsReceipt('wrong profile', {
  ...template, scopes: [{ ...p4Scopes[0], profileId: p4Scopes[1].profileId }, ...p4Scopes.slice(1)],
}, 'invalid P4 owner receipt scope')
await rejectsReceipt('stale source', {
  ...template, sourceTree: '8ec1189cb8a67a96fee42b3be98da7e26f954229',
}, 'stale P4 evidence tree or authority')
await rejectsReceipt('changed log', template, 'P4 log digest drift', Buffer.from('cargo succeeded'))
const wrongCatalog = Buffer.from(`${compiler}D7 LoadPlan passed for catalog ${'0'.repeat(64)}\n`)
await rejectsReceipt('wrong catalog witness', {
  ...template, logSha256: sha256(wrongCatalog),
}, 'P4 log lacks the single-plan catalog witness', wrongCatalog)
const wrongCompiler = Buffer.from(witness.toString().replace('release:', 'non-canonical release:'))
await rejectsReceipt('wrong compiler', {
  ...template, logSha256: sha256(wrongCompiler),
}, 'P4 log lacks canonical compiler evidence', wrongCompiler)
await rejectsReceipt('catalog marker without pair evidence', template, 'P4 log lacks unique T100_RECEIPT evidence')
const wrongPairs = Buffer.from(`${witness}T100_RECEIPT=${JSON.stringify({
  cells: Array.from({ length: 9 }, () => ({
    provider: 'rust', consumer: 'rust', terminal: { fibers: 'zero', adapter: 'zero' },
  })),
})}\n`)
await rejectsReceipt('equal-cardinality backend substitutions', {
  ...template, logSha256: sha256(wrongPairs),
}, 'P4 log lacks exact backend pairs and terminal evidence', wrongPairs)
const contradictory = Buffer.from(`${witness}error: test failed, to rerun pass \`--test d7_load_plan_t106\`\nP4_VERIFIER_EXIT=0\n`)
await rejectsReceipt('contradictory Cargo exit', {
  ...template, logSha256: sha256(contradictory),
}, 'P4 log contains a Cargo test failure', contradictory)
console.log('conformance validator rejected 8 matrix mutants and 10 receipt mutants')

const name = 'expected_owner_assertion'
const summary = 'test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 2 filtered out; finished in 0.00s'
const exact = `running 1 test\ntest ${name} ... ok\n${summary}\n`
assertExactResult(exact, name)
const progress = `test ${name} has been running for over 60 seconds`
assertExactResult(exact.replace('running 1 test\n', `running 1 test\n${progress}\n`), name)

for (const output of [
  'command-succeeded',
  'running 0 tests\ntest result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 3 filtered out; finished in 0.00s',
  exact.replace(name, `${name}_decoy`),
  exact.replace(' ... ok', ' ... ignored'),
  exact.replace('0 failed', '1 failed'),
  exact.replace('running 1 test\n', `running 1 test\ntest decoy has been running for over 60 seconds\n`),
  exact + exact,
]) {
  assert.throws(() => assertExactResult(output, name), /expected exactly one successful execution/)
}

const probe = join(root, 'crates', `.d00-d06-source-probe-${process.pid}`)
await writeFile(probe, '', { flag: 'wx' })
try {
  assert.throws(() => assertEvidenceTree(root), /worktree differs from the evidence tree/)
} finally {
  await rm(probe)
}
console.log('D00–D06 exact selection and source drift controls passed')

const { assertNativeElf, assertNativeLibraries, d13Commands, d13Owner, d13Scope, validateD13Receipt } =
  await import('./native-distribution-evidence.mjs')
const d13Path = join(dir, 'd13.json')
const d13Log = `${compiler}D13_VERIFIER_EXIT=0\n`
const d13Artifact = Buffer.from('decoy executable')
await writeFile(join(dir, 'd13.log'), d13Log)
await writeFile(join(dir, 'facade'), d13Artifact)
const d13Template = {
  schemaVersion: 2, ownerId: d13Owner, platformId: p4Platform, scope: d13Scope,
  commands: d13Commands, sourceTree: template.sourceTree, authoritySha256: template.authoritySha256,
  logSha256: sha256(d13Log), artifactSha256: sha256(d13Artifact),
}
const rejectsD13 = async (receipt, expected) => {
  await writeFile(d13Path, JSON.stringify(receipt))
  await assert.rejects(validateD13Receipt(root, d13Path), error => error.message.includes(expected))
}
await rejectsD13({ schemaVersion: 1, results: [{ executionStatus: 'command-succeeded' }] },
  'invalid D13 owner receipt scope')
await rejectsD13({ ...d13Template, scope: { ...d13Scope, profileId: 'wasm-trusted' } },
  'invalid D13 owner receipt scope')
await rejectsD13({ ...d13Template, sourceTree: '0'.repeat(40) }, 'stale D13 evidence tree or authority')
await rejectsD13({ ...d13Template, artifactSha256: '0'.repeat(64) }, 'D13 evidence digest drift')
await rejectsD13(d13Template, 'D13 log lacks canonical typed factory success and completion')

const nativeInventory = [
  { package: 'cordis-core', outputs: ['libcordis_core.rlib'] },
  { package: 'cordis-loader', outputs: ['libcordis_loader.rlib'] },
  { package: 'cordis-rs', outputs: ['libcordis.rlib'] },
  { package: 'cordis-timer', outputs: ['libcordis_timer.rlib'] },
].map(item => ({ ...item, crateTypes: ['lib'] }))
assertNativeLibraries(nativeInventory)
assert.throws(() => assertNativeLibraries(nativeInventory.map(item => ({
  ...item, outputs: ['libunrelated.rlib'],
}))), /D13 native release artifact inventory/)
const externalD13 = spawnSync(process.execPath, [
  'scripts/validate-conformance.mjs', 'release', 'conformance/matrix.json', `--d13-receipt=${d13Path}`,
], { cwd: root, encoding: 'utf8' })
assert.equal(externalD13.status, 1)
assert.match(externalD13.stderr, /usage:/)
assert.throws(() => assertNativeLibraries([
  ...nativeInventory.slice(0, 3),
  { ...nativeInventory[3], crateTypes: ['lib', 'cdylib'], outputs: ['libcordis_timer.rlib', 'libcordis_timer.so'] },
]), /D13 native release artifact inventory/)
const nativeElf = `  Machine: Advanced Micro Devices X86-64
  Type: DYN (Position-Independent Executable file)
  0x1 (NEEDED) Shared library: [libc.so.6]
Symbol table '.dynsym' contains 2 entries:
  1: 0000000000000000 0 FUNC GLOBAL DEFAULT UND memcpy@GLIBC_2.14
`
assertNativeElf(nativeElf)
assert.throws(() => assertNativeElf(`${nativeElf}  0x1 (NEEDED) Shared library: [libcordis_plugin.so]\n`),
  /D13 unexpected ELF shared-library dependency/)
assert.throws(() => assertNativeElf(`${nativeElf}  2: 0000000000000000 0 FUNC GLOBAL DEFAULT UND dlopen@GLIBC_2.34\n`),
  /D13 unexpected ELF dynamic symbol: dlopen/)
assert.throws(() => assertNativeElf(`${nativeElf}  2: 0000000000000010 8 FUNC GLOBAL DEFAULT 17 cordis_plugin_init\n`),
  /D13 unexpected ELF dynamic symbol: cordis_plugin_init/)
const stdCaller = '<std::sys::thread::unix::Thread>::new'
const elfWithLookup = `${nativeElf}  2: 0000000000000000 0 FUNC GLOBAL DEFAULT UND dlsym@GLIBC_2.34\n`
assertNativeElf(elfWithLookup, [stdCaller])
assert.throws(() => assertNativeElf(elfWithLookup, [stdCaller, 'cordis::plugin::resolve']),
  /D13 unexpected ELF dynamic symbol: dlsym/)
console.log('D13 receipt and artifact rejection controls passed')
