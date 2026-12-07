import assert from 'node:assert/strict'
import { execFileSync, spawnSync } from 'node:child_process'
import { mkdir, mkdtemp, open, readFile, realpath, writeFile } from 'node:fs/promises'
import { join, resolve } from 'node:path'
import { pathToFileURL } from 'node:url'
import { assertAuditedCases, assertEvidenceTree } from './conformance-authority.mjs'
import { canonicalCompiler, sha256 } from './p4-conformance-evidence.mjs'

export const d07Owner = 'mixed-package-plan'
export const d07Path = 'crates/cordis-js-exact-prototype/src/d07.rs'
const verifier = 'scripts/verify-d07-conformance.mjs'
const testName = 'v8_host::d07::mixed_pinned_plan'
const pin = 'fcc0ad462172522aaf5c93a7b2e01f6b9f0b0159'
const inventoryPath = 'docs/research/cordis-rs/dsh-web-inventory.json'
const packageGraphPin = '49e657501ee5848265cf2a156171ec3fcc1cb30f86b111a9534fca9e7b54daaa'
const hostPath = 'crates/cordis-js-exact-prototype/src/host.js'
const statePin = '5e273bd6b4840976464a626325578de9ba138928e7feb2f5733827cb68252c26'
const restartRow = 'ui-brand-official'
const nativeRow = 'd07-native'
const digest = value => sha256(JSON.stringify(value))
const isHash = value => typeof value === 'string' && /^[0-9a-f]{64}$/.test(value)
const isInstance = value => Number.isSafeInteger(value) && value > 0

const ledger = `
activeInstance childFibers childRealms consumedNextTokens contextHandles diagnosticRecords dispatchSessions
effectCallbacks effectChildren effectGenerations effectOutcomes effectReplies environmentTimerOwners
environmentTimers eventCallbacks eventHubs externalEffectBridgeHandles externalEffectClaims
fetchBodies fetchReaders fetchRequests fiberProjections foreignContexts functionPluginEffects
jsChildProjections jsRegistryProjections jsRootProjections loaderEntries mixinRegistrations
nativeDescriptorReaders nativeDescriptorWriters packageGraphLeases packageGraphOwners pendingChildFibers pendingInvocations pendingTrace
portableCapabilityOwned portableCapabilityReceivers portableCapabilityRefs portableCapabilitySenders
portableEventCallbacks portableEventFailureReceipts portableEventInvocation portableEventNext
portableEventNextFailures portableEventWaterfalls portableProviderInvocations portableProviders
portableReferences preparedConfigValues registryIdentities rootEffectGroups rootProjections
rootServicePublications runtimeOwners runtimes serviceValues
`.trim().split(/\s+/)

const scopes = [['native', 'native-rust'], ['js', 'js-dsh-web-t059']]

export function assertD07Mapping(semantic, owners, requirements, profiles) {
  const requirement = requirements.requirements.find(row => row.id === 'D07')
  assert.deepEqual(requirement, {
    id: 'D07', source: 'issue-95', section: 'loader-package',
    observable: 'one LoadPlan consumes unchanged package metadata and graphs',
    nearestRival: 'compatibility manifest or source transform', level: 'mandatory',
  }, 'D07 requirement drift')
  const rows = semantic.cases.filter(row => row.requirementId === 'D07')
  assert.equal(rows.length, scopes.length, 'D07 scope inventory drift')
  for (const [backend, profileId] of scopes) {
    const profile = profiles.profiles.find(row => row.id === profileId)
    assert.ok(profile?.claimedPlatformIds.includes('linux-x86_64-canonical') &&
      profile.backend === (backend === 'js' ? 'v8' : 'native') &&
      profile.environmentProfile === (backend === 'js' ? 'node-backed-web-t059' : 'host'), 'D07 profile applicability drift')
    const row = rows.find(row => row.id === `D07/${backend}`)
    assert.ok(row && row.profileId === profileId && row.ownerId === d07Owner &&
      row.ownerPath === d07Path && row.testName === 'mixed_pinned_plan' &&
      row.status === 'mapped-unverified' && row.evidenceKind === 'runtime-trace' &&
      row.exclusionId === undefined, `D07/${backend} mapping drift`)
  }
  assert.deepEqual(owners.owners.find(row => row.id === d07Owner), {
    id: d07Owner, requirementIds: ['D07'], sourcePath: d07Path, verifierPath: verifier,
    assertionIds: [testName],
  }, 'D07 owner drift')
}

