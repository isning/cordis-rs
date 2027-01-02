import { fileURLToPath } from 'node:url'
import { assertD07Mapping, verifyD07Cases } from './verify-mixed-plan-conformance.mjs'
import { d13LibraryArtifacts, d13Owner, d13Scope, validateD13Receipt } from './native-distribution-evidence.mjs'
import { verifyP5Cases } from './fault-conformance-evidence.mjs'
import { verifyD14 as runD14 } from './verify-build-conformance.mjs'
import { verifyExactCases } from './exact-conformance-evidence.mjs'
import { assertEvidenceTree } from './conformance-authority.mjs'
import { execFileSync } from 'node:child_process'
import { canonicalCompiler, p4Owner, p4Path, p4Platform, p4Scopes, validateP4Receipt } from './interop-conformance-evidence.mjs'
import { createHash } from 'node:crypto'
import { readFile, realpath, writeFile } from 'node:fs/promises'
import { dirname, join, relative, resolve, sep } from 'node:path'

const mode = process.argv[2] ?? 'structure'
if (!['structure', 'release'].includes(mode)) throw new Error('usage: node scripts/validate-conformance.mjs [structure|release]')
const root = resolve(dirname(fileURLToPath(import.meta.url)), '..')
const read = async (path) => JSON.parse(await readFile(resolve(root, path), 'utf8'))
const sha256 = async (path) => createHash('sha256').update(await readFile(resolve(root, path))).digest('hex')
const options = process.argv.slice(3)
const matrixPath = options[0] && !options[0].startsWith('--')
  ? options.shift() : 'conformance/matrix.json'
const flagNames = new Set([
  '--verify-d00-d06', '--verify-d09-p3', '--verify-d14',
  '--verify-p5', '--verify-d13', '--verify-d07',
])
const flags = new Set()
const evidenceArgs = []
for (const arg of options) {
  if (!flagNames.has(arg)) {
    evidenceArgs.push(arg)
  } else {
    if (flags.has(arg)) throw new Error(`duplicate release option: ${arg}`)
    flags.add(arg)
  }
}
const suites = []
if (flags.has('--verify-d00-d06')) suites.push('early')
if (flags.has('--verify-d09-p3')) suites.push('later')
const [p4Receipt, r5Root, ...extra] = evidenceArgs
if (extra.length || (mode === 'structure' && (evidenceArgs.length || flags.size))
    || evidenceArgs.some(value => value.startsWith('--'))) {
  throw new Error('usage: node scripts/validate-conformance.mjs release [MATRIX [P4_RECEIPT|- [R5_ROOT]]] [--verify-d00-d06] [--verify-d09-p3] [--verify-d14] [--verify-p5] [--verify-d13] [--verify-d07]')
}
const expectedAuthorityPaths = [
  'conformance/requirements.json', 'conformance/profiles.json', 'conformance/platforms.json',
  'conformance/exclusions.json', 'conformance/owner-tests.json', 'conformance/negative-cases.json',
  'conformance/performance.json', 'conformance/semantic-cases.json',
  'crates/cordis-backend-v8/artifacts/exact-conformance-matrix.json',
]
const authorityDigests = new Map()
const [matrix, requirements, profiles, platforms, exclusions, owners, negative, performance, semantic, exact] =
  await Promise.all([matrixPath, ...expectedAuthorityPaths].map(async path => {
    const bytes = await readFile(resolve(root, path))
    authorityDigests.set(path, createHash('sha256').update(bytes).digest('hex'))
    return JSON.parse(bytes)
  }))

