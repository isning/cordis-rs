import { execFileSync } from 'node:child_process'
import { createHash } from 'node:crypto'
import { createReadStream } from 'node:fs'
import { copyFile, link, lstat, mkdir, open, mkdtemp, readFile, readdir, readlink, realpath, stat, writeFile } from 'node:fs/promises'
import { join, relative, resolve, sep } from 'node:path'
import { pathToFileURL } from 'node:url'
import { isDeepStrictEqual } from 'node:util'
import { assertEvidenceTree } from './conformance-authority.mjs'

const historicalRevision = '2a5b24400d073cf65e801f237fe64ed69ce3aa45'
const platformId = 'linux-x86_64-canonical'
const target = 'x86_64-unknown-linux-gnu'
const output = 'target/production/T115'
const root = resolve(import.meta.dirname, '..')
const workspace = execFileSync('git', ['rev-parse', '--show-toplevel'], { cwd: root, encoding: 'utf8' }).trim()
const claims = ['js-dsh-web-t059', 'js-minimal-exact', 'native-rust']
const pin = {
  't114.json': 'e24e1e44e17005d35b2150e8ecadb7316b1f55755e432c679a41637a7ba68d42',
  't114-matrix.json': '0783414af272416089e536a9fe87966c512d1ce0e6a3d62212817a2ecb4d7c0b',
  'd14-reviewed.json': '3486347e84b54f3c390ffdd2d3d11a4668378162c55c0f0fa927b9a6999a12a7',
  'd14-reviewed-artifacts.json': '0ace2d5d666b17a420207fe2ad34cf5c360c931a45a82701838e5ac2b083a08d',
  'd14-reviewed-packages.json': 'c00f0e0fa3cc1e511b1b4028bc1306f4df9a44126c35e982e25fee0198ecbd1e',
}
const scopes = {
  host: 'Approved same-tree T119 locked offline Host pair, with fresh target and intermediate directories at fixed paths',
  cache: 'Locked offline all-target workspace check with dsh-host, including Wasmtime',
  native: 'Rust and Cargo 1.97.0, native release crates plus package and experimental foreign executor',
  prototype: 'Rust and Cargo 1.97.0, all-target workspace check with dsh-host',
  package: 'Two fresh canonical Cargo package and verification runs for core, timer, loader and facade',
}
const gaps = [
  'Only native Linux x86_64 GNU on NixOS was exercised. macOS, Windows, other Linux environments, and other architectures have no release claim here.',
  'The Host byte comparison holds at the recorded fixed source, cache and build paths. Cross-path and cross-toolchain reproducibility are unverified.',
  'Host bytes cover the executable. DSH Web distribution, plugins, launcher, runtime export and deployment smoke have separate release acceptance.',
  'The D14 check inventories cover workspace Cargo products. Dependency-cache byte reproducibility is unverified. The package comparison covers the four published crate archives.',
  'Rust 1.97.0 is the compile floor for both scopes. Runtime behavior and diagnostic snapshots at those floors are unverified.',
  'Standalone Node/Web, QuickJS and trusted Wasm have no platform claims in conformance/profiles.json.',
]
const dependencies = { T114: pin['t114.json'] }
const requireEvidence = (condition, message) => { if (!condition) throw new Error(message) }
const json = async path => JSON.parse(await readFile(path, 'utf8'))
const digestBytes = bytes => createHash('sha256').update(bytes).digest('hex')
async function sha(path) {
  const hash = createHash('sha256')
  for await (const block of createReadStream(path)) hash.update(block)
  return hash.digest('hex')
}
const git = (...args) => execFileSync('git', args, { cwd: root, encoding: 'utf8' }).trim()
const published = ['cordis-core', 'cordis-timer', 'cordis-loader', 'cordis-rs']
const hostName = 'cordis-rs-dsh-host'
const hostFeature = 'cordis-js-exact-prototype/dsh-host'
const cachePhases = ['cold-1', 'cold-2', 'warm']
const packagePhases = ['crate-package-1', 'crate-package-2']

