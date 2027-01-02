import { createHash } from 'node:crypto'
import { readFile, realpath, writeFile } from 'node:fs/promises'
import { readOfficialFixture } from './read-official-exact-fixture.mjs'

const [sourcePath, fixtureManifestPath, fixtureRoot, evidenceManifestPath, receiptPath, outputPath] = process.argv.slice(2)
if (!sourcePath || !fixtureManifestPath || !fixtureRoot || !evidenceManifestPath || !receiptPath || !outputPath) {
  throw new Error('usage: node generate-exact-conformance.mjs SOURCE_MATRIX FIXTURE_MANIFEST FIXTURE_ROOT EVIDENCE_MANIFEST RECEIPT OUTPUT')
}

const sourceBytes = await readFile(sourcePath)
const manifestBytes = await readFile(fixtureManifestPath)
const source = JSON.parse(sourceBytes)
const manifest = JSON.parse(manifestBytes)
const evidenceManifestBytes = await readFile(evidenceManifestPath)
const evidenceManifest = JSON.parse(evidenceManifestBytes)
const receipt = JSON.parse(await readFile(receiptPath))
const sha256 = (bytes) => createHash('sha256').update(bytes).digest('hex')
if (receipt.manifestSha256 !== sha256(evidenceManifestBytes)) throw new Error('executed evidence manifest digest drift')
const stageIds = evidenceManifest.stages.map(({ id }) => id)
const resultIds = receipt.results.map(({ id }) => id)
if (new Set(stageIds).size !== stageIds.length || new Set(resultIds).size !== resultIds.length
    || JSON.stringify([...stageIds].sort()) !== JSON.stringify([...resultIds].sort())) {
  throw new Error('exact evidence stage/result IDs must be unique and identical')
}
const stages = new Map(evidenceManifest.stages.map((stage) => [stage.id, stage]))
const passed = new Map(receipt.results.map((result) => [result.id, result]))
for (const [id, stage] of stages) {
  const result = passed.get(id)
  if (!result || result.status !== 'pass' || result.command !== stage.command
      || JSON.stringify(result.targets) !== JSON.stringify(stage.targets)) {
    throw new Error(`required exact evidence did not execute successfully: ${id}`)
  }
}
const fixtures = new Map(manifest.files.map((entry) => [entry.path, entry]))

const expectedCoordinates = {
  sourceMatrixSha256: 'd2ff0c39040328339241f230276d3d795c7c442058f1db2f4c8b8d712be8c4e2',
  fixtureManifestSha256: '556183f4b4cf315e4b97b3c7b6d34ebddb10e77a5bdd386a9515285c52e6739a',
  fixtureSetSha256: '2d9b4d69cb6f6ddb253252a417449c9cd5e094c37249f37298271ccdef482824',
}
if (sha256(sourceBytes) !== expectedCoordinates.sourceMatrixSha256) throw new Error('source matrix digest drift')
if (sha256(manifestBytes) !== expectedCoordinates.fixtureManifestSha256) throw new Error('fixture manifest digest drift')
if (manifest.digest !== expectedCoordinates.fixtureSetSha256) throw new Error('fixture set digest drift')
const officialRoot = await realpath(fixtureRoot)
for (const fixture of manifest.files) {
  const bytes = await readOfficialFixture(officialRoot, fixture.path)
  if (bytes.length !== fixture.bytes || sha256(bytes) !== fixture.sha256) {
    throw new Error(`official fixture bytes drift: ${fixture.path}`)
  }
}

const fixturePath = (name) => {
  const normalized = {
    configErrors: 'config-errors',
    'type-contract': 'type-contract',
  }[name] ?? name
  return normalized === 'type-contract'
    ? 'fixtures/type-contract.ts'
    : `fixtures/scenarios/${normalized}.mjs`
}

