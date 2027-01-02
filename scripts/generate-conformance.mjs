import { createHash } from 'node:crypto'
import { readFile, writeFile } from 'node:fs/promises'
import { dirname, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

const root = resolve(dirname(fileURLToPath(import.meta.url)) ?? dirname(fileURLToPath(import.meta.url)), '..')
const exactPath = 'crates/cordis-backend-v8/artifacts/exact-conformance-matrix.json'
const inputPaths = [
  'conformance/requirements.json',
  'conformance/profiles.json',
  'conformance/platforms.json',
  'conformance/exclusions.json',
  'conformance/owner-tests.json',
  'conformance/negative-cases.json',
  'conformance/performance.json',
  'conformance/semantic-cases.json',
  exactPath,
]
const inputs = await Promise.all(inputPaths.map(path => readFile(resolve(root, path))))
const [requirements, profiles, platforms, exclusions, owners, , , semantic, exact] = inputs.map(bytes => JSON.parse(bytes))
const platformId = 'linux-x86_64-canonical'

const cases = exact.rows.map((row) => ({
  id: `R5/${row.id}`,
  requirementId: 'R5',
  profileId: row.profile.included ? 'js-minimal-exact' : row.profile.source === 'node' || row.profile.source === 'node-types' ? 'js-node' : 'js-web',
  platformId,
  applicability: row.profile.included ? 'applicable' : 'out-of-profile',
  ownerId: 'exact-js-r5',
  evidenceKind: 'official-js',
  sourceRowId: row.id,
  targetTestIds: row.targetTests.map(({ id }) => id),
  terminalAssertion: row.terminalLedger.status,
  status: row.result.status === 'exact-pass' ? 'pass' : row.result.status,
  mandatory: true,
}))

for (const item of semantic.cases) {
  const requirement = requirements.requirements.find(({ id }) => id === item.requirementId)
  const owner = owners.owners.find(({ id }) => id === item.ownerId)
  if (!requirement || !owner || !owner.requirementIds.includes(item.requirementId)) throw new Error(`semantic case has no requirement owner: ${item.id}`)
  cases.push({
    id: `requirement/${item.id}`,
    requirementId: item.requirementId,
    profileId: item.profileId,
    platformId,
    applicability: 'applicable',
    ownerId: item.ownerId,
    evidenceKind: item.evidenceKind,
    targetTestIds: [item.testName],
    expectedTrace: item.expectedTrace,
    terminalAssertion: item.terminalOutcome,
    status: item.status,
    mandatory: requirement.level === 'mandatory',
    ...(item.exclusionId ? { exclusionId: item.exclusionId } : {}),
  })
}

const matrix = {
  schemaVersion: 1,
  matrixVersion: '2026-11-18.1',
  authorityInputs: inputPaths.map((path, index) => ({
    id: path.replaceAll('/', ':'), path, sha256: createHash('sha256').update(inputs[index]).digest('hex'),
  })),
  profiles: profiles.profiles.map(({ id }) => id),
  platforms: platforms.platforms.map(({ id }) => id),
  requirements: requirements.requirements.map(({ id }) => id),
  cases,
  exclusions: exclusions.exclusions.map(({ id }) => id),
}

const output = `${JSON.stringify(matrix, null, 2)}\n`
const destination = resolve(root, 'conformance/matrix.json')
if (process.argv.includes('--check')) {
  if (await readFile(destination, 'utf8') !== output) throw new Error('conformance/matrix.json is stale')
} else {
  await writeFile(destination, output)
}
