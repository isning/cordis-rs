import { fileURLToPath } from 'node:url'
import { createHash } from 'node:crypto'
import { readFile, realpath } from 'node:fs/promises'
import { dirname, join, resolve } from 'node:path'
import { readOfficialFixture } from './read-official-exact-fixture.mjs'

const [sourcePath, fixtureManifestPath, fixtureRoot, evidenceManifestPath, receiptPath, conformancePath, mode = 'structure'] = process.argv.slice(2)
if (!sourcePath || !fixtureManifestPath || !fixtureRoot || !evidenceManifestPath || !receiptPath || !conformancePath || !['structure', 'require-exact'].includes(mode)) {
  throw new Error('usage: node validate-exact-conformance.mjs SOURCE_MATRIX FIXTURE_MANIFEST FIXTURE_ROOT EVIDENCE_MANIFEST RECEIPT CONFORMANCE_MATRIX [structure|require-exact]')
}

const sourceBytes = await readFile(sourcePath)
const manifestBytes = await readFile(fixtureManifestPath)
const source = JSON.parse(sourceBytes)
const manifest = JSON.parse(manifestBytes)
const conformance = JSON.parse(await readFile(conformancePath, 'utf8'))
const evidenceManifestBytes = await readFile(evidenceManifestPath)
const evidenceManifest = JSON.parse(evidenceManifestBytes)
const receipt = JSON.parse(await readFile(receiptPath, 'utf8'))
const sha256 = (bytes) => createHash('sha256').update(bytes).digest('hex')
if (receipt.manifestSha256 !== sha256(evidenceManifestBytes)) throw new Error('executed evidence manifest digest drift')
const stageIds = evidenceManifest.stages.map(({ id }) => id)
const resultIds = receipt.results.map(({ id }) => id)
if (new Set(stageIds).size !== stageIds.length || new Set(resultIds).size !== resultIds.length
    || JSON.stringify([...stageIds].sort()) !== JSON.stringify([...resultIds].sort())) {
  throw new Error('exact evidence stage/result IDs must be unique and identical')
}
const stages = new Map(evidenceManifest.stages.map((stage) => [stage.id, stage]))
const results = new Map(receipt.results.map((result) => [result.id, result]))
for (const [id, stage] of stages) {
  const result = results.get(id)
  if (!result || result.status !== 'pass' || result.command !== stage.command
      || JSON.stringify(result.targets) !== JSON.stringify(stage.targets)) throw new Error(`required exact evidence did not execute successfully: ${id}`)
}
const crateRoot = resolve(dirname(fileURLToPath(import.meta.url)), '..')
const specialtyItems = receipt.observed?.specialty ?? []
const observedSpecialty = new Map(specialtyItems.map(item => [item.path, item.sha256]))
if (observedSpecialty.size !== specialtyItems.length || observedSpecialty.size !== stages.get('specialty-suite-t036-t053').targets.length) throw new Error('specialty observations must be unique and exact')
for (const target of stages.get('specialty-suite-t036-t053').targets) {
  const path = `tests/${target}.rs`; const digest = sha256(await readFile(join(crateRoot, path)))
  if (observedSpecialty.get(path) !== digest) throw new Error(`specialty target missing or changed after execution: ${path}`)
}
const fullItems = receipt.observed?.fullPublic ?? []
const observedFull = new Map(fullItems.map(item => [item.path, item.sha256]))
if (observedFull.size !== fullItems.length || observedFull.size !== stages.get('unchanged-r5-full-public').targets.length) throw new Error('full-public observations must be unique and exact')
for (const target of stages.get('unchanged-r5-full-public').targets) {
  const path = `fixtures/scenarios/${target}.mjs`; const digest = sha256(await readFile(join(crateRoot, path)))
  if (observedFull.get(path) !== digest) throw new Error(`full-public fixture missing or changed after execution: ${path}`)
}
const loaderStage = stages.get('loader-public-behavior')
if (receipt.observed?.loader?.fixtureSha256 !== loaderStage.fixtureSha256
    || receipt.observed?.loader?.oracleSha256 !== loaderStage.oracleSha256
    || sha256(await readFile(join(crateRoot, 'fixtures/scenarios/loader-public-behavior.mjs'))) !== loaderStage.fixtureSha256
    || sha256(await readFile(join(crateRoot, 'artifacts/official-loader-public-behavior.json'))) !== loaderStage.oracleSha256) {
  throw new Error('loader behavior observed digest drift')
}
const typeItems = receipt.observed?.types ?? []
const expectedTypePaths = ['fixtures/type-contract.ts', 'tsconfig.official.json', 'tsconfig.target.json']
if (new Set(typeItems.map(item => item.path)).size !== typeItems.length
    || JSON.stringify(typeItems.map(item => item.path).sort()) !== JSON.stringify([...expectedTypePaths].sort())) throw new Error('type observations must be unique and exact')
