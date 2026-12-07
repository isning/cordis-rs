import { execFileSync } from 'node:child_process'
import { createHash } from 'node:crypto'
import { mkdir, mkdtemp, readFile, realpath, rename, writeFile } from 'node:fs/promises'
import { isAbsolute, join, normalize, relative, resolve } from 'node:path'
import { pathToFileURL } from 'node:url'
import { isDeepStrictEqual } from 'node:util'

const root = resolve(import.meta.dirname, '..')
const planPath = 'docs/production/dependency-plan.json'
const historicalPath = 'docs/production/t114-historical-gates.json'
const exactRoot = 'crates/cordis-js-exact-prototype'
const exactPath = `${exactRoot}/artifacts/exact-conformance-matrix.json`
const output = 'target/production/T114'
const reviewedProof = '54dbe483b163e74d9647410748777979c18d9ab93348a6ca357fb7204a61403d'
const gates = ['T054', 'T092', 'T101', 'T113']
const digest = data => createHash('sha256').update(data).digest('hex')
const json = data => JSON.parse(data)
const git = (cwd, ...args) => execFileSync('git', args, { cwd, encoding: 'utf8' }).trim()
const requireEvidence = (condition, message) => {
  if (!condition) throw new Error(message)
}

async function evidence(directory, path) {
  requireEvidence(typeof path === 'string' && !isAbsolute(path) && normalize(path) === path, 'expected relative evidence path')
  const base = await realpath(directory)
  const file = resolve(base, path)
  requireEvidence(file.startsWith(base + '/') && await realpath(file) === file, `evidence path escapes or uses a symlink: ${path}`)
  return readFile(file)
}

async function gateReceipt(directory, ticket, receiptPath) {
  const prefix = `target/production/${ticket.ticket}/`
  requireEvidence(receiptPath.startsWith(prefix), `receipt outside ${prefix}`)
  const bytes = await evidence(directory, receiptPath)
  const receipt = json(bytes)
  requireEvidence(receipt.schemaVersion === 1 && receipt.ticket === ticket.ticket && receipt.status === 'pass'
    && /^[a-f0-9]{40}$/.test(receipt.sourceRevision) && /^[a-f0-9]{40}$/.test(receipt.sourceTree),
  'invalid gate identity, status or source fingerprint')
  const expected = ticket.validationAssertions.map(({ id }) => id).sort()
  requireEvidence(isDeepStrictEqual(receipt.assertions?.map(({ id }) => id).sort(), expected),
    'gate assertion inventory mismatch')
  for (const assertion of receipt.assertions) {
    requireEvidence(assertion.status === 'pass' && assertion.ownerTest && assertion.logPath?.startsWith(prefix)
      && digest(await evidence(directory, assertion.logPath)) === assertion.logSha256,
    `invalid gate assertion: ${assertion.id}`)
  }
  return { receipt, receiptPath, sha256: digest(bytes) }
}

