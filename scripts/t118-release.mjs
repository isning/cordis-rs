import assert from 'node:assert/strict'
import { execFileSync } from 'node:child_process'
import { createHash } from 'node:crypto'
import { closeSync, openSync, readFileSync, readSync, realpathSync, statSync } from 'node:fs'
import { dirname, posix, resolve, sep } from 'node:path'
import { assertEvidenceTree } from './conformance-authority.mjs'

export const t117V8ArchiveSha256 = '8c65c63246328268277bbc87e2a32128dd07f54c6e5438ac68e5b44e0b855a75'
export const sha256 = bytes => createHash('sha256').update(bytes).digest('hex')
const matrixPath = 'conformance/matrix.json'
const planPath = 'docs/production/dependency-plan.json'
const exactPath = 'crates/cordis-js-exact-prototype/artifacts/exact-conformance-matrix.json'
const inventoryPath = 'docs/research/cordis-rs/dsh-web-inventory.json'
const witDirectory = 'crates/cordis-wasm-prototype/wit'
const witPaths = ['world.wit', 'event-registration.wit'].map(file => `${witDirectory}/${file}`)
const parse = bytes => JSON.parse(bytes.toString('utf8'))

export function phase(name, check) {
  try {
    return check()
  } catch (cause) {
    throw Object.assign(new Error(`${name}: ${cause.message}`, { cause }), { phase: name })
  }
}