export function validateD07Trace(trace, inventory, nativeArtifactSha256, hostSha256) {
  assert.equal(trace.schemaVersion, 1)
  assert.equal(trace.scope, 't062-web-statically-enabled')
  assert.equal(trace.environment, 'node-backed-web-t059')
  assert.equal(trace.upstreamRevision, pin)
  assert.equal(trace.inventorySha256, inventory.inventorySha256)
  assert.equal(trace.graphSha256, digest(trace.graph), 'resolved graph digest mismatch')
  const { 'cordis:host': host, ...packageModules } = trace.graph.modules
  assert.deepEqual(host, [hostSha256], 'resolved Host source does not match this checkout')
  assert.equal(digest({ ...trace.graph, modules: packageModules }), packageGraphPin,
    'resolved pinned package graph contents drift')
  assert.deepEqual(trace.rows.map(row => row.id), [nativeRow, ...inventory.entries.map(row => row.id)])
  assert.equal(digest(trace.rows.map(({ id, state, missingServices }) =>
    [id, state, [...missingServices].sort()])), statePin, 'per-entry runtime state drift')
  const [native, ...js] = trace.rows
  assert.deepEqual(native.identity, {
    artifactSha256: nativeArtifactSha256,
    package: 'cordis-js-exact-prototype',
    entrypoint: 'd07::Native',
  })
  assert.ok(isHash(nativeArtifactSha256), 'native artifact digest missing')
  assert.equal(native.instance, null)
  assert.deepEqual(trace.nativeLifecycle, { applied: 2, cleaned: 2 })
  for (const [i, row] of js.entries()) {
    const expected = inventory.entries[i]
    const identity = row.identity
    assert.deepEqual(identity, {
      package: expected.package, module: expected.module, entrypoint: expected.runtime.modulePath,
      trackedPackageSha256: expected.packageContentSha256, builtEntrySha256: identity.builtEntrySha256,
    })
    assert.ok(isHash(identity.builtEntrySha256) &&
      trace.graph.modules[`dsh:/${identity.entrypoint}`]?.includes(identity.builtEntrySha256),
    `built entry does not match measured bytes: ${row.id}`)
    assert.equal(row.state === 'Disabled', expected.enablement !== 'enabled', `enablement drift: ${row.id}`)
    assert.ok(row.state === 'Active' ? isInstance(row.instance) : row.instance === null)
  }
  for (const row of trace.rows) {
    assert.equal(row.terminal, row.state === 'Disabled' ? 'not-admitted' : 'withdrawn')
    assert.equal(row.restartCount, Number(row.id === nativeRow || row.id === restartRow))
  }
  const { row, oldInstance, newInstance } = trace.jsRestart
  assert.equal(row, restartRow)
  assert.ok(isInstance(oldInstance) && oldInstance !== newInstance)
  assert.equal(newInstance, js.find(({ id }) => id === restartRow).instance)
  const instances = [oldInstance, ...js.flatMap(({ instance }) => instance === null ? [] : [instance])]
  assert.equal(new Set(instances).size, instances.length, 'duplicate routed instance')
  instances.sort((a, b) => a - b)
  assert.deepEqual(trace.allocated, instances)
  assert.deepEqual(trace.closed, instances)
  assert.deepEqual(trace.terminal, {
    fibers: 1, services: 0, state: 'Closed', cleanupError: null,
    actor: [0, 0, 0, 0, 0, 0],
    preDropLedger: Object.fromEntries(ledger.map(key => [key, 0])),
  }, 'terminal resource evidence drift')
}

