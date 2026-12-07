import assert from 'node:assert/strict'
import { execFileSync } from 'node:child_process'
import { createHash } from 'node:crypto'
import { copyFileSync, createReadStream, linkSync, mkdirSync, mkdtempSync, openSync, closeSync,
  readFileSync, realpathSync, writeFileSync } from 'node:fs'
import { dirname, relative, resolve } from 'node:path'
import { pathToFileURL } from 'node:url'
import { assertEvidenceTree } from './conformance-authority.mjs'
import { checkT117Evidence, documentBytes, phase, releaseModel, sha256, t117V8ArchiveSha256 } from './t118-release.mjs'

const target = 'x86_64-unknown-linux-gnu'
const hostName = 'cordis-rs-dsh-host'
const inventory = 'docs/research/cordis-rs/dsh-web-inventory.json'
const run = (root, program, args, options) =>
  execFileSync(program, args, { cwd: root, encoding: 'utf8', ...options })?.trim()
const git = (root, ...args) => run(root, 'git', args, { env: { ...process.env, GIT_OPTIONAL_LOCKS: '0' } })
const json = path => JSON.parse(readFileSync(path, 'utf8'))
const receiptOutput = ticket => ticket.outputs.find(({ kind }) => kind === 'validation-receipt').path

export function validateT117(root, receiptPath, receipt, ticket) {
  assert.equal(receiptPath, resolve(root, receiptOutput(ticket)))
  assert.equal(realpathSync(receiptPath), receiptPath)
  assert.ok(receipt.assertions.every(({ status }) => status === 'pass'))
  assert.equal(receipt.sourceRevision, git(root, 'rev-parse', 'HEAD'))
  const tree = assertEvidenceTree(root, receipt.sourceTree)
  assert.equal(receipt.sourceTree, tree)
  checkT117Evidence(root, receiptPath, receipt, tree, releaseModel(root))
}

async function digest(path) {
  const hash = createHash('sha256')
  for await (const chunk of createReadStream(path)) hash.update(chunk)
  return hash.digest('hex')
}

function capture(root, path, program, args, env = process.env) {
  const fd = openSync(path, 'wx')
  try {
    run(root, program, args, { env, stdio: ['ignore', fd, fd] })
  } finally {
    closeSync(fd)
  }
}