export function releaseModel(root) {
  const read = path => readFileSync(resolve(root, path))
  const json = path => parse(read(path))
  const matrix = json(matrixPath)
  const exact = json(exactPath)
  const plan = json(planPath)
  const ticket = plan.tickets.find(row => row.ticket === 'T118')
  assert.deepEqual(ticket.effectiveDependencies, ['T117'])
  const dependency = plan.tickets.find(row => row.ticket === 'T117')
  const inventory = json(inventoryPath)
  const lock = read('Cargo.lock').toString()
  const locked = name => {
    const matches = [...lock.matchAll(new RegExp(`^name = "${name}"\\nversion = "([^"]+)"\\nsource = "([^"]+)"\\nchecksum = "([0-9a-f]{64})"$`, 'gm'))]
    assert.equal(matches.length, 1, `ambiguous lock entry: ${name}`)
    const [, version, source, checksum] = matches[0]
    return { name, version, source, checksum, path: 'Cargo.lock' }
  }
  const wit = witPaths.map(path => {
    const bytes = read(path)
    const [, namespace, version] = bytes.toString().match(/^package ([^@]+)@([^;]+);$/m)
    const [, world] = bytes.toString().match(/^world ([\w-]+) \{$/m)
    return { world: `${namespace}/${world}@${version}`, path, sha256: sha256(bytes) }
  })
  const paths = [planPath, matrixPath, inventoryPath, 'Cargo.lock', 'rust-toolchain.toml', ...witPaths,
    ...matrix.authorityInputs.map(({ path }) => path)]
  const inputs = Object.fromEntries(paths.map(path => [path, sha256(read(path))]))
  const exactRows = new Map(exact.rows.map(row => [row.id, row]))
  const rows = matrix.cases.map(({ id, sourceRowId, profileId, platformId, mandatory, applicability, status }) => ({
    id, profileId, platformId, mandatory, applicability, matrixStatus: status,
    ...(sourceRowId ? { sourceRowId } : {}),
  }))
  const exclusions = json('conformance/exclusions.json').exclusions
  const deviations = rows.filter(row => row.applicability === 'out-of-profile').map(row => {
    const source = exactRows.get(row.sourceRowId)
    assert.ok(source && !source.profile.included && source.profile.reason)
    return { id: row.id, profileId: row.profileId, status: 'out-of-profile', reason: source.profile.reason,
      authority: { path: exactPath, sha256: inputs[exactPath], row: source.id } }
  })
  return {
    ticket, dependency, rows, inputs, deviations, exclusions,
    coordinates: {
      cordis: exact.coordinates.cordis, loader: exact.coordinates.loader,
      v8: { binding: locked('v8'), denoCore: locked('deno_core') },
      wasmtime: locked('wasmtime'), wit: { base: wit[0], extensions: wit.slice(1) },
      profiles: json('conformance/profiles.json').profiles,
      platforms: json('conformance/platforms.json').platforms,
      dsh: { commit: inventory.generatedFrom.revision, version: inventory.generatedFrom.version,
        inventorySha256: inputs[inventoryPath], clientBuild: inventory.generatedFrom.clientBuildEnvironment },
    },
  }
}

export function checkRows(authority, observed) {
  assert.ok(Array.isArray(observed), 'missing release row evidence')
  const rows = new Map(authority.map(row => [row.id, row]))
  const seen = new Set()
  for (const result of observed) {
    const row = rows.get(result.id)
    assert.ok(row && !seen.has(result.id), `unknown or duplicate row: ${result.id}`)
    seen.add(result.id)
    const status = row.applicability === 'out-of-profile' ? 'out-of-profile' : 'pass'
    assert.deepEqual(result, { id: row.id, profileId: row.profileId, platformId: row.platformId, status },
      `contradictory or waived row: ${row.id}`)
  }
  assert.equal(seen.size, rows.size, 'incomplete release row coverage')
}

export function checkConformanceProof(sourceTree, model, proof, claimedRows) {
  assert.deepEqual(Object.keys(proof).sort(), ['matrixSha256', 'owners', 'rows', 'schemaVersion', 'sourceTree'])
  assert.equal(proof.schemaVersion, 2)
  assert.equal(proof.sourceTree, sourceTree, 'stale conformance proof tree')
  assert.equal(proof.matrixSha256, model.inputs[matrixPath], 'stale conformance proof matrix')
  checkRows(model.rows, proof.rows)
  assert.deepEqual(claimedRows, proof.rows, 'release claims differ from verified conformance rows')
  const applicable = proof.rows.filter(row => row.status === 'pass').map(row => row.id).sort()
  const covered = proof.owners.flatMap(({ cases, files }) => {
    assert.ok(Array.isArray(cases) && cases.length, 'owner evidence has no cases')
    assert.ok(Array.isArray(files) && files.length, 'owner evidence has no files')
    for (const file of files) {
      assert.ok(typeof file.path === 'string' && file.path.startsWith('target/')
        && posix.normalize(file.path) === file.path, 'owner evidence must be under target')
      assert.match(file.sha256, /^[0-9a-f]{64}$/, 'owner evidence has no digest')
    }
    return cases
  }).sort()
  assert.deepEqual(covered, applicable, 'owner evidence differs from verified conformance rows')
}

export function fileSha256(path) {
  const hash = createHash('sha256')
  const fd = openSync(path, 'r')
  try {
    const buffer = Buffer.alloc(1024 * 1024)
    let length
    while ((length = readSync(fd, buffer))) hash.update(buffer.subarray(0, length))
  } finally {
    closeSync(fd)
  }
  return hash.digest('hex')
}

function checkedArtifact(directory, descriptor, digestOnly = false) {
  assert.match(descriptor.sha256, /^[a-f0-9]{64}$/)
  const path = realpathSync(resolve(directory, descriptor.path))
  assert.ok(path.startsWith(directory + sep) && statSync(path).isFile(), 'artifact escapes evidence directory')
  assert.ok(statSync(path).size > 0, `empty artifact: ${descriptor.path}`)
  if (digestOnly) {
    assert.equal(fileSha256(path), descriptor.sha256, `artifact digest mismatch: ${descriptor.path}`)
    return { path }
  }
  const bytes = readFileSync(path)
  assert.equal(sha256(bytes), descriptor.sha256, `artifact digest mismatch: ${descriptor.path}`)
  return { path, bytes }
}

export function checkPairedBuild(sourceTree, release, pair, comparatorSha256) {
  assert.equal(pair.sourceTree, sourceTree)
  assert.equal(pair.archiveSha256, t117V8ArchiveSha256)
  assert.deepEqual(pair.hostSha256, [release.artifacts.host.sha256, release.artifacts.host.sha256])
  assert.equal(pair.runtimeClosureSha256, release.artifacts.runtimeClosure.sha256)
  assert.equal(pair.v8RuntimeVersion, release.build.v8RuntimeVersion)
  assert.equal(pair.comparatorSha256, comparatorSha256)
  assert.deepEqual(pair.observations, Object.fromEntries(
    Object.keys(release.artifacts).filter(role => !['host', 'runtimeClosure', 'pairedBuild'].includes(role))
      .map(role => [role, release.artifacts[role].sha256])))
}

export function checkIsolatedReplay(release, isolation, manifest, trace) {
  const artifacts = release.artifacts
  assert.equal(isolation.filesystem, 'artifact-and-runtime-closure')
  assert.equal(isolation.network, 'private-loopback')
  assert.equal(isolation.manifestSha256, artifacts.manifest.sha256)
  assert.equal(isolation.hostSha256, artifacts.host.sha256)
  assert.equal(isolation.runtimeClosureSha256, artifacts.runtimeClosure.sha256)
  assert.equal(isolation.v8RuntimeVersion, release.build.v8RuntimeVersion)
  assert.equal(isolation.traceSha256, artifacts.rustTrace.sha256)
  assert.equal(isolation.rowsSha256, artifacts.rustRows.sha256)
  assert.ok(manifest.runtimeStorePaths.length > 0)
  assert.deepEqual(manifest.runtimeStorePaths, [...new Set(manifest.runtimeStorePaths)].sort())
  assert.ok(manifest.runtimeStorePaths.every(path => /^\/nix\/store\/[^/]+$/.test(path)))
  assert.deepEqual(isolation.importedStorePaths, manifest.runtimeStorePaths)
  assert.equal(trace.backend, 'rust')
  assert.equal(trace.generations.length, 2)
  assert.notEqual(trace.generations[0].pid, trace.generations[1].pid)
  assert.deepEqual(isolation.generations, trace.generations.map(({ pid }, index) => {
    assert.ok(Number.isSafeInteger(pid) && pid > 0)
    return { pid, inventorySha256: artifacts['rustInventory' + (index + 1)].sha256 }
  }))
}

export function checkT117Evidence(root, receiptPath, receipt, sourceTree, model) {
  assert.equal(receipt.schemaVersion, 1)
  assert.equal(receipt.ticket, model.dependency.ticket)
  assert.equal(receipt.status, 'pass')
  assert.deepEqual(receipt.assertions.map(({ id, status }) => [id, status]).sort(),
    model.dependency.validationAssertions.map(({ id }) => [id, 'pass']).sort(),
    'T117 receipt does not pass the complete plan assertion inventory')
  const { release, files } = phase('release-provenance', () => {
    const directory = realpathSync(dirname(receiptPath))
    assert.equal(directory, dirname(receiptPath), 'redirected T117 evidence directory')
    const release = parse(checkedArtifact(directory, receipt.releaseEvidence).bytes)
    assert.deepEqual(Object.keys(release).sort(),
      ['artifacts', 'build', 'dsh', 'inputs', 'rows', 'schemaVersion', 'sourceTree', 'status'])
    assert.equal(release.schemaVersion, 1)
    assert.equal(release.status, 'pass')
    assert.equal(release.sourceTree, sourceTree, 'stale release evidence tree')
    assert.deepEqual(release.inputs, model.inputs, 'stale release inputs')
    assert.equal(release.dsh.commit, model.coordinates.dsh.commit)
    assert.match(release.dsh.tree, /^[a-f0-9]{40}$/)
    assert.deepEqual(Object.keys(release.build).sort(),
      ['profile', 'target', 'v8Binding', 'v8RuntimeSource', 'v8RuntimeVersion'])
    assert.equal(release.build.profile, 'release')
    assert.equal(release.build.v8RuntimeSource, 'v8::V8::get_version')
    assert.equal(release.build.target, 'x86_64-unknown-linux-gnu')
    assert.equal(release.build.v8Binding, model.coordinates.v8.binding.version)
    assert.match(release.build.v8RuntimeVersion, /^\d+\.\d+\.\d+[^\s]*$/)
    const roles = ['pairedBuild', 'comparator', 'closureAudit', 'manifest', 'buildResult', 'isolation', 'buildLog1', 'buildLog2', 'officialInventory1', 'officialInventory2', 'rustInventory1', 'rustInventory2', 'host', 'runtimeClosure', 'officialTrace', 'rustTrace', 'rustRows', 'conformance']
    assert.deepEqual(Object.keys(release.artifacts).sort(), roles.sort())
    const files = Object.fromEntries(roles.map(role => [role, checkedArtifact(directory, release.artifacts[role], ['host', 'runtimeClosure'].includes(role))]))
    assert.equal(new Set(Object.values(files).map(file => file.path)).size, roles.length)
    for (const side of ['official', 'rust']) {
      for (const generation of [1, 2]) {
        assert.equal(files[side + 'Inventory' + generation].path,
          files[side + 'Trace'].path + '.inventory-' + generation + '.json')
      }
    }
    checkPairedBuild(sourceTree, release, parse(files.pairedBuild.bytes),
      sha256(readFileSync(resolve(root, 'scripts/t117-compare.mjs'))))
    const manifest = parse(files.manifest.bytes)
    const result = parse(files.buildResult.bytes)
    const { build } = manifest
    const artifactRoot = dirname(files.manifest.path)
    assert.equal(files.manifest.path, resolve(artifactRoot, 'manifest.json'))
    for (const [role, name] of Object.entries({
      host: 'cordis-rs-dsh-host', runtimeClosure: 'runtime-store.export', closureAudit: 'native-audit.json',
    })) {
      assert.equal(files[role].path, resolve(artifactRoot, name))
      assert.equal(manifest.files[name].type, 'file')
      assert.equal(manifest.files[name].sha256, release.artifacts[role].sha256)
    }
    assert.equal(result.schemaVersion, 1)
    assert.equal(result.ticket, 'T119')
    assert.equal(result.status, 'pass')
    assert.equal(result.phase, 'complete-release-artifacts')
    assert.deepEqual(result.source, build.source)
    assert.equal(build.source.revision, receipt.sourceRevision)
    assert.equal(build.source.buildTree, sourceTree)
    assert.equal(build.source.cargoLockSha256, sha256(readFileSync(resolve(root, 'Cargo.lock'))))
    assert.equal(build.upstream.commit, release.dsh.commit)
    assert.equal(build.upstream.tree, release.dsh.tree)
    assert.equal(build.v8ArchiveSha256, t117V8ArchiveSha256)
    const channel = readFileSync(resolve(root, 'rust-toolchain.toml'), 'utf8').match(/^channel = "([^"]+)"$/m)[1]
    assert.ok(build.rustc.split('\n').includes(`release: ${channel}`))
    assert.ok(build.rustc.split('\n').includes(`host: ${release.build.target}`))
    assert.equal(build.cargo.split(' ')[1], channel)
    assert.deepEqual(Object.keys(build.embeddedDenoExtensions).sort(), ['deno_core-0.413.0', 'deno_runtime-0.268.0'])
    assert.deepEqual(result.hostSha256, Array(2).fill(release.artifacts.host.sha256))
    assert.deepEqual(result.artifactManifestSha256, Array(2).fill(release.artifacts.manifest.sha256))
    assert.equal(result.buildAttempts.length, 2)
    assert.equal(result.artifacts.length, 2)
    for (const [index, artifact] of result.artifacts.entries()) {
      const attempt = result.buildAttempts[index]
      assert.equal(artifact.directory, `artifact-${index + 1}`)
      assert.equal(attempt.exitCode, 0)
      assert.equal(attempt.logSha256, release.artifacts['buildLog' + (index + 1)].sha256)
      assert.equal(artifact.buildLogSha256, attempt.logSha256)
      assert.equal(artifact.manifestSha256, release.artifacts.manifest.sha256)
      assert.equal(artifact.runtimeExportSha256, release.artifacts.runtimeClosure.sha256)
      assert.equal(artifact.nativeAuditSha256, release.artifacts.closureAudit.sha256)
    }
    execFileSync('python3', ['scripts/t119-artifact.py', 'verify', artifactRoot], { cwd: root })
    checkIsolatedReplay(release, parse(files.isolation.bytes), manifest, parse(files.rustTrace.bytes))
    for (const marker of ['PASS generation 1 live inventory', 'PASS generation 2 live inventory',
      'PASS matched workflow and Rust row receipts']) {
      assert.ok(files.comparator.bytes.toString().includes(marker), `missing comparator result: ${marker}`)
    }
    return { release, files }
  })
  phase('exact-coverage', () => {
    const proof = parse(files.conformance.bytes)
    checkConformanceProof(sourceTree, model, proof, release.rows)
    const target = resolve(root, 'target')
    assert.equal(realpathSync(target), target, 'redirected conformance target directory')
    for (const { files: receipts } of proof.owners) {
      for (const descriptor of receipts) {
        checkedArtifact(target, { ...descriptor, path: descriptor.path.slice('target/'.length) }, true)
      }
    }
  })
  return { release, files }
}