function candidate(revision) {
  requireEvidence(/^[a-f0-9]{40}$/.test(revision) && git('rev-parse', 'HEAD') === revision,
    'T115 requires the exact checked-out candidate commit')
  const tree = git('rev-parse', 'HEAD^{tree}')
  assertEvidenceTree(root, tree)
  return { revision, tree }
}

export async function verifySource(source, tree) {
  const entries = new Map(execFileSync('git', ['ls-tree', '-rtz', tree], {
    cwd: root, encoding: 'utf8', maxBuffer: 16 * 1024 * 1024,
  }).split('\0').filter(Boolean).map(entry => {
    const tab = entry.indexOf('\t')
    return [entry.slice(tab + 1), entry.slice(0, tab).split(' ')]
  }))
  requireEvidence(await realpath(source) === source, 'redirected source directory')
  async function visit(directory) {
    for (const name of await readdir(directory)) {
      const path = join(directory, name)
      const file = relative(source, path)
      const entry = entries.get(file)
      requireEvidence(entry, `unexpected source entry: ${file}`)
      entries.delete(file)
      const [mode, kind, object] = entry
      const info = await lstat(path)
      if (kind === 'tree') {
        requireEvidence(info.isDirectory(), `source directory differs: ${file}`)
        await visit(path)
      } else {
        const symlink = mode === '120000'
        requireEvidence(kind === 'blob' && (symlink ? info.isSymbolicLink()
          : info.isFile() && Boolean(info.mode & 0o100) === (mode === '100755')),
        `source mode differs: ${file}`)
        const bytes = symlink ? await readlink(path, { encoding: 'buffer' }) : await readFile(path)
        const digest = createHash('sha1').update(`blob ${bytes.length}\0`).update(bytes).digest('hex')
        requireEvidence(digest === object, `source bytes differ: ${file}`)
      }
    }
  }
  await visit(source)
  requireEvidence(entries.size === 0, `missing source entry: ${entries.keys().next().value}`)
}

function command(run, phase, jobs) {
  requireEvidence(typeof jobs === 'string' && /^[1-9][0-9]*$/.test(jobs), 'invalid Cargo job count')
  const cargo = ['cargo', 'check', '--locked', '--offline']
  let argv, slot
  if (cachePhases.includes(phase)) {
    slot = 'check'
    argv = [...cargo, '--workspace', '--all-targets', '--features', hostFeature,
      '-j', jobs, '--message-format=json-render-diagnostics']
  } else if (packagePhases.includes(phase)) {
    slot = 'package'
    argv = ['bash', '-x', 'ci/package-release-crates.sh']
  } else {
    const floors = {
      'msrv-native': [...[...published, 'cordis-package', 'cordis-executor'].flatMap(crate => ['-p', crate]),
        '--features', 'cordis-executor/experimental-foreign'],
      'msrv-workspace': ['--workspace', '--features', hostFeature],
    }
    requireEvidence(Object.hasOwn(floors, phase), 'unknown replay phase')
    slot = phase
    argv = [...cargo, '--all-targets', '-j', jobs, ...floors[phase]]
  }
  return { phase, jobs, argv, cwd: join(run, 'source'),
    targetDirectory: join(run, slot + '-target'), intermediateDirectory: join(run, slot + '-build') }
}

export function verifyPackageLog(log, versions) {
  const lines = log.split('\n')
  const invocations = lines.map((line, index) => ({ line, index }))
    .filter(({ line }) => /^\+ cargo /.test(line))
  requireEvidence(invocations.length === published.length, 'package command count differs')
  for (const [index, crate] of published.entries()) {
    const trace = invocations[index]
    const patch = index === 0 ? '' : ` --config 'patch.crates-io.cordis-core.path="crates/cordis-core"'`
    requireEvidence(trace.line === `+ cargo package --locked -p ${crate}${patch}`, `package command differs: ${crate}`)
    const segment = lines.slice(trace.index + 1, invocations[index + 1]?.index)
    const verify = segment.findIndex(line => line.trimStart().startsWith(`Verifying ${crate} v${versions[crate]} (`))
    requireEvidence(verify >= 0 && segment.slice(verify + 1).some(line => /Finished `[^\n]+` profile/.test(line)),
      `missing package verification completion: ${crate}`)
  }
}

