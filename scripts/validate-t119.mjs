import assert from 'node:assert/strict'
import { execFileSync } from 'node:child_process'
import { readFileSync, realpathSync } from 'node:fs'
import { resolve } from 'node:path'
import { ledgerNames } from '../crates/cordis-js-exact-prototype/scripts/t082-terminal-ledger.mjs'
import { assertEvidenceTree } from './conformance-authority.mjs'
import { fileSha256, sha256, phase, t117V8ArchiveSha256 } from './t118-release.mjs'

export function validateT119(root, receiptPath, receipt, ticket) {
  const directory = resolve(root, 'target/production/T119')
  const read = (base, name, digest, digestOnly = false) => {
    const file = resolve(base, name)
    assert.ok(file.startsWith(base + '/') && realpathSync(file) === file, 'redirected evidence path')
    assert.match(digest ?? '', /^[a-f0-9]{64}$/, 'missing approved evidence digest')
    const bytes = digestOnly ? undefined : readFileSync(file)
    assert.equal(digestOnly ? fileSha256(file) : sha256(bytes), digest, `evidence digest differs: ${name}`)
    return bytes
  }
  phase('t119-dependencies', () => {
    assert.equal(receiptPath, resolve(directory, 'receipt.json'))
    assert.deepEqual(ticket.effectiveDependencies, ['T117', 'T118'])
    for (const id of ticket.effectiveDependencies) {
      const base = resolve(root, 'target/production', id)
      const approved = process.env[id === 'T117' ? 'CORDIS_T118_APPROVED_T117_SHA256' : 'CORDIS_T119_APPROVED_T118_SHA256']
      const dependency = JSON.parse(read(base, 'receipt.json', approved))
      assert.equal(receipt.dependencies?.[id], approved, `unbound dependency: ${id}`)
      assert.equal(dependency.sourceTree, receipt.sourceTree, `stale dependency: ${id}`)
      if (id === 'T117') {
        const release = JSON.parse(read(base, dependency.releaseEvidence.path, dependency.releaseEvidence.sha256))
        assert.equal(receipt.resultSha256, release.artifacts.buildResult.sha256,
          'T119 paired build differs from the build replayed by T117')
      } else {
        // T118 revalidates the approved T117 evidence and differential.
        execFileSync(process.execPath, ['scripts/validate-ticket-evidence.mjs', id, resolve(base, 'receipt.json')], { cwd: root, stdio: 'inherit' })
      }
    }
  })
  phase('t119-source-tree', () => {
    assert.equal(assertEvidenceTree(root), receipt.sourceTree)
    assert.equal(execFileSync('git', ['rev-parse', 'HEAD'], { cwd: root, encoding: 'utf8' }).trim(), receipt.sourceRevision)
    for (const assertion of receipt.assertions) assert.equal(assertion.status, 'pass')
  })
  phase('t119-artifacts', () => {
    const run = resolve(directory, 'run')
    const approved = process.env.CORDIS_T119_APPROVED_RESULT_SHA256
    assert.equal(receipt.resultSha256, approved)
    const result = JSON.parse(read(run, 'result.json', approved))
    assert.equal(result.schemaVersion, 1)
    assert.equal(result.ticket, 'T119')
    assert.equal(result.status, 'pass')
    assert.equal(result.phase, 'complete-release-artifacts')
    assert.equal(result.source.revision, receipt.sourceRevision)
    assert.equal(result.source.buildTree, receipt.sourceTree)
    assert.equal(result.artifacts.length, 2)
    assert.equal(result.buildAttempts.length, 2)
    assert.deepEqual(result.hostSha256, Array(2).fill(result.hostSha256[0]))
    assert.deepEqual(result.artifactManifestSha256, Array(2).fill(result.artifacts[0].manifestSha256))
    for (const [index, artifact] of result.artifacts.entries()) {
      const number = index + 1
      assert.equal(artifact.directory, `artifact-${number}`)
      assert.equal(artifact.manifestSha256, result.artifactManifestSha256[index])
      assert.deepEqual(artifact.smoke, { tokenExchange: 303, authenticatedWebRoot: 200, shutdown: 0, network: 'private-loopback', filesystem: 'artifact-and-runtime-closure' })
      const base = resolve(run, artifact.directory)
      const manifest = JSON.parse(read(base, 'manifest.json', artifact.manifestSha256))
      assert.deepEqual(manifest.build.source, result.source)
      assert.match(manifest.build.rustc, /^release: 1\.98\.1$/m)
      assert.match(manifest.build.cargo, /^cargo 1\.98\.1(?: |$)/)
      assert.equal(manifest.build.v8ArchiveSha256, t117V8ArchiveSha256)
      assert.ok(manifest.runtimeStorePaths.length > 0)
      const audit = JSON.parse(read(base, 'native-audit.json', artifact.nativeAuditSha256))
      assert.ok(audit.nativeDependencies['cordis-rs-dsh-host'])
      assert.ok(audit.nativeDependencies['dsh/native/system/packages/linux-x64/bin/glibc/system.node'])
      read(base, 'runtime-store.export', artifact.runtimeExportSha256, true)
      read(base, 'cordis-rs-dsh-host', result.hostSha256[index], true)
      assert.equal(result.buildAttempts[index].exitCode, 0)
      assert.equal(result.buildAttempts[index].logSha256, artifact.buildLogSha256)
      read(run, `build-${number}.log`, artifact.buildLogSha256)
      read(run, `smoke-${number}.log`, artifact.smokeLogSha256)
      const cleanup = JSON.parse(read(run, `smoke-state-${number}/host-cleanup.json`, artifact.cleanupSha256))
      assert.deepEqual(cleanup.preDropDomainLedger, Object.fromEntries(ledgerNames.map(name => [name, 0])))
      execFileSync('python3', ['scripts/t119-artifact.py', 'verify', base], { cwd: root })
    }
  })
}