export function verifyRelease(root, sourceTree, model, approval, fixture, oracle) {
  const relative = model.dependency.outputs.find(output => output.kind === 'validation-receipt').path
  const receiptPath = resolve(root, relative)
  const run = (script, args) => execFileSync(process.execPath, [script, ...args],
    { cwd: root, stdio: ['ignore', 'pipe', 'pipe'] }).toString()
  const receipt = phase('t117-receipt', () => {
    assert.match(approval ?? '', /^[a-f0-9]{64}$/, 'missing approved T117 receipt digest')
    assert.equal(realpathSync(receiptPath), receiptPath, 'redirected T117 receipt')
    const bytes = readFileSync(receiptPath)
    assert.equal(sha256(bytes), approval, 'unapproved T117 receipt')
    const value = parse(bytes)
    assert.equal(value.sourceTree, sourceTree, 'stale T117 source tree')
    assert.equal(value.sourceRevision, execFileSync('git', ['rev-parse', 'HEAD'], { cwd: root }).toString().trim())
    return value
  })
  const { release, files } = checkT117Evidence(root, receiptPath, receipt, sourceTree, model)
  const environment = phase('t117-differential', () => {
    assert.ok(fixture && oracle, 'missing DSH fixture or oracle directory')
    const tree = execFileSync('git', ['-C', fixture, 'rev-parse', 'HEAD^{tree}']).toString().trim()
    assert.equal(tree, release.dsh.tree)
    run('scripts/t117-compare.mjs', ['preflight', fixture, oracle, inventoryPath,
      resolve(dirname(files.manifest.path), 'dsh')])
    run('scripts/t117-compare.mjs', ['matched', fixture, oracle, inventoryPath,
      files.officialTrace.path, files.rustTrace.path, files.rustRows.path])
    return { node: parse(files.officialTrace.bytes).node, target: release.build.target }
  })
  phase('source-tree', () => assertEvidenceTree(root, sourceTree))
  return {
    approval, releaseEvidence: receipt.releaseEvidence, artifacts: release.artifacts,
    dshTree: release.dsh.tree, build: release.build, differentialEnvironment: environment,
    rows: release.rows,
  }
}