function lockedVersion(lock, crate) {
  const version = lock.split('[[package]]').find(block => block.includes(`\nname = "${crate}"\n`))
    ?.match(/^version = "([^"]+)"$/m)?.[1]
  requireEvidence(version, `missing locked version: ${crate}`)
  return version
}

export function verifyHostCommand(build, source, host) {
  const argv = build.command
  const config = argv?.[2]
  const expectedPaths = ['deno_core-0.413.0', 'deno_runtime-0.268.0']
    .map(crate => join(host, 'deno-sources', crate))
  requireEvidence(isDeepStrictEqual(build.source, source)
    && resolve(build.sourceDirectory) === build.sourceDirectory
    && build.intermediateDirectory === join(host, 'intermediate-slot')
    && config?.startsWith('paths=')
    && isDeepStrictEqual(JSON.parse(config.slice(6)), expectedPaths)
    && typeof argv[12] === 'string' && /^[1-9][0-9]*$/.test(argv[12])
    && isDeepStrictEqual(argv, ['cargo', '--config', config, 'build', '--locked', '--offline',
      '--release', '--target-dir', join(host, 'build-slot'), '--target', target, '-j', argv[12],
      '-p', 'cordis-js-exact-prototype', '--features', 'dsh-host', '--bin', hostName]),
  'T119 Host command or source differs')
}

async function verifyHostPair(host, tree, revision, record) {
  const path = join(host, 'result.json')
  const approved = process.env.CORDIS_T119_APPROVED_RESULT_SHA256
  requireEvidence(/^[a-f0-9]{64}$/.test(approved ?? '') && await record('host-result', path) === approved,
    'T119 Host result differs from the approved digest')
  const resultBytes = await readFile(path)
  requireEvidence(digestBytes(resultBytes) === approved, 'T119 Host result changed before parsing')
  const result = JSON.parse(resultBytes)
  const lockPath = join(root, 'Cargo.lock')
  requireEvidence(result.schemaVersion === 1 && result.ticket === 'T119' && result.status === 'pass'
    && result.phase === 'complete-release-artifacts' && result.source.buildTree === tree
    && result.source.revision === revision
    && result.source.cargoLockSha256 === await sha(lockPath)
    && ['artifacts', 'buildAttempts', 'hostSha256', 'artifactManifestSha256'].every(key => result[key]?.length === 2),
  'T119 Host pair identity differs from candidate')
  requireEvidence(result.artifactManifestSha256[0] === result.artifactManifestSha256[1],
    'T119 Host pair manifests differ')
  const lock = await readFile(lockPath, 'utf8')
  const outputs = []
  for (const number of [1, 2]) {
    const phase = `host-${number}`
    const artifact = result.artifacts[number - 1]
    const attempt = result.buildAttempts[number - 1]
    const logName = `build-${number}.log`
    const log = join(host, logName)
    requireEvidence(attempt.exitCode === 0 && attempt.targetDirectory === 'build-slot' && attempt.log === logName
      && attempt.logSha256 === artifact.buildLogSha256 && await record(phase + '-log', log) === attempt.logSha256
      && /Finished `release` profile/.test(await readFile(log, 'utf8')), `${phase}: T119 build attempt differs`)
    requireEvidence(artifact.directory === `artifact-${number}`, `${phase}: T119 artifact directory differs`)
    const directory = join(host, artifact.directory)
    const manifestPath = join(directory, 'manifest.json')
    requireEvidence(await record(phase + '-manifest', manifestPath) === artifact.manifestSha256
      && artifact.manifestSha256 === result.artifactManifestSha256[number - 1],
    `${phase}: T119 manifest differs`)
    const manifestBytes = await readFile(manifestPath)
    requireEvidence(digestBytes(manifestBytes) === artifact.manifestSha256,
      `${phase}: T119 manifest changed before parsing`)
    const { build } = JSON.parse(manifestBytes)
    verifyHostCommand(build, result.source, host)
    requireEvidence(build.rustc.split('\n').includes('release: 1.98.1')
      && build.rustc.split('\n').includes('commit-hash: 48a229ceaefd4985c50990b14116b6d856af0985')
      && build.rustc.split('\n').includes(`host: ${target}`) && /^cargo 1\.98\.1(?: |$)/.test(build.cargo)
      && build.v8ArchiveSha256 === '8c65c63246328268277bbc87e2a32128dd07f54c6e5438ac68e5b44e0b855a75',
    `${phase}: T119 canonical toolchain or V8 input differs`)
    for (const [crate, version, file] of [
      ['deno_core', '0.413.0', 'extensions.rs'], ['deno_runtime', '0.268.0', 'shared.rs'],
    ]) {
      const name = `${crate}-${version}`
      const input = build.embeddedDenoExtensions?.[name]
      const block = lock.split('[[package]]').find(entry =>
        entry.includes(`\nname = "${crate}"\nversion = "${version}"\n`))
      const checksum = block?.match(/^checksum = "([a-f0-9]{64})"$/m)?.[1]
      requireEvidence(checksum && input?.archiveSha256 === checksum && input.modifiedFile === file
        && await record(`${phase}-${name}`, join(host, 'deno-sources', name, file)) === input.modifiedSha256,
      `${phase}: T119 embedded extension input differs: ${name}`)
    }
    const raw = join(host, `build-${number}`, target, 'release', hostName)
    const digest = await record(phase, raw)
    requireEvidence(digest === result.hostSha256[number - 1]
      && await record(phase + '-staged', join(directory, hostName)) === digest,
    `${phase}: raw and staged T119 Host bytes differ`)
    const handle = await open(raw)
    const header = Buffer.alloc(20)
    try {
      await handle.read(header, 0, header.length, 0)
    } finally {
      await handle.close()
    }
    requireEvidence(header.subarray(0, 6).equals(Buffer.from([127, 69, 76, 70, 2, 1]))
      && header.readUInt16LE(18) === 62, `${phase}: expected Linux x86_64 ELF`)
    outputs.push(await stat(raw))
  }
  const [first, second] = outputs
  requireEvidence(first.dev !== second.dev || first.ino !== second.ino, 'T119 Host builds use the same output file')
  requireEvidence(result.hostSha256[0] === result.hostSha256[1], 'T119 Host release bytes differ')
}