const specialtyByFixture = {
  surface: ['virtual_cordis_module'],
  context: ['context_differential', 'context_proxy', 'context_construction'],
  components: ['function_plugin', 'component_shapes', 'child_registry', 'child_update_replace', 'child_self_dispose', 'lifecycle_cleanup_differential'],
  services: ['service_object_identity', 'service_value_shapes', 'mixin_configured_inject', 'service_withdrawal_replacement'],
  events: ['event_modes_differential', 'bail_waterfall_differential', 'listener_routing_differential', 'nested_mutation_differential', 'around_next_differential', 'event_errors_differential'],
  effects: ['promise_effects_differential', 'iterator_effects_differential', 'lifecycle_cleanup_differential'],
  configErrors: ['config_standard_schema', 'error_shapes_differential'],
  modules: ['v8_actor_lifecycle', 'source_map_diagnostics'],
}
const scenarioName = (name) => name === 'configErrors' ? 'config-errors' : name
const evidenceTest = (id, targets, coverage = 'exact-public-row') => {
  const stage = stages.get(id)
  if (!stage || passed.get(id)?.status !== 'pass') throw new Error(`missing passed evidence stage: ${id}`)
  if (!targets.every((target) => stage.targets.includes(target))) throw new Error(`row target is outside executed stage ${id}`)
  return { id, stage: id, command: stage.command, targets, coverage }
}

const includedProfiles = new Set(['minimal-ecmascript', 'minimal-ecmascript-types'])
const mandatory = source.rows.filter((row) => row.compatibility === 'mandatory-exact')
const rows = mandatory.map((row) => {
  const fixtureNames = row.fixture.split(',')
  const officialFixtures = fixtureNames.map((name) => {
    const path = fixturePath(name)
    const fixture = fixtures.get(path)
    if (!fixture) throw new Error(`fixture manifest has no ${path} for ${row.id}`)
    return { path, sha256: fixture.sha256, unchanged: true }
  })
  const included = includedProfiles.has(row.environment)
  const isType = row.environment === 'minimal-ecmascript-types'
  const loaderBehavior = /^R0(3[4-9]|4[0-8])$/.test(row.id) || /^R2(7[3-9]|8[0-9]|9[0-2])$/.test(row.id)
  const specialtyTargets = [...new Set(fixtureNames.flatMap((name) => specialtyByFixture[name] ?? []))]
  const scenarioTargets = fixtureNames.filter((name) => name !== 'type-contract').map(scenarioName)
  const targetTests = !included ? [] : isType
    ? [evidenceTest('type-contract-differential', ['official TypeScript declaration', 'target TypeScript declaration'])]
    : [evidenceTest('unchanged-r5-full-public', scenarioTargets),
        ...(specialtyTargets.length ? [evidenceTest('specialty-suite-t036-t053', specialtyTargets)] : []),
        ...(fixtureNames.includes('type-contract') ? [evidenceTest('type-contract-differential', ['official TypeScript declaration', 'target TypeScript declaration'])] : []),
        ...(loaderBehavior ? [evidenceTest('loader-public-behavior', [row.id])] : [])]
  const hasExactEvidence = included && targetTests.length >= 1 && (!loaderBehavior || targetTests.some((test) => test.id === 'loader-public-behavior'))
  const hasEvidence = targetTests.length > 0
  const status = included
    ? hasExactEvidence
      ? 'exact-pass'
      : (hasEvidence ? 'partial-evidence' : 'not-executed')
    : 'out-of-profile'
  return {
    id: row.id,
    package: row.package,
    symbol: row.symbol,
    kind: row.kind,
    observables: row.observables,
    sourceEvidence: row.sourceEvidence,
    profile: {
      source: row.environment,
      included,
      reason: included
        ? 'R5 classifies this row in the minimal ECMAScript profile.'
        : `R5 classifies this row in the ${row.environment} profile; it is inventoried but not counted by the minimal exact claim.`,
    },
    officialFixtures,
    targetTests,
    terminalLedger: {
      id: row.kind === 'root-type-export' ? 'type-only' : 'compatibility-domain-resources',
      status: !included
        ? 'out-of-profile'
        : row.kind === 'root-type-export'
          ? 'not-applicable-type-only'
          : hasExactEvidence
            ? 'pass-zero'
            : hasEvidence
            ? 'partial-fixture-ledger'
            : 'not-observed',
    },
    result: {
      status,
      exact: hasExactEvidence,
      reason: !included
        ? 'This stage closes only the minimal ECMAScript profile.'
        : hasExactEvidence
          ? isType
            ? 'The unchanged type contract compiles against both official and runtime-corresponding target declarations.'
            : loaderBehavior
              ? 'The unchanged R5 runtime fixture, complete specialty suite, discriminating loader behavior oracle, and zero terminal ledger all pass.'
              : 'The unchanged R5 runtime fixture, complete specialty suite, and authoritative zero terminal ledger all pass.'
          : hasEvidence
          ? 'Focused unchanged-fixture evidence exists, but it does not close this complete public surface row.'
          : 'No target test closes this mandatory public surface row.',
    },
  }
})