async function hardening(directory, gate, ticket) {
  const { receipt, receiptPath } = gate
  const run = receipt.assertions[0].logPath.replace(/\/prerequisites\.json$/, '')
  requireEvidence(/^target\/production\/T113\/run-[^/]+$/.test(run)
    && [`${run}/receipt.json`, 'target/production/T113/receipt.json'].includes(receiptPath)
    && isDeepStrictEqual(ticket.validationAssertions.map(({ id }) => receipt.assertions.find(a => a.id === id)?.logPath),
      ['prerequisites.json', 'stress.json', 'stage-report.md'].map(file => `${run}/${file}`)),
  'T113 must bind one exact runtime run')
  requireEvidence(digest(await evidence(directory, `${run}/receipt.json`)) === gate.sha256, 'T113 handoff differs from exact run')
  const { sourceTree, sourceRevision } = receipt
  requireEvidence(git(directory, 'rev-parse', 'HEAD') === sourceRevision
    && !git(directory, 'diff', '--cached', '--name-only', sourceTree)
    && !git(directory, 'diff-files', '--name-only', '--ignore-submodules=none')
    && !git(directory, 'ls-files', '--others', '--exclude-standard'), 'T113 runtime checkout differs from receipt')
  const prerequisites = json(await evidence(directory, `${run}/prerequisites.json`))
  const stress = json(await evidence(directory, `${run}/stress.json`))
  for (const record of [prerequisites, stress]) {
    requireEvidence(record.revision === sourceRevision && record.tree === sourceTree, 'T113 run fingerprint mismatch')
  }
  requireEvidence(isDeepStrictEqual(prerequisites.prerequisites.map(row => row.ticket), ticket.effectiveDependencies),
    'T113 prerequisite coverage mismatch')
  const toolchain = (await evidence(root, 'rust-toolchain.toml')).toString().match(/^channel\s*=\s*"([^"]+)"/m)?.[1]
  requireEvidence(toolchain && [`release: ${toolchain}`, 'host: x86_64-unknown-linux-gnu']
    .every(line => prerequisites.compiler.split('\n').includes(line)), 'T113 compiler or platform differs')
  const artifacts = []
  for (const child of prerequisites.prerequisites) {
    const path = `${run}/${child.ticket}-receipt.json`
    const bytes = await evidence(directory, path)
    const validation = await evidence(directory, `${run}/${child.ticket}-validation.log`)
    const execution = await evidence(directory, `${run}/${child.ticket}.log`)
    const ownerLogs = []
    const childReceipt = json(bytes)
    const logs = child.ticket === 'T111'
      ? [...childReceipt.owners, ...childReceipt.mutations].map(({ log, logSha256 }) => ({ logPath: log, logSha256 }))
      : childReceipt.assertions
    for (const assertion of logs ?? []) {
      const path = assertion.logPath
      requireEvidence(path?.startsWith(`target/production/${child.ticket}/`)
        && digest(await evidence(directory, path)) === assertion.logSha256,
      `T113 invalid owner log for ${child.ticket}`)
      ownerLogs.push({ path, sha256: assertion.logSha256 })
    }
    requireEvidence(digest(bytes) === child.receiptSha256 && json(bytes).ticket === child.ticket
      && json(bytes).status === 'pass' && json(bytes).sourceRevision === sourceRevision
      && validation.toString().includes(`validated ${child.ticket} receipt with `) && ownerLogs.length,
    `T113 invalid prerequisite ${child.ticket}`)
    artifacts.push({ path, sha256: child.receiptSha256, executionSha256: digest(execution), validationSha256: digest(validation), ownerLogs })
  }
  requireEvidence(stress.stress.length === 20, 'T113 expected 20 stress cycles')
  for (const [index, cycle] of stress.stress.entries()) {
    const path = `${run}/stress-${index + 1}.log`
    const log = await evidence(directory, path)
    const rows = [...log.toString().matchAll(/T097_RECEIPT=(\{.*\})$/gm)]
    requireEvidence(cycle.cycle === index + 1 && cycle.logPath === path && digest(log) === cycle.logSha256
      && /^test result: ok\. 3 passed; 0 failed; 0 ignored;/m.test(log.toString())
      && rows.length === 1 && digest(rows[0][1]) === cycle.outcomeSha256
      && cycle.outcomeSha256 === stress.stress[0].outcomeSha256, `T113 invalid stress cycle ${index + 1}`)
    const { terminal, loaderShutdowns, eventStore, forward, reverse } = json(rows[0][1])
    requireEvidence(terminal.fibers === 1 && terminal.services === 0 && terminal.v8Actor === 'closed'
      && ['v8Instances', 'v8Callbacks', 'v8Registrations', 'v8ForeignContexts', 'v8IsolateHandles', 'v8Threads'].every(key => terminal[key] === 0)
      && ['stores', 'instances', 'futures', 'streams', 'handles', 'resources', 'waterfallSuspensions'].every(key => terminal.wasm[key] === 0)
      && eventStore.terminalQuery === 'miss' && forward.staleOccurrence === 'portable:stale-occurrence'
      && reverse.staleOccurrence.kind === 'staleOccurrence'
      && loaderShutdowns.length === 13 && new Set(loaderShutdowns.map(row => row.occurrence)).size === 13
      && loaderShutdowns.every(row => row.claim === 'won' && row.finalState === 'disposed' && row.cleanupFailures === 0),
    `T113 nonconvergent terminal outcome in cycle ${index + 1}`)
  }
  return { artifacts, cycles: stress.stress, terminalOutcome: 'all-20-cycles-converged' }
}