async function phaseFiles(run, phase) {
  const files = [phase + '.command.json', phase + '.log', phase + '.status']
  if (cachePhases.includes(phase)) files.push(phase + '.jsonl')
  if (phase.startsWith('msrv-')) files.push(phase + '.toolchain.log')
  return Object.fromEntries(await Promise.all(files.map(async file => [file, await sha(join(run, file))])))
}

async function successful(directory, phase) {
  const code = (await readFile(join(directory, phase + '.status'), 'utf8')).trim()
  requireEvidence(code === '0', `${phase}: exit ${code}; see ${join(directory, phase + '.log')}`)
  requireEvidence(/Finished `[^\n]+` profile/.test(await readFile(join(directory, phase + '.log'), 'utf8')),
    `${phase}: missing Cargo completion`)
}

function assertions(ticket, logPath, logSha256) {
  return ticket.validationAssertions.map(({ id, text }) => ({
    id, ownerTest: text, status: 'pass', logPath, logSha256,
  }))
}

async function prerequisite(dir, ticket) {
  requireEvidence(isDeepStrictEqual(ticket.effectiveDependencies, ['T114']), 'T115 prerequisite changed')
  const pinned = {}
  for (const [file, digest] of Object.entries(pin)) {
    const bytes = await readFile(join(dir, file))
    requireEvidence(digestBytes(bytes) === digest, `reviewed input digest differs: ${file}`)
    pinned[file] = bytes
  }
  const receipt = JSON.parse(pinned['t114.json'])
  const matrix = JSON.parse(pinned['t114-matrix.json'])
  const prior = JSON.parse(pinned['d14-reviewed.json'])
  const priorArtifacts = JSON.parse(pinned['d14-reviewed-artifacts.json'])
  requireEvidence(receipt.ticket === 'T114' && receipt.status === 'pass' && receipt.sourceRevision === historicalRevision
    && matrix.terminalOutcome === 'verified' && matrix.release.sourceTree === prior.tree && prior.status === 'pass',
  'reviewed T114 or D14 identity differs')
  const historicalMatrix = execFileSync('git', ['show', `${matrix.release.sourceTree}:conformance/matrix.json`], { cwd: root })
  requireEvidence(createHash('sha256').update(historicalMatrix).digest('hex') === matrix.matrixSha256,
    'reviewed historical conformance matrix differs')
  requireEvidence(await sha(join(root, 'docs/production/dependency-plan.json')) === matrix.planSha256,
    'dependency plan authority drift')
  const { platforms } = await json(join(root, 'conformance/platforms.json'))
  const { profiles } = await json(join(root, 'conformance/profiles.json'))
  requireEvidence(isDeepStrictEqual(platforms.map(row => row.id), [platformId])
    && platforms[0].targetTriple === target
    && platforms[0].msrv === 'D14 native and prototype compile floor 1.97.0'
    && isDeepStrictEqual(platforms.map(({ msrv, ...platform }) => platform),
      matrix.platforms.platforms.map(({ msrv, ...platform }) => platform))
    && isDeepStrictEqual({ schemaVersion: 1, profiles }, matrix.profiles)
    && isDeepStrictEqual(profiles.filter(row => row.claimedPlatformIds.includes(platformId)).map(row => row.id).sort(), claims),
  'claimed platform/profile inventory differs')
  const { cases } = await json(join(root, 'conformance/matrix.json'))
  const rows = new Map(matrix.release.rows.map(row => [row.id, row]))
  for (const row of cases.filter(row => row.mandatory && row.evidenceKind === 'official-js')) {
    const reviewed = rows.get(row.id)
    const expected = row.applicability === 'out-of-profile' ? 'out-of-profile' : 'pass'
    requireEvidence(reviewed?.status === expected && !Object.keys(row).some(key => /waiv|exclusion/i.test(key))
      && (expected === 'out-of-profile' || (reviewed.officialTrace?.length && reviewed.targetTests?.length)),
    `mandatory exact evidence differs: ${row.id}`)
  }
  return {
    ticket: 'T114', receiptSha256: pin['t114.json'], matrixSha256: pin['t114-matrix.json'],
    releaseTree: prior.tree, reviewedD14: {
      sourceTree: prior.tree, coldBytesEqual: isDeepStrictEqual(priorArtifacts.first, priorArtifacts.second),
      warmBytesEqual: isDeepStrictEqual(priorArtifacts.second, priorArtifacts.warm),
      archiveInventorySha256: pin['d14-reviewed-packages.json'],
    },
  }
}