export function releaseDocuments(root, { final, approval, fixture, oracle }) {
  const git = (...args) => execFileSync('git', args, { cwd: root, encoding: 'utf8' }).trim()
  const tree = phase('source-tree', () => assertEvidenceTree(root))
  const revision = phase('source-tree', () => git('rev-parse', 'HEAD'))
  const model = phase('versioned-inputs', () => {
    execFileSync(process.execPath, ['scripts/validate-conformance.mjs', 'structure'], { cwd: root })
    return releaseModel(root)
  })
  const evidence = final ? verifyRelease(root, tree, model, approval, fixture, oracle) : null
  const status = evidence ? 'pass' : 'framework'
  const source = { revision, tree }
  const manifest = {
    schemaVersion: 1, status, source, inputs: model.inputs, coordinates: model.coordinates,
    rows: model.rows.map(row => ({
      ...row,
      status: row.applicability === 'out-of-profile' ? 'out-of-profile' : evidence ? 'pass' : 'unverified',
    })),
    evidence,
  }
  const deviations = {
    schemaVersion: 1, status, source,
    exclusionsAuthority: { path: 'conformance/exclusions.json',
      sha256: model.inputs['conformance/exclusions.json'] },
    exclusions: model.exclusions, outOfProfile: model.deviations,
  }
  const receipt = evidence && {
    schemaVersion: 1, ticket: model.ticket.ticket, status, sourceRevision: revision, sourceTree: tree,
    assertions: model.ticket.validationAssertions.map(({ id }) => ({ id, status })),
    compatibilityManifestSha256: sha256(documentBytes(manifest)),
    deviationReportSha256: sha256(documentBytes(deviations)),
  }
  return { manifest, deviations, receipt }
}

export const documentBytes = document => `${JSON.stringify(document, null, 2)}\n`