async function releaseMatrix(inputs, proof, matrix, matrixSha256, exact, owners, semantic) {
  requireEvidence(proof.matrixSha256 === matrixSha256, 'reviewed #108 matrix fingerprint differs')
  const expectedRows = matrix.cases.map(({ id, profileId, platformId, applicability }) =>
    ({ id, profileId, platformId, status: applicability === 'out-of-profile' ? 'out-of-profile' : 'pass' }))
  requireEvidence(isDeepStrictEqual(proof.rows, expectedRows), 'reviewed #108 claim inventory differs')
  const byCase = new Map()
  for (const group of proof.owners) {
    for (const file of group.files) {
      requireEvidence(digest(await evidence(inputs.releaseRoot, file.path)) === file.sha256,
        `reviewed owner artifact drift: ${file.path}`)
    }
    for (const id of group.cases) {
      requireEvidence(!byCase.has(id) && group.files.length, `invalid owner coverage: ${id}`)
      byCase.set(id, group.files)
    }
  }
  const sourceArtifacts = new Map()
  function releaseSource(path) {
    if (!sourceArtifacts.has(path)) {
      const bytes = execFileSync('git', ['show', `${proof.sourceTree}:${path}`], { cwd: root })
      sourceArtifacts.set(path, { path, bytes, sha256: digest(bytes) })
    }
    return sourceArtifacts.get(path)
  }
  const fingerprint = ({ path, sha256 }) => ({ path, sha256 })
  const ownerFingerprints = new Map()
  const rows = []
  for (const [index, row] of matrix.cases.entries()) {
    const claim = expectedRows[index]
    const files = byCase.get(row.id)
    const source = exact.rows.find(item => item.id === row.sourceRowId)
    const owner = owners.owners.find(item => item.id === row.ownerId)
    requireEvidence(owner && (claim.status === 'pass') === Boolean(files), `invalid claim evidence: ${row.id}`)
    if (row.mandatory && row.evidenceKind === 'official-js') {
      requireEvidence(!Object.keys(row).some(key => /waiv|exclusion/i.test(key))
        && (claim.status !== 'pass' || (!source || (source.result.exact === true
          && source.officialFixtures.length && source.targetTests.length && ['pass-zero', 'not-applicable-type-only'].includes(source.terminalLedger.status)))),
      `mandatory exact claim cannot be waived: ${row.id}`)
    }
    if (!ownerFingerprints.has(owner.id)) {
      const paths = [owner.sourcePath, owner.verifierPath]
      ownerFingerprints.set(owner.id, paths.map(path => fingerprint(releaseSource(path))))
    }
    const ownerCase = semantic.cases.find(item => `requirement/${item.id}` === row.id)
    const ownerTest = ownerCase ? fingerprint(releaseSource(ownerCase.ownerPath)) : null
    let officialTrace = null
    if (source) {
      officialTrace = source.officialFixtures.map(fixture => {
        const artifact = releaseSource(`${exactRoot}/${fixture.path}`)
        requireEvidence(artifact.sha256 === fixture.sha256 && fixture.unchanged === true,
          `official fixture fingerprint differs: ${row.id}/${fixture.path}`)
        return fingerprint(artifact)
      })
    } else if (row.evidenceKind === 'official-js') {
      const ownerSource = releaseSource(ownerCase.ownerPath).bytes.toString()
      const oracles = new Set([...ownerSource.matchAll(/\.\.\/artifacts\/(official-[^"]+\.json)/g)].map(match => match[1]))
      officialTrace = ownerCase.ownerPath === exactPath
        ? [fingerprint(releaseSource(exactPath))]
        : [...oracles].map(path => fingerprint(releaseSource(`${exactRoot}/artifacts/${path}`)))
      requireEvidence(officialTrace.length, `official trace missing: ${row.id}`)
    }
    rows.push({ ...claim, requirementId: row.requirementId, owner, ownerInputs: ownerFingerprints.get(owner.id),
      ownerTest, evidenceKind: row.evidenceKind, officialTrace, expectedTrace: row.expectedTrace ?? source?.observables,
      targetTrace: files ?? [], targetTests: source?.targetTests ?? row.targetTestIds,
      terminalOutcome: row.terminalAssertion ?? null })
  }
  return { sha256: reviewedProof, sourceTree: proof.sourceTree, rows }
}

async function evaluate(inputs, stage) {
  stage('authority')
  execFileSync(process.execPath, ['scripts/validate-conformance.mjs', 'structure'], { cwd: root })
  const load = path => evidence(root, path)
  const proofBytes = await readFile(inputs.proof)
  requireEvidence(digest(proofBytes) === reviewedProof, 'reviewed #108 proof fingerprint differs')
  const proof = json(proofBytes)
  requireEvidence(proof.schemaVersion === 2 && /^[0-9a-f]{40}$/.test(proof.sourceTree),
    'invalid reviewed #108 proof identity')
  const planBytes = await load(planPath)
  const [matrixBytes, exactBytes, ownerBytes, profileBytes, platformBytes, semanticBytes] =
    ['conformance/matrix.json', exactPath, 'conformance/owner-tests.json',
      'conformance/profiles.json', 'conformance/platforms.json', 'conformance/semantic-cases.json']
      .map(path => execFileSync('git', ['show', `${proof.sourceTree}:${path}`], { cwd: root }))
  const plan = json(planBytes)
  const ticket = plan.tickets.find(row => row.ticket === 'T114')
  requireEvidence(isDeepStrictEqual(ticket.effectiveDependencies, gates), 'T114 ingress plan changed')
  stage('matrix-and-reviewed-proof')
  const matrix = json(matrixBytes)
  const release = await releaseMatrix(inputs, proof, matrix, digest(matrixBytes), json(exactBytes), json(ownerBytes), json(semanticBytes))
  const historicalBytes = await load(historicalPath)
  const historical = json(historicalBytes)
  requireEvidence(historical.schemaVersion === 1 && isDeepStrictEqual(Object.keys(historical.gates), gates.slice(0, -1)),
    'invalid historical ingress inventory')
  const ingress = {}
  for (const id of ticket.effectiveDependencies) {
    stage(id)
    const dependency = plan.tickets.find(row => row.ticket === id)
    if (id === 'T113') {
      const directory = inputs.runtimeRoot
      const gate = await gateReceipt(directory, dependency, 'target/production/T113/receipt.json')
      requireEvidence(digest(await evidence(directory, planPath)) === digest(planBytes)
        && digest(await evidence(directory, 'conformance/matrix.json')) === digest(matrixBytes),
      'T113 plan or claim matrix differs')
      ingress[id] = { ...gate, profileCoordinates: dependency.profileCoordinates,
        runtime: await hardening(directory, gate, dependency) }
      continue
    }
    const review = historical.gates[id]
    let historicalTree
    try {
      historicalTree = execFileSync('git', ['rev-parse', '--verify', `${review.sourceRevision}^{tree}`], {
        cwd: root, encoding: 'utf8', stdio: ['ignore', 'pipe', 'ignore'],
      }).trim()
    } catch (cause) {
      throw new Error(`${id} historical commit ${review.sourceRevision} is missing. Fetch the evidence ref in docs/production/t114-conformance-evidence.md.`, { cause })
    }
    requireEvidence(historicalTree === review.sourceTree
      && review.artifacts.length, `${id} historical source or artifact inventory differs`)
    const artifacts = review.artifacts.map(path => ({
      path, sha256: digest(execFileSync('git', ['show', `${review.sourceRevision}:${path}`], { cwd: root })),
    }))
    ingress[id] = { ...review, artifacts, profileCoordinates: dependency.profileCoordinates }
    if (id === 'T054') {
      const minimal = release.rows.filter(row => row.id.startsWith('R5/') && row.profileId === 'js-minimal-exact')
      requireEvidence(minimal.length && minimal.every(row => row.status === 'pass' && row.officialTrace?.length
        && row.targetTrace.length && row.targetTests.length)
        && minimal.every(row => row.targetTrace.some(file => file.sha256 === artifacts.find(file => file.path === exactPath)?.sha256)),
      'T054 minimal profile or reviewed exact matrix differs')
      ingress[id].cases = minimal.map(row => row.id)
    }
  }
  return {
    schemaVersion: 1, ticket: 'T114', terminalOutcome: 'verified',
    planSha256: digest(planBytes), historicalSha256: digest(historicalBytes), matrixSha256: digest(matrixBytes), authorityInputs: matrix.authorityInputs,
    profiles: json(profileBytes), platforms: json(platformBytes), release, ingress,
  }
}

export async function validateT114(receiptPath, receipt, ticket) {
  requireEvidence(relative(join(root, output), receiptPath) === 'receipt.json'
    && /^run-[^/]+\/matrix\.json$/.test(receipt.inventory), 'T114 paths differ from the plan')
  await evidence(root, relative(root, receiptPath))
  const staged = await evaluate(receipt.inputs, () => {})
  const inventory = await evidence(root, `${output}/${receipt.inventory}`)
  requireEvidence(isDeepStrictEqual(json(inventory), staged), 'T114 inventory cannot be reproduced')
  requireEvidence(receipt.sourceRevision === staged.ingress.T113.receipt.sourceRevision
    && receipt.sourceTree === staged.ingress.T113.receipt.sourceTree
    && isDeepStrictEqual(receipt.assertions, assertions(ticket, `${output}/${receipt.inventory}`, inventory)),
  'T114 assertion or revision fingerprint differs')
}

function assertions(ticket, path, bytes) {
  return ticket.validationAssertions.map(({ id, text }) => ({
    id, ownerTest: text, status: 'pass', logPath: path, logSha256: digest(bytes),
  }))
}

async function main() {
  const [proof, releaseRoot, runtimeRoot, ...extra] = process.argv.slice(2)
  if (!runtimeRoot || extra.length) {
    throw new Error('usage: node scripts/verify-t114.mjs REVIEWED_PROOF RELEASE_ROOT T113_RUNTIME_ROOT')
  }
  const inputs = { proof: resolve(proof), releaseRoot: resolve(releaseRoot), runtimeRoot: resolve(runtimeRoot) }
  await mkdir(join(root, output), { recursive: true })
  const run = await mkdtemp(join(root, output, 'run-'))
  let phase = 'authority'
  try {
    const result = await evaluate(inputs, stage => { phase = stage })
    phase = 'publish'
    const path = join(run, 'matrix.json')
    const bytes = JSON.stringify(result, null, 2) + '\n'
    await writeFile(path, bytes, { flag: 'wx' })
    const ticket = json(await evidence(root, planPath)).tickets.find(row => row.ticket === 'T114')
    const { sourceTree, sourceRevision } = result.ingress.T113.receipt
    const receipt = {
      schemaVersion: 1, ticket: 'T114', status: 'pass', sourceRevision, sourceTree, inputs,
      inventory: relative(join(root, output), path), assertions: assertions(ticket, relative(root, path), bytes),
    }
    const pending = join(run, 'receipt.json')
    await writeFile(pending, JSON.stringify(receipt, null, 2) + '\n', { flag: 'wx' })
    await rename(pending, join(root, output, 'receipt.json'))
    console.log(`T114 verified ${result.release.rows.length} rows: ${output}/receipt.json`)
  } catch (error) {
    const failurePath = join(run, 'failure.json')
    const failure = JSON.stringify({
      schemaVersion: 1, ticket: 'T114', status: 'fail', phase, terminalOutcome: 'verification-rejected', error: error.message,
    }, null, 2) + '\n'
    await writeFile(failurePath, failure, { flag: 'wx' })
    const pending = join(run, 'rejected-receipt.json')
    await writeFile(pending, failure, { flag: 'wx' })
    await rename(pending, join(root, output, 'receipt.json'))
    console.error(`T114 failed at ${phase}: ${error.message} (${relative(root, run)}/failure.json)`)
    process.exitCode = 1
  }
}

if (process.argv[1] && import.meta.url === pathToFileURL(resolve(process.argv[1])).href) await main()