for (const item of typeItems) {
  if (sha256(await readFile(join(crateRoot, item.path))) !== item.sha256) throw new Error(`type input changed after execution: ${item.path}`)
}
const fixtures = new Map(manifest.files.map((fixture) => [fixture.path, fixture]))
if (fixtures.size !== manifest.files.length) throw new Error('duplicate official fixture path')
const fixturePath = (name) => {
  const normalized = { configErrors: 'config-errors', 'type-contract': 'type-contract' }[name] ?? name
  return normalized === 'type-contract' ? 'fixtures/type-contract.ts' : `fixtures/scenarios/${normalized}.mjs`
}
const mandatory = source.rows.filter((row) => row.compatibility === 'mandatory-exact')
const sourceById = new Map(mandatory.map((row) => [row.id, row]))
if (sourceById.size !== mandatory.length) throw new Error('duplicate mandatory source row')
const specialtyByFixture = {
  surface: ['virtual_cordis_module'], context: ['context_differential', 'context_proxy', 'context_construction'],
  components: ['function_plugin', 'component_shapes', 'child_registry', 'child_update_replace', 'child_self_dispose', 'lifecycle_cleanup_differential'],
  services: ['service_object_identity', 'service_value_shapes', 'mixin_configured_inject', 'service_withdrawal_replacement'],
  events: ['event_modes_differential', 'bail_waterfall_differential', 'listener_routing_differential', 'nested_mutation_differential', 'around_next_differential', 'event_errors_differential'],
  effects: ['promise_effects_differential', 'iterator_effects_differential', 'lifecycle_cleanup_differential'],
  configErrors: ['config_standard_schema', 'error_shapes_differential'], modules: ['v8_actor_lifecycle', 'source_map_diagnostics'],
}

if (conformance.schemaVersion !== 1) throw new Error('conformance matrix schemaVersion must be 1')
if (conformance.profile !== 'minimal-ecmascript') throw new Error('conformance matrix must name the minimal-ecmascript profile')
if (conformance.coordinates?.cordis?.version !== '4.0.0-rc.13') throw new Error('Cordis version coordinate drift')
if (conformance.coordinates?.cordis?.commit !== '911b19dc13d7c48475ac015682be4d6677d31491') {
  throw new Error('Cordis commit coordinate drift')
}
if (conformance.coordinates?.loader?.version !== '1.0.0-rc.10'
    || conformance.coordinates?.loader?.commit !== '911b19dc13d7c48475ac015682be4d6677d31491') {
  throw new Error('Loader coordinate drift')
}
if (conformance.coordinates?.sourceMatrixSha256 !== sha256(sourceBytes)
    || conformance.coordinates?.fixtureManifestSha256 !== sha256(manifestBytes)
    || conformance.coordinates?.fixtureSetSha256 !== manifest.digest
    || conformance.coordinates?.evidenceManifestSha256 !== sha256(evidenceManifestBytes)) {
  throw new Error('source or fixture coordinate drift')
}
const officialRoot = await realpath(fixtureRoot)
for (const fixture of fixtures.values()) {
  const bytes = await readOfficialFixture(officialRoot, fixture.path)
  if (bytes.length !== fixture.bytes || sha256(bytes) !== fixture.sha256) {
    throw new Error(`official fixture bytes drift: ${fixture.path}`)
  }
}
if (conformance.rows.length !== mandatory.length) {
  throw new Error(`mandatory row count mismatch: expected ${mandatory.length}, received ${conformance.rows.length}`)
}