export async function verifyD07Cases(root, semantic, record = () => {}) {
  const tree = assertEvidenceTree(root)
  const authoritySha256 = await assertAuditedCases(root, semantic)
  const upstream = await realpath(process.env.CORDIS_D07_DSH_ROOT)
  const git = (...args) => execFileSync('git', ['--no-optional-locks', '-C', upstream, ...args],
    { encoding: 'utf8' }).trim()
  const assertPin = () => {
    assert.equal(git('rev-parse', 'HEAD'), pin)
    assert.equal(git('status', '--porcelain'), '', 'pinned DSH checkout is dirty')
  }
  assertPin()
  const inventoryBytes = await readFile(join(root, inventoryPath))
  assert.equal(sha256(inventoryBytes), '09cde9712b27c358d337fa5933d2d226cd16af0f24c3e80c24fbf627b747653f')
  const { env, version } = await canonicalCompiler(root)
  const sysroot = execFileSync('rustc', ['--print', 'sysroot'], { cwd: root, env, encoding: 'utf8' }).trim()
  const cargo = join(sysroot, 'bin', 'cargo')
  const output = join(root, 'target/conformance')
  await mkdir(output, { recursive: true })
  const directory = await mkdtemp(join(output, 'd07-'))
  const tracePath = join(directory, 'trace.json')
  const log = await open(join(directory, 'run.log'), 'wx')
  const args = ['test', '--locked', '-p', 'cordis-js-exact-prototype', '--features',
    'dsh-host', '--lib', '--', '--ignored', '--exact', testName, '--nocapture']
  try {
    await log.write(version)
    const result = spawnSync(cargo, args, {
      cwd: root, env: { ...env, CORDIS_D07_DSH_ROOT: upstream, CORDIS_D07_TRACE: tracePath },
      stdio: ['ignore', log.fd, log.fd], timeout: 1_800_000,
    })
    if (result.error || result.status !== 0) {
      throw new Error(`D07 execution failed, see ${directory}/run.log`, { cause: result.error })
    }
  } finally {
    await log.close()
  }
  const logBytes = await readFile(join(directory, 'run.log'))
  assert.match(logBytes.toString(), /^test v8_host::d07::mixed_pinned_plan \.\.\. ok$/m)
  assert.match(logBytes.toString(), /^test result: ok\. 1 passed; 0 failed;/m)
  const traceBytes = await readFile(tracePath)
  const binaries = [...logBytes.toString().matchAll(/^\s*Running unittests src\/lib\.rs \(([^\r\n]+)\)$/gm)]
  assert.equal(binaries.length, 1, 'D07 log lacks the unique native test executable')
  const binary = resolve(root, binaries[0][1])
  const nativeArtifactSha256 = execFileSync('sha256sum', [binary], { encoding: 'utf8' }).split(/\s+/)[0]
  const hostSource = await readFile(join(root, hostPath), 'utf8')
  const hostSha256 = sha256(hostSource.replaceAll('/* cordis-test-support:waterfall-second-resume */', ''))
  validateD07Trace(JSON.parse(traceBytes), JSON.parse(inventoryBytes), nativeArtifactSha256, hostSha256)
  assertPin()
  assertEvidenceTree(root, tree)
  const cases = scopes.map(([backend]) => `requirement/D07/${backend}`)
  await writeFile(join(directory, 'receipt.json'), JSON.stringify({
    schemaVersion: 1, sourceTree: tree, authoritySha256, pin, cases, nativeArtifactSha256, command: ['cargo', ...args],
    traceSha256: sha256(traceBytes), logSha256: sha256(logBytes),
  }, null, 2) + '\n', { flag: 'wx' })
  console.log(`Verified D07/native and D07/js at ${directory}`)
  record(cases, [join(directory, 'receipt.json'), join(directory, 'run.log'), tracePath])
  return cases
}

if (process.argv[1] && import.meta.url === pathToFileURL(resolve(process.argv[1])).href) {
  const root = resolve(import.meta.dirname, '..')
  const read = async path => JSON.parse(await readFile(join(root, path)))
  const semantic = await read('conformance/semantic-cases.json')
  assertD07Mapping(semantic, await read('conformance/owner-tests.json'),
    await read('conformance/requirements.json'), await read('conformance/profiles.json'))
  await verifyD07Cases(root, semantic)
}