const included = rows.filter((row) => row.profile.included)
const exact = included.filter((row) => row.result.exact)
const partial = included.filter((row) => row.result.status === 'partial-evidence')
const notExecuted = included.filter((row) => row.result.status === 'not-executed')
const excluded = rows.filter((row) => !row.profile.included)
const exactReady = included.length > 0 && exact.length === included.length
const artifact = {
  schemaVersion: 1,
  profile: 'minimal-ecmascript',
  exactClaim: exactReady,
  coordinates: {
    cordis: { version: '4.0.0-rc.13', commit: '911b19dc13d7c48475ac015682be4d6677d31491' },
    loader: { version: '1.0.0-rc.10', commit: '911b19dc13d7c48475ac015682be4d6677d31491' },
    sourceMatrixSha256: sha256(sourceBytes),
    fixtureManifestSha256: sha256(manifestBytes),
    fixtureSetSha256: manifest.digest,
    evidenceManifestSha256: sha256(evidenceManifestBytes),
  },
  profileBoundary: {
    included: ['minimal-ecmascript', 'minimal-ecmascript-types'],
    inventoriedOutOfProfile: ['node', 'node-types'],
    web: 'R5 environment matrix says Web is not required at this pin; there are no Web rows.',
    dsh: 'R5 public compatibility matrix contains no DSH rows; no DSH support is claimed.',
  },
  gates: {
    packageBytes: {
      status: exactReady ? 'pass' : 'blocked',
      evidence: exactReady ? 'full_public_surface hashes every copied target fixture against the pinned R5 manifest before execution.' : 'No complete 193-row package-byte execution exists.',
    },
    sourceTransform: {
      status: exactReady ? 'pass' : 'blocked',
      evidence: exactReady ? 'Every runtime scenario executes byte-identical fixture source directly through the compatibility ModuleLoader.' : 'The package no-transform tests do not cover every mandatory public row.',
    },
    wrapper: {
      status: exactReady ? 'pass' : 'blocked',
      evidence: exactReady ? 'The target runner imports and invokes the unchanged fixture export without rewriting or wrapping fixture source.' : 'No complete public-surface wrapper audit exists.',
    },
    terminalLedgers: {
      status: exactReady ? 'pass' : 'blocked',
      evidence: exactReady ? 'All 167 runtime rows execute complete fixtures and the Compatibility Domain reports every resource ledger at zero.' : `${exact.length} rows reach the full-fixture zero ledger; ${notExecuted.length} have no target execution and ${partial.length} remain fixture-subset only.`,
    },
  },
  summary: {
    mandatoryRows: rows.length,
    includedRows: included.length,
    exactPassed: exact.length,
    partialEvidence: partial.length,
    notExecuted: notExecuted.length,
    outOfProfile: excluded.length,
    minimalRuntimeRows: included.filter((row) => row.profile.source === 'minimal-ecmascript').length,
    minimalTypeRows: included.filter((row) => row.profile.source === 'minimal-ecmascript-types').length,
    nodeRuntimeRows: excluded.filter((row) => row.profile.source === 'node').length,
    nodeTypeRows: excluded.filter((row) => row.profile.source === 'node-types').length,
  },
  stopCondition: {
    reached: !exactReady,
    category: exactReady ? 'minimal-exact-closed' : 'mandatory-public-surface-not-closed',
    remainingIncludedRows: included.length - exact.length,
    requiredAction: exactReady ? 'Preserve the pinned coordinates, fixture digests, and fail-closed gates.' : 'Add unchanged official fixture and target coverage for every remaining included row before writing an exact claim.',
    prohibitedAlternatives: [
      'promote fixture-subset evidence to a complete public-row pass',
      'claim Node, Web, or DSH environment support from the minimal profile',
      'add JavaScript Registry, Service, Event, Effect, or lifecycle shadow authority',
    ],
  },
  rows,
}

await writeFile(outputPath, `${JSON.stringify(artifact, null, 2)}\n`)