const unique = (items, label) => {
  if (new Set(items).size !== items.length) throw new Error(`duplicate ${label}`)
  return new Set(items)
}
if (matrix.schemaVersion !== 1) throw new Error('unsupported matrix schema')
const requirementIds = unique(requirements.requirements.map(({ id }) => id), 'requirement')
const profileIds = unique(profiles.profiles.map(({ id }) => id), 'profile')
const platformIds = unique(platforms.platforms.map(({ id }) => id), 'platform')
const exclusionIds = unique(exclusions.exclusions.map(({ id }) => id), 'exclusion')
const ownerIds = unique(owners.owners.map(({ id }) => id), 'owner')
unique(matrix.cases.map(({ id }) => id), 'case')
if (JSON.stringify(matrix.authorityInputs.map(({ path }) => path).sort()) !== JSON.stringify([...expectedAuthorityPaths].sort())) throw new Error('authority input inventory mismatch')
if (JSON.stringify([...requirementIds].sort()) !== JSON.stringify([...matrix.requirements].sort())) throw new Error('requirement inventory mismatch')
if (JSON.stringify([...profileIds].sort()) !== JSON.stringify([...matrix.profiles].sort())) throw new Error('profile inventory mismatch')
if (JSON.stringify([...platformIds].sort()) !== JSON.stringify([...matrix.platforms].sort())) throw new Error('platform inventory mismatch')
if (JSON.stringify([...exclusionIds].sort()) !== JSON.stringify([...matrix.exclusions].sort())) throw new Error('exclusion inventory mismatch')
for (const input of matrix.authorityInputs) {
  if (authorityDigests.get(input.path) !== input.sha256) throw new Error(`authority input drift: ${input.path}`)
}
const exactRows = unique(exact.rows.map(({ id }) => id), 'exact source row')
const matrixRows = matrix.cases.filter(({ requirementId }) => requirementId === 'R5')
const expandedRows = unique(matrixRows.map(({ sourceRowId }) => sourceRowId), 'expanded exact row')
if (JSON.stringify([...exactRows].sort()) !== JSON.stringify([...expandedRows].sort())) throw new Error('R5 row set mismatch')
for (const row of matrixRows) {
  const source = exact.rows.find(({ id }) => id === row.sourceRowId)
  const profile = source.profile.included ? 'js-minimal-exact'
    : ['node', 'node-types'].includes(source.profile.source) ? 'js-node' : 'js-web'
  if (row.id !== `R5/${source.id}` || row.ownerId !== 'exact-js-r5' || row.mandatory !== true
    || row.profileId !== profile || row.platformId !== p4Platform
    || row.evidenceKind !== 'official-js' || row.terminalAssertion !== source.terminalLedger.status) throw new Error(`invalid exact row mapping: ${row.id}`)
  if (JSON.stringify([...row.targetTestIds].sort()) !== JSON.stringify(source.targetTests.map(({ id }) => id).sort())) throw new Error(`target test mapping drift: ${row.id}`)
  const expected = source.profile.included ? 'applicable' : 'out-of-profile'
  if (row.applicability !== expected) throw new Error(`profile applicability drift: ${row.id}`)
  if (source.profile.included && row.status !== 'pass') throw new Error(`claimed exact row is not pass: ${row.id}`)
  if (!source.profile.included && row.status !== 'out-of-profile') throw new Error(`unclaimed environment row is falsely green: ${row.id}`)
}
for (const requirement of requirements.requirements) {
  if (!matrix.cases.some(({ requirementId }) => requirementId === requirement.id)) throw new Error(`requirement has no case: ${requirement.id}`)
  if (!owners.owners.some((owner) => owner.requirementIds.includes(requirement.id))) throw new Error(`requirement has no owner: ${requirement.id}`)
}
unique(semantic.cases.map(({ id }) => id), 'semantic case')
for (const item of semantic.cases) {
  if (!requirementIds.has(item.requirementId) || item.requirementId === 'R5' || !profileIds.has(item.profileId)
    || !ownerIds.has(item.ownerId) || !item.evidenceKind || !item.testName || !item.expectedTrace || !item.terminalOutcome || !['mapped-unverified', 'gap'].includes(item.status)) throw new Error(`incomplete semantic case: ${item.id}`)
  const owner = owners.owners.find(({ id }) => id === item.ownerId)
  if (!owner.requirementIds.includes(item.requirementId)) throw new Error(`semantic owner does not claim requirement: ${item.id}`)
  const source = await readFile(resolve(root, item.ownerPath), 'utf8')
  if (!source.includes(item.testName) && !(item.ownerId === p4Owner && item.ownerPath === p4Path)) throw new Error(`semantic owner assertion missing: ${item.id}/${item.testName}`)
  if (item.status === 'gap' && (!item.exclusionId || !exclusionIds.has(item.exclusionId))) throw new Error(`semantic gap lacks exclusion: ${item.id}`)
  const generated = matrix.cases.find(({ id }) => id === `requirement/${item.id}`)
  const requirement = requirements.requirements.find(({ id }) => id === item.requirementId)
  if (!generated || generated.requirementId !== item.requirementId || generated.platformId !== p4Platform
    || generated.applicability !== 'applicable' || generated.mandatory !== (requirement.level === 'mandatory')
    || generated.exclusionId !== item.exclusionId || generated.evidenceKind !== item.evidenceKind
    || generated.profileId !== item.profileId || generated.ownerId !== item.ownerId || generated.status !== item.status
    || generated.expectedTrace !== item.expectedTrace || generated.terminalAssertion !== item.terminalOutcome
    || JSON.stringify(generated.targetTestIds) !== JSON.stringify([item.testName])) throw new Error(`semantic case mapping drift: ${item.id}`)
}
if (matrix.cases.length !== exact.rows.length + semantic.cases.length) throw new Error('case inventory mismatch')
assertD07Mapping(semantic, owners, requirements, profiles)
const d13 = semantic.cases.find(({ id }) => `requirement/${id}` === d13Scope.caseId)
if (d13?.ownerId !== d13Owner || d13.requirementId !== 'D13' || d13.profileId !== d13Scope.profileId
    || d13.testName !== d13Scope.testId || d13.ownerPath !== 'crates/cordis/tests/facade.rs') {
  throw new Error('D13 authority mapping drift')
}
for (const scope of p4Scopes) {
  const item = semantic.cases.find(({ id }) => `requirement/${id}` === scope.caseId)
  if (item?.ownerId !== p4Owner || item.ownerPath !== p4Path || item.profileId !== scope.profileId
    || item.testName !== scope.testId || item.requirementId !== 'P4') {
    throw new Error(`P4 authority mapping drift: ${scope.caseId}`)
  }
}
for (const requirement of requirements.requirements.filter(({ id }) => id !== 'R5')) {
  if (!semantic.cases.some(({ requirementId }) => requirementId === requirement.id)) throw new Error(`requirement lacks semantic cases: ${requirement.id}`)
}
for (const owner of owners.owners) {
  if (!owner.assertionIds?.length) throw new Error(`owner has no concrete assertions: ${owner.id}`)
  await readFile(resolve(root, owner.sourcePath))
  await readFile(resolve(root, owner.verifierPath))
}
for (const item of matrix.cases) {
  if (!requirementIds.has(item.requirementId) || !profileIds.has(item.profileId) || !platformIds.has(item.platformId) || !ownerIds.has(item.ownerId)) throw new Error(`unresolved case reference: ${item.id}`)
  if (item.mandatory && item.status === 'out-of-profile' && item.applicability !== 'out-of-profile') throw new Error(`mandatory case waived green: ${item.id}`)
}
for (const exclusion of exclusions.exclusions) {
  if (!exclusion.reasonCode || !exclusion.authorityRefs.length || !exclusion.revisitTrigger) throw new Error(`incomplete exclusion: ${exclusion.id}`)
  if (!exclusion.requirementIds.every((id) => requirementIds.has(id)) || !exclusion.profileIds.every((id) => profileIds.has(id))) throw new Error(`unresolved exclusion: ${exclusion.id}`)
}
unique(negative.cases.map(({ id }) => id), 'negative case')
for (const item of negative.cases) {
  if (!requirementIds.has(item.requirementId) || !profileIds.has(item.profileId) || !item.expectedPhase || !item.expectedResult || !item.ownerPath || !item.testName) throw new Error(`incomplete negative case: ${item.id}`)
  const source = await readFile(resolve(root, item.ownerPath), 'utf8')
  if (!source.includes(item.testName)) throw new Error(`negative owner assertion missing: ${item.id}/${item.testName}`)
}
if (performance.semanticGate !== false || !Array.isArray(performance.measurements)) throw new Error('performance evidence must remain separate from semantic gates')
const forbidden = new Set(['permission', 'grant', 'allowlist', 'configurable-budget', 'controlled-filesystem', 'policy-revocation'])
const superseded = new Set(requirements.supersessions.flatMap(({ supersedes }) => supersedes))
for (const value of forbidden) if (!superseded.has(value)) throw new Error(`missing policy supersession: ${value}`)
if (mode === 'release') {
  const producingProof = Boolean(process.env.CORDIS_CONFORMANCE_RELEASE_PROOF)
  const proofTree = producingProof ? assertEvidenceTree(root) : undefined
  const ownerEvidence = []
  const record = (cases, paths) => {
    if (producingProof) ownerEvidence.push({ cases, paths })
  }
  const verified = p4Receipt && p4Receipt !== '-' ? await validateP4Receipt(root, resolve(root, p4Receipt)) : new Set()
  if (verified.size) record([...verified], [p4Receipt, join(dirname(p4Receipt), 'd7-load-plan.log')])
  if (r5Root) {
    const sourceTree = assertEvidenceTree(root)
    if (authorityDigests.get(expectedAuthorityPaths.at(-1)) !== '9de12e0228fd83b3f38156dadce9da66426f9526426a4611cded9cba7eb9f83f') {
      throw new Error('R5 committed authority digest drift')
    }
    const evidenceRoot = resolve(root, r5Root)
    for (const [file, digest] of [
      ['public-compatibility-matrix.json', exact.coordinates.sourceMatrixSha256],
      ['fixture-manifest.json', exact.coordinates.fixtureManifestSha256],
    ]) {
      if (await sha256(resolve(evidenceRoot, 'artifacts', file)) !== digest) {
        throw new Error(`R5 authority input digest drift: ${file}`)
      }
    }
    const { env } = await canonicalCompiler(root)
    for (const stage of ['source', 'exact']) {
      execFileSync('bash', ['crates/cordis-backend-v8/verify.sh', stage], {
        cwd: root, stdio: 'inherit', env: { ...env, R5_ROOT: evidenceRoot },
      })
    }
    assertEvidenceTree(root, sourceTree)
    const fresh = await read('target/cordis-backend-v8/verify/exact-conformance-matrix.json')
    const applicable = matrixRows.filter(({ applicability }) => applicability === 'applicable')
    const freshIds = fresh.rows.filter(({ profile }) => profile.included).map(({ id }) => id).sort()
    if (JSON.stringify(freshIds) !== JSON.stringify(applicable.map(({ sourceRowId }) => sourceRowId).sort())) {
      throw new Error('fresh R5 evidence does not match release applicability')
    }
    for (const row of applicable) verified.add(row.id)
    verified.add('requirement/D08/js')
    record([...applicable.map(row => row.id), 'requirement/D08/js'],
      ['exact-evidence-receipt.json', 'exact-conformance-matrix.json']
        .map(file => join('target/cordis-backend-v8/verify', file)))
  }
  if (suites.length) {
    for (const caseId of await verifyExactCases(root, semantic, suites, record)) verified.add(caseId)
  }
  if (flags.has('--verify-d14')) {
    for (const caseId of await runD14(undefined, record)) verified.add(caseId)
  }
  if (flags.has('--verify-p5')) {
    for (const caseId of await verifyP5Cases(root, semantic, record)) verified.add(caseId)
  }
  if (flags.has('--verify-d07')) {
    for (const caseId of await verifyD07Cases(root, semantic, record)) verified.add(caseId)
  }
  if (flags.has('--verify-d13')) {
    const receipt = execFileSync(process.execPath, ['scripts/verify-native-distribution.mjs'], {
      cwd: root, encoding: 'utf8', stdio: ['ignore', 'pipe', 'inherit'],
    }).trim()
    const id = await validateD13Receipt(root, receipt)
    verified.add(id)
    const directory = dirname(receipt)
    record([id], [receipt, join(directory, 'd13.log'), join(directory, 'facade'), ...d13LibraryArtifacts(directory)])
  }
  const blocking = matrix.cases.filter(({ id, mandatory, applicability }) => mandatory && applicability === 'applicable' && !verified.has(id))
  console.log(`Verified release evidence for ${verified.size} cases${verified.has('requirement/P4/native') ? ' including P4/native, P4/js, P4/wasm' : ''}`)
  if (blocking.length) throw new Error(`release blocked by ${blocking.length} mandatory cases: ${blocking.map(({ id }) => id).join(', ')}`)
  if (producingProof) {
    const rows = matrix.cases.map(({ id, profileId, platformId, applicability }) => {
      if (applicability !== 'out-of-profile' && !verified.has(id)) {
        throw new Error(`release proof lacks verified evidence: ${id}`)
      }
      return { id, profileId, platformId, status: applicability === 'out-of-profile' ? applicability : 'pass' }
    })
    const owners = await Promise.all(ownerEvidence.map(async ({ cases, paths }) => ({
      cases,
      files: await Promise.all(paths.map(async path => {
        const absolute = resolve(root, path)
        const ownerRoot = resolve(root, 'target') + sep
        const resolved = await realpath(absolute)
        if (!absolute.startsWith(ownerRoot) || !resolved.startsWith(ownerRoot)) {
          throw new Error('owner evidence must be under target')
        }
        return { path: relative(root, absolute), sha256: await sha256(resolved) }
      })),
    })))
    const covered = owners.flatMap(owner => owner.cases).sort()
    if (JSON.stringify(covered) !== JSON.stringify([...verified].sort())) {
      throw new Error('release proof owner evidence does not cover the verified rows')
    }
    await writeFile(resolve(root, process.env.CORDIS_CONFORMANCE_RELEASE_PROOF), JSON.stringify({
      schemaVersion: 2, sourceTree: assertEvidenceTree(root, proofTree), matrixSha256: authorityDigests.get(matrixPath), rows, owners,
    }, null, 2) + '\n', { flag: 'wx' })
  }
}
console.log(`validated ${matrix.cases.length} cases (${matrixRows.length} exact rows), mode=${mode}`)