async function inventory(source, run, phase) {
  const records = (await readFile(join(run, `${phase}.jsonl`), 'utf8')).trim().split('\n').map(JSON.parse)
  requireEvidence(records.at(-1)?.reason === 'build-finished' && records.at(-1).success === true,
    `${phase}: Cargo did not report successful completion`)
  const artifacts = records.filter(row => row.reason === 'compiler-artifact'
    && row.manifest_path.startsWith(source + sep))
  requireEvidence(artifacts.length && artifacts.every(row => row.fresh === (phase === 'warm')),
    `${phase}: workspace freshness differs`)
  const hashes = {}
  for (const file of new Set(artifacts.flatMap(row => row.filenames))) {
    const slot = ['build', 'target'].find(name => file.startsWith(join(run, 'check-' + name) + sep))
    requireEvidence(slot && resolve(file) === file, `${phase}: artifact outside the fresh output directories`)
    const name = relative(join(run, 'check-' + slot), file)
    const preserved = join(run, phase === 'cold-1' ? 'cold-1-' + slot : 'check-' + slot, name)
    requireEvidence(await realpath(preserved) === preserved && (await stat(preserved)).isFile(),
      `${phase}: redirected or non-file artifact: ${name}`)
    hashes[`${slot}/${name}`] = await sha(preserved)
  }
  requireEvidence(Object.keys(hashes).some(path => path.endsWith('.rmeta')), `${phase}: no workspace metadata`)
  return { units: artifacts.length, files: hashes }
}