const seen = new Set()
for (const row of conformance.rows) {
  const expected = sourceById.get(row.id)
  if (!expected) throw new Error(`unknown mandatory row: ${row.id}`)
  if (seen.has(row.id)) throw new Error(`duplicate mandatory row: ${row.id}`)
  seen.add(row.id)
  if (row.package !== expected.package || row.symbol !== expected.symbol || row.kind !== expected.kind) {
    throw new Error(`source coordinate mismatch: ${row.id}`)
  }
  if (row.observables !== expected.observables || row.sourceEvidence !== expected.sourceEvidence) {
    throw new Error(`source evidence mismatch: ${row.id}`)
  }
  const shouldInclude = ['minimal-ecmascript', 'minimal-ecmascript-types'].includes(expected.environment)
  if (row.profile.included !== shouldInclude) throw new Error(`profile classification mismatch: ${row.id}`)
  if (row.profile?.source !== expected.environment || typeof row.profile?.included !== 'boolean') {
    throw new Error(`profile mapping missing: ${row.id}`)
  }
  if (!Array.isArray(row.officialFixtures) || row.officialFixtures.length === 0) {
    throw new Error(`official fixture mapping missing: ${row.id}`)
  }
  const expectedFixturePaths = expected.fixture.split(',').map(fixturePath).sort()
  const actualFixturePaths = row.officialFixtures.map((fixture) => fixture.path).sort()
  if (JSON.stringify(actualFixturePaths) !== JSON.stringify(expectedFixturePaths)) {
    throw new Error(`official fixture set mismatch: ${row.id}`)
  }
  for (const fixture of row.officialFixtures) {
    if (!fixture.path || !/^[0-9a-f]{64}$/.test(fixture.sha256) || fixture.unchanged !== true) {
      throw new Error(`official fixture digest is incomplete: ${row.id}`)
    }
    const pinned = fixtures.get(fixture.path)
    if (!pinned || pinned.sha256 !== fixture.sha256) throw new Error(`official fixture mapping drift: ${row.id}`)
  }
  if (!Array.isArray(row.targetTests) || (shouldInclude && row.targetTests.length === 0)) {
    throw new Error(`target test mapping missing: ${row.id}`)
  }
  if (!row.terminalLedger?.status) throw new Error(`terminal ledger mapping missing: ${row.id}`)
  if (!['exact-pass', 'partial-evidence', 'not-executed', 'out-of-profile'].includes(row.result?.status)) {
    throw new Error(`invalid result status: ${row.id}`)
  }
  if (row.result?.exact !== (row.result?.status === 'exact-pass')) {
    throw new Error(`exact flag disagrees with status: ${row.id}`)
  }
  if (!row.profile.included && row.result.status !== 'out-of-profile') {
    throw new Error(`excluded profile row must be out-of-profile: ${row.id}`)
  }
  if (row.result.exact) {
    if (!row.targetTests.every((test) => test.coverage === 'exact-public-row' && test.id && test.stage && test.command)) {
      throw new Error(`exact row lacks exact target coverage: ${row.id}`)
    }
    for (const test of row.targetTests) {
      const stage = stages.get(test.id)
      const result = results.get(test.id)
      if (!stage || result?.status !== 'pass' || test.command !== stage.command
          || !Array.isArray(test.targets) || !test.targets.every((target) => stage.targets.includes(target))) {
        throw new Error(`exact row cites unexecuted or altered evidence: ${row.id}/${test.id}`)
      }
    }
    const isType = expected.environment === 'minimal-ecmascript-types'
    const loaderBehavior = /^R0(3[4-9]|4[0-8])$/.test(row.id) || /^R2(7[3-9]|8[0-9]|9[0-2])$/.test(row.id)
    const typeEvidence = row.targetTests.find((test) => test.id === 'type-contract-differential')
    const loaderEvidence = row.targetTests.find((test) => test.id === 'loader-public-behavior')
    const hasTypeEvidence = JSON.stringify(typeEvidence?.targets) === JSON.stringify([
      'official TypeScript declaration', 'target TypeScript declaration',
    ])
    const fixtureNames = expected.fixture.split(',')
    const expectedScenarios = fixtureNames.filter((name) => name !== 'type-contract').map((name) => name === 'configErrors' ? 'config-errors' : name).sort()
    const full = row.targetTests.find((test) => test.id === 'unchanged-r5-full-public')
    const specialtyTargets = [...new Set(fixtureNames.flatMap((name) => specialtyByFixture[name] ?? []))].sort()
    const specialty = row.targetTests.find((test) => test.id === 'specialty-suite-t036-t053')
    if (isType ? !hasTypeEvidence
      : !full || JSON.stringify([...full.targets].sort()) !== JSON.stringify(expectedScenarios)
        || (specialtyTargets.length && (!specialty || JSON.stringify([...specialty.targets].sort()) !== JSON.stringify(specialtyTargets)))
        || (fixtureNames.includes('type-contract') && !hasTypeEvidence)
        || (loaderBehavior && JSON.stringify(loaderEvidence?.targets) !== JSON.stringify([row.id]))) {
      throw new Error(`exact row lacks discriminating executed evidence: ${row.id}`)
    }
    const ledgerStatus = isType ? 'not-applicable-type-only' : 'pass-zero'
    if (row.terminalLedger.status !== ledgerStatus) {
      throw new Error(`exact row lacks a terminal ledger: ${row.id}`)
    }
  }
}