async function produce(root, [fixtureArg, oracleArg, archiveArg, buildArg, buildDigest, ...conformanceArgs]) {
  assert.ok(fixtureArg && oracleArg && archiveArg && buildArg && buildDigest,
    'usage: node scripts/verify-t117.mjs FIXTURE ORACLE_DIR V8_ARCHIVE T119_BUILD_DIR BUILD_RESULT_SHA256 [CONFORMANCE_RELEASE_ARGUMENTS...]')
  const model = releaseModel(root)
  const receiptPath = resolve(root, receiptOutput(model.dependency))
  const directory = dirname(receiptPath)
  mkdirSync(directory, { recursive: true })
  assert.equal(realpathSync(directory), directory)
  const work = mkdtempSync(resolve(directory, 'run-'))
  const path = name => resolve(work, name)
  const write = (name, value) => writeFileSync(path(name), documentBytes(value), { flag: 'wx' })
  const node = (script, args, options) => run(root, process.execPath, [script, ...args], options)
  const paths = {
    host: 'artifact/' + hostName, runtimeClosure: 'artifact/runtime-store.export',
    manifest: 'artifact/manifest.json', buildResult: 'build-result.json', isolation: 'isolation.json', officialTrace: 'official.json',
    rustTrace: 'rust.json', rustRows: 'rust.json.rows.json', conformance: 'conformance.json',
    comparator: 'matched.log', closureAudit: 'artifact/native-audit.json',
    buildLog1: 'build-1.log', buildLog2: 'build-2.log',
  }
  for (const side of ['official', 'rust']) {
    for (const generation of [1, 2]) {
      paths[side + 'Inventory' + generation] = paths[side + 'Trace'] + '.inventory-' + generation + '.json'
    }
  }
  const compare = 'scripts/t117-compare.mjs'
  let stage = 'source-tree'
  try {
    const tree = assertEvidenceTree(root)
    const revision = git(root, 'rev-parse', 'HEAD')
    stage = 'pinned-inputs'
    const fixture = realpathSync(fixtureArg)
    const oracle = realpathSync(oracleArg)
    const archive = realpathSync(archiveArg)
    assert.equal(await digest(archive), t117V8ArchiveSha256, 'unexpected V8 static archive')
    const compareArgs = [fixture, oracle, inventory]
    node(compare, ['preflight', ...compareArgs])
    const dsh = { commit: git(fixture, 'rev-parse', 'HEAD'), tree: git(fixture, 'rev-parse', 'HEAD^{tree}') }
    assert.equal(dsh.commit, model.coordinates.dsh.commit)
    stage = 'paired-build'
    assert.equal(process.platform, 'linux')
    assert.equal(process.arch, 'x64')
    assert.equal(process.versions.node, '24.21.0')
    const env = { ...process.env, CARGO_INCREMENTAL: '0', RUSTY_V8_ARCHIVE: archive }
    for (const key of Object.keys(process.env)) {
      assert.ok(!/^(RUSTC|RUSTFLAGS|RUSTUP_TOOLCHAIN|CARGO_BUILD_|CARGO_ENCODED_|CARGO_PROFILE_|CARGO_TARGET_|RUSTY_V8|V8_FROM_SOURCE|LD_PRELOAD|LD_LIBRARY_PATH|GIT_INDEX_FILE)/.test(key),
        `unexpected release override: ${key}`)
    }
    const compiler = run(root, 'rustc', ['-vV'], { env }).split('\n')
    const channel = readFileSync(resolve(root, 'rust-toolchain.toml'), 'utf8').match(/^channel = "([^"]+)"$/m)[1]
    assert.ok(compiler.includes(`release: ${channel}`) && compiler.includes(`host: ${target}`))
    assert.equal(run(root, 'cargo', ['--version'], { env }).split(' ')[1], channel)
    const buildDir = realpathSync(buildArg)
    assert.match(buildDigest, /^[a-f0-9]{64}$/)
    copyFileSync(resolve(buildDir, 'result.json'), path(paths.buildResult))
    assert.equal(await digest(path(paths.buildResult)), buildDigest, 'unapproved paired build result')
    const paired = json(path(paths.buildResult))
    assert.equal(paired.schemaVersion, 1)
    assert.equal(paired.ticket, 'T119')
    assert.equal(paired.status, 'pass')
    assert.equal(paired.phase, 'complete-release-artifacts')
    assert.equal(paired.source.revision, revision, 'paired build is from another commit')
    assert.equal(paired.source.buildTree, tree, 'paired build is from another source tree')
    assert.equal(paired.artifacts.length, 2)
    const artifact = path('artifact')
    run(root, 'cp', ['-a', '--', resolve(buildDir, 'artifact-1'), artifact])
    for (const generation of [1, 2]) {
      copyFileSync(resolve(buildDir, `build-${generation}.log`), path(paths['buildLog' + generation]))
    }
    const manifestSha256 = await digest(path(paths.manifest))
    assert.deepEqual(paired.artifactManifestSha256, [manifestSha256, manifestSha256],
      'staged manifest is outside the approved paired result')
    for (const [index, descriptor] of paired.artifacts.entries()) {
      assert.equal(descriptor.directory, `artifact-${index + 1}`)
      assert.equal(descriptor.manifestSha256, manifestSha256)
      assert.equal(descriptor.runtimeExportSha256, await digest(path(paths.runtimeClosure)))
      assert.equal(descriptor.nativeAuditSha256, await digest(path(paths.closureAudit)))
      assert.equal(descriptor.buildLogSha256, await digest(path(paths['buildLog' + (index + 1)])))
    }
    run(root, 'python3', ['scripts/t119-artifact.py', 'verify', artifact])
    node(compare, ['preflight', ...compareArgs, resolve(artifact, 'dsh')])
    const hostSha256 = paired.hostSha256
    const host = path(paths.host)
    const closureSha256 = await digest(path(paths.runtimeClosure))
    assert.deepEqual(hostSha256, Array(2).fill(await digest(host)))
    stage = 'official-replay'
    capture(root, path('official.log'), process.execPath, ['scripts/t117-replay.mjs',
      fixture, path(paths.officialTrace), 'official'])
    stage = 'isolated-rust-replay'
    capture(root, path('rust.log'), 'unshare', ['--user', '--map-root-user', '--mount', '--net',
      '--pid', '--fork', 'sh', '-c', 'ip link set lo up && exec "$@"', 't117-replay',
      'python3', resolve(root, 'scripts/t119-artifact.py'), 'replay', artifact, path('replay-state'),
      process.execPath, resolve(root, 'scripts/t117-replay.mjs'), fixture, path(paths.rustTrace), path(paths.isolation)])
    const { v8RuntimeVersion } = json(path(paths.isolation))
    stage = 'matched-comparator'
    capture(root, path(paths.comparator), process.execPath, [compare, 'matched', ...compareArgs,
      path(paths.officialTrace), path(paths.rustTrace), path(paths.rustRows)])
    assert.equal(await digest(host), hostSha256[0], 'replayed Host changed')
    assert.equal(await digest(path(paths.runtimeClosure)), closureSha256, 'replayed closure changed')
    stage = 'conformance'
    capture(root, path('conformance.log'), process.execPath, ['scripts/validate-conformance.mjs',
      'release', 'conformance/matrix.json', ...conformanceArgs],
    { ...env, CORDIS_CONFORMANCE_RELEASE_PROOF: path(paths.conformance) })
    assert.equal(await digest(archive), t117V8ArchiveSha256, 'V8 archive changed during conformance')
    assertEvidenceTree(root, tree)
    assert.equal(git(root, 'rev-parse', 'HEAD'), revision, 'source revision changed during verification')
    const artifacts = {}
    for (const [role, name] of Object.entries(paths)) {
      artifacts[role] = { path: relative(directory, path(name)), sha256: await digest(path(name)) }
    }
    const observations = Object.fromEntries(Object.entries(artifacts)
      .filter(([role]) => !['host', 'runtimeClosure'].includes(role))
      .map(([role, artifact]) => [role, artifact.sha256]))
    write('paired-build.json', { sourceTree: tree, hostSha256, archiveSha256: t117V8ArchiveSha256,
      runtimeClosureSha256: artifacts.runtimeClosure.sha256, v8RuntimeVersion, observations,
      comparatorSha256: sha256(readFileSync(resolve(root, compare))) })
    artifacts.pairedBuild = { path: relative(directory, path('paired-build.json')), sha256: await digest(path('paired-build.json')) }
    write('release.json', { schemaVersion: 1, status: 'pass', sourceTree: tree, dsh, inputs: model.inputs,
      build: { profile: 'release', target, v8Binding: model.coordinates.v8.binding.version,
        v8RuntimeSource: 'v8::V8::get_version', v8RuntimeVersion },
      rows: json(path(paths.conformance)).rows, artifacts })
    stage = 'receipt'
    const receipt = { schemaVersion: 1, ticket: 'T117', status: 'pass', sourceRevision: revision,
      sourceTree: tree, assertions: model.dependency.validationAssertions.map(({ id }) => ({ id, status: 'pass' })),
      releaseEvidence: { path: relative(directory, path('release.json')), sha256: await digest(path('release.json')) } }
    phase(stage, () => checkT117Evidence(root, receiptPath, receipt, tree, model))
    write('receipt.json', receipt)
    linkSync(path('receipt.json'), receiptPath)
    console.log(`T117 receipt SHA256: ${sha256(documentBytes(receipt))}`)
  } catch (error) {
    write('failure.json', { ticket: 'T117', status: 'fail', phase: stage, message: error.message })
    throw error
  }
}

if (process.argv[1] && pathToFileURL(process.argv[1]).href === import.meta.url) {
  await produce(resolve(import.meta.dirname, '..'), process.argv.slice(2))
}