async function evaluate(dir, ticket, stage, { revision, tree }) {
  stage('T114')
  const dependency = await prerequisite(dir, ticket)
  stage('build-source')
  const indexed = await json(join(dir, 'runs.json'))
  const { host, check, msrv, packaging } = indexed
  requireEvidence(isDeepStrictEqual(Object.keys(indexed).sort(), ['check', 'host', 'msrv', 'packaging']),
    'build run inventory differs')
  const artifacts = {}
  const record = async (name, path) => {
    const resolved = await realpath(path)
    requireEvidence(resolved === path && (await stat(path)).isFile(), `invalid evidence file: ${path}`)
    artifacts[name] = { path: relative(root, path), sha256: await sha(path) }
    return artifacts[name].sha256
  }
  for (const [lane, run] of Object.entries(indexed)) {
    requireEvidence(resolve(run) === run && run.startsWith(join(workspace, 'target') + sep)
      && await realpath(run) === run, 'build run path differs')
    if (lane === 'host') continue
    for (const [file, expected] of Object.entries({ tree, revision })) {
      requireEvidence(await readFile(join(run, file), 'utf8') === expected + '\n', 'build run source binding differs')
      await record(`${lane}-${file}`, join(run, file))
    }
  }
  for (const run of new Set([check, msrv, packaging])) await verifySource(join(run, 'source'), tree)
  const phaseEvidence = async (run, phase) => {
    const path = join(run, phase + '.command.json')
    const actual = await json(path)
    requireEvidence(isDeepStrictEqual(actual, command(run, phase, actual.jobs)), `${phase}: command differs`)
    await record(phase + '-command', path)
    await successful(run, phase)
    const seal = join(run, phase + '.files.json')
    requireEvidence(isDeepStrictEqual(await json(seal), await phaseFiles(run, phase)), `${phase}: phase evidence differs`)
    await record(phase + '-files', seal)
    await record(phase + '-status', join(run, phase + '.status'))
  }
  stage('canonical-toolchain')
  for (const [lane, run] of Object.entries(indexed)) {
    if (lane === 'host') continue
    for (const tool of ['cargo', 'rustc']) {
      const file = join(run, `${tool}-1.98.1.txt`)
      const version = (await readFile(file, 'utf8')).split('\n')
      requireEvidence(version.includes('release: 1.98.1') && version.includes(`host: ${target}`)
        && (tool !== 'rustc' || version.includes('commit-hash: 48a229ceaefd4985c50990b14116b6d856af0985')),
      `${lane}: canonical toolchain differs`)
      await record(`${lane}-${tool}`, file)
    }
    for (const file of ['cc.txt', 'platform.txt', 'v8.txt']) await record(`${lane}-${file}`, join(run, file))
    requireEvidence((await readFile(join(run, 'platform.txt'), 'utf8')).trim() === 'Linux x86_64'
      && (await readFile(join(run, 'v8.txt'), 'utf8')).startsWith(
        'f48762ca10d1f1fc605a441c5ae430ec8ce1e9e80f14d78fbc42cb878c30b476 '),
    `${lane}: platform or approved V8 input differs`)
  }
  stage('host-release-pair')
  await verifyHostPair(host, tree, revision, record)
  stage('d14-build-cache')
  const inventories = {}
  for (const phase of cachePhases) {
    await phaseEvidence(check, phase)
    await record(`${phase}-log`, join(check, phase + '.log'))
    await record(`${phase}-messages`, join(check, phase + '.jsonl'))
    const snapshot = join(check, phase + '.inventory.json')
    await record(phase + '-inventory', snapshot)
    inventories[phase] = await json(snapshot)
    requireEvidence(isDeepStrictEqual(inventories[phase], await inventory(join(check, 'source'), check, phase)),
      `${phase}: preserved artifact inventory differs`)
  }
  requireEvidence(isDeepStrictEqual(inventories['cold-2'], inventories.warm), 'warm Cargo check artifacts differ')
  stage('msrv')
  for (const [phase, version] of [['msrv-native', '1.97.0'], ['msrv-workspace', '1.97.0']]) {
    stage(phase)
    await phaseEvidence(msrv, phase)
    await record(phase, join(msrv, phase + '.log'))
    for (const tool of ['cargo', 'rustc']) {
      const file = join(msrv, `${tool}-${version}.txt`)
      const lines = (await readFile(file, 'utf8')).split('\n')
      requireEvidence(lines.includes(`release: ${version}`) && lines.includes(`host: ${target}`),
        `${phase}: toolchain identity differs`)
      if (phase === 'msrv-native') await record(`${tool}-${version}`, file)
    }
  }
  stage('crate-package')
  const lock = await readFile(join(root, 'Cargo.lock'), 'utf8')
  const versions = Object.fromEntries(published.map(crate => [crate, lockedVersion(lock, crate)]))
  for (const phase of packagePhases) {
    await phaseEvidence(packaging, phase)
    await record(phase, join(packaging, phase + '.log'))
    verifyPackageLog(await readFile(join(packaging, phase + '.log'), 'utf8'), versions)
  }
  for (const [crate, version] of Object.entries(versions)) {
    const first = await record(crate + '-1', join(packaging, 'crate-package-1-target/package', `${crate}-${version}.crate`))
    const second = await record(crate + '-2', join(packaging, 'crate-package-2-target/package', `${crate}-${version}.crate`))
    requireEvidence(first === second, `${crate}: Cargo package bytes differ`)
  }
  return {
    schemaVersion: 1, ticket: 'T115', sourceTree: tree, sourceRevision: revision, terminalOutcome: 'verified',
    platformId, target, claims, scopes, dependency, gaps,
    buildRuns: Object.fromEntries(Object.entries(indexed).map(([name, path]) => [name, relative(root, path)])),
    cache: {
      coldBytesEqual: isDeepStrictEqual(inventories['cold-1'], inventories['cold-2']),
      warmBytesEqual: true, inventories,
    },
    hostSha256: artifacts['host-1'].sha256, artifacts,
  }
}