const included = conformance.rows.filter((row) => row.profile.included)
const exact = included.filter((row) => row.result.exact)
const partial = included.filter((row) => row.result.status === 'partial-evidence')
const notExecuted = included.filter((row) => row.result.status === 'not-executed')
const excluded = conformance.rows.filter((row) => !row.profile.included)
if (conformance.summary?.mandatoryRows !== mandatory.length
    || conformance.summary?.includedRows !== included.length
    || conformance.summary?.exactPassed !== exact.length
    || conformance.summary?.partialEvidence !== partial.length
    || conformance.summary?.notExecuted !== notExecuted.length
    || conformance.summary?.outOfProfile !== excluded.length
    || conformance.summary?.minimalRuntimeRows !== included.filter((row) => row.profile.source === 'minimal-ecmascript').length
    || conformance.summary?.minimalTypeRows !== included.filter((row) => row.profile.source === 'minimal-ecmascript-types').length
    || conformance.summary?.nodeRuntimeRows !== excluded.filter((row) => row.profile.source === 'node').length
    || conformance.summary?.nodeTypeRows !== excluded.filter((row) => row.profile.source === 'node-types').length) {
  throw new Error('conformance summary does not match rows')
}

const exactReady = included.length > 0
  && exact.length === included.length
  && conformance.gates?.packageBytes?.status === 'pass'
  && conformance.gates?.sourceTransform?.status === 'pass'
  && conformance.gates?.wrapper?.status === 'pass'
  && conformance.gates?.terminalLedgers?.status === 'pass'
if (conformance.exactClaim !== exactReady) throw new Error('exact claim disagrees with mandatory gates')
if (mode === 'require-exact' && !exactReady) {
  throw new Error(`minimal exact profile is not closed: ${included.length - exact.length} mandatory rows remain`)
}

console.log(`validated ${mandatory.length} mandatory rows; minimal exact=${exactReady}`)