export async function validateT115(receiptPath, receipt, ticket) {
  const identity = candidate(receipt.sourceRevision)
  requireEvidence(receiptPath === join(root, output, 'receipt.json') && await realpath(receiptPath) === receiptPath
    && receipt.sourceTree === identity.tree
    && isDeepStrictEqual(receipt.dependencies, dependencies)
    && /^run-[a-zA-Z0-9]+\/matrix\.json$/.test(receipt.inventory), 'T115 receipt identity differs')
  const path = join(root, output, receipt.inventory)
  requireEvidence(await realpath(path) === path, 'T115 inventory path differs')
  const bytes = await readFile(path)
  requireEvidence(isDeepStrictEqual(JSON.parse(bytes), await evaluate(resolve(path, '..'), ticket, () => {}, identity)),
    'T115 evidence differs from the receipt')
  requireEvidence(isDeepStrictEqual(receipt.assertions, assertions(ticket, relative(root, path), digestBytes(bytes))),
    'T115 assertion evidence differs')
  requireEvidence(isDeepStrictEqual(candidate(identity.revision), identity),
    'T115 candidate identity changed during validation')
}

async function main() {
  const [revision, reviewedT114, reviewedD14, host, check, msrv, packaging, ...extra] = process.argv.slice(2)
  requireEvidence(packaging && !extra.length,
    'usage: node scripts/verify-t115.mjs CANDIDATE_REV T114_DIR REVIEWED_D14_DIR T119_RUN CHECK_RUN MSRV_RUN PACKAGE_RUN')
  const directory = join(root, output)
  await mkdir(directory, { recursive: true })
  const run = await mkdtemp(join(directory, 'run-'))
  let phase = 'ingress'
  try {
    phase = 'candidate'
    const identity = candidate(revision)
    const { tree } = identity
    phase = 'ingress'
    const prior = await json(join(reviewedT114, 'receipt.json'))
    requireEvidence(/^run-[a-zA-Z0-9]+\/matrix\.json$/.test(prior.inventory), 'invalid T114 matrix path')
    for (const [input, output] of [
      [join(reviewedT114, 'receipt.json'), 't114.json'],
      [join(reviewedT114, prior.inventory), 't114-matrix.json'],
      ...[['result.json', 'd14-reviewed.json'], ['artifact-sha256.json', 'd14-reviewed-artifacts.json'],
        ['package-sha256.json', 'd14-reviewed-packages.json']].map(([file, name]) => [join(reviewedD14, file), name]),
    ]) await copyFile(input, join(run, output))
    await writeFile(join(run, 'runs.json'), JSON.stringify(Object.fromEntries(Object.entries({ host, check, msrv, packaging })
      .map(([name, path]) => [name, resolve(path)]))))
    const { tickets } = await json(join(root, 'docs/production/dependency-plan.json'))
    const ticket = tickets.find(row => row.ticket === 'T115')
    const evidence = await evaluate(run, ticket, name => { phase = name }, identity)
    phase = 'publish'
    requireEvidence(isDeepStrictEqual(candidate(revision), identity),
      'T115 candidate identity changed during verification')
    const path = join(run, 'matrix.json')
    await writeFile(path, JSON.stringify(evidence, null, 2) + '\n')
    const receipt = {
      schemaVersion: 1, ticket: 'T115', status: 'pass', sourceRevision: revision, sourceTree: tree,
      dependencies, inventory: relative(directory, path), assertions: assertions(ticket, relative(root, path), await sha(path)),
    }
    await writeFile(join(run, 'receipt.json'), JSON.stringify(receipt, null, 2) + '\n')
    await link(join(run, 'receipt.json'), join(directory, 'receipt.json'))
  } catch (error) {
    const failure = { schemaVersion: 1, ticket: 'T115', status: 'fail', phase,
      terminalOutcome: 'verification-rejected', error: error.message }
    await writeFile(join(run, 'failure.json'), JSON.stringify(failure, null, 2) + '\n')
    console.error(`T115 failed at ${phase}: ${error.message} (${relative(root, run)}/failure.json)`)
    process.exitCode = 1
  }
}

if (process.argv[1] && import.meta.url === pathToFileURL(resolve(process.argv[1])).href) {
  if (process.argv[2] === 'candidate') {
    console.log(candidate(process.argv[3]).tree)
  } else if (process.argv[2] === 'source') {
    await verifySource(process.argv[3], process.argv[4])
  } else if (process.argv[2] === 'command') {
    const [, , , run, phase, jobs, ...argv] = process.argv
    const expected = command(run, phase, jobs)
    requireEvidence(isDeepStrictEqual(argv, expected.argv) && process.cwd() === expected.cwd
      && process.env.CARGO_TARGET_DIR === expected.targetDirectory
      && process.env.CARGO_BUILD_BUILD_DIR === expected.intermediateDirectory
      && (!packagePhases.includes(phase) || process.env.CARGO_BUILD_JOBS === jobs),
    `${phase}: replay command or paths differ`)
    await writeFile(join(run, phase + '.command.json'), JSON.stringify(expected) + '\n', { flag: 'wx' })
  } else if (process.argv[2] === 'seal') {
    const [, , , run, phase] = process.argv
    requireEvidence([...cachePhases, ...packagePhases, 'msrv-native', 'msrv-workspace'].includes(phase), 'unknown replay phase')
    const files = await phaseFiles(run, phase)
    await writeFile(join(run, phase + '.files.json'), JSON.stringify(files) + '\n', { flag: 'wx' })
  } else if (process.argv[2] === 'inventory') {
    const [, , , directory, phase] = process.argv
    requireEvidence(['cold-1', 'cold-2', 'warm'].includes(phase), 'invalid cache phase')
    const run = resolve(directory)
    const snapshot = await inventory(join(run, 'source'), run, phase)
    await writeFile(join(run, phase + '.inventory.json'), JSON.stringify(snapshot, null, 2) + '\n', { flag: 'wx' })
  } else await main()
}
