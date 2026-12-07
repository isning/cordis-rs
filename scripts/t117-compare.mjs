import { ledgerNames } from '../crates/cordis-js-exact-prototype/scripts/t082-terminal-ledger.mjs'
import { compareLiveInventory } from './t117-compare-live-inventory.mjs'
import { strict as assert } from 'node:assert'
import { execFileSync } from 'node:child_process'
import { createHash } from 'node:crypto'
import { readFileSync, realpathSync } from 'node:fs'
import { join, sep } from 'node:path'

const [mode, fixtureArg, oracleDir, declarationsPath, officialPath, rustPath, receiptPath] = process.argv.slice(2)
assert.ok(['preflight', 'official', 'matched'].includes(mode) && fixtureArg && oracleDir && declarationsPath,
  'usage: node t117-compare.mjs preflight|official|matched FIXTURE ORACLE_DIR DECLARATIONS [OFFICIAL_TRACE [RUST_TRACE RUST_ROWS]]')
const revision = 'fcc0ad462172522aaf5c93a7b2e01f6b9f0b0159'
const fixture = realpathSync(fixtureArg)
const git = (...args) => execFileSync('git', ['-C', fixture, ...args], {
  encoding: 'utf8', env: { ...process.env, GIT_OPTIONAL_LOCKS: '0' },
}).trim()
const sha = bytes => createHash('sha256').update(bytes).digest('hex')
const json = path => JSON.parse(readFileSync(path))
function pinnedJson(path, digest) {
  const bytes = readFileSync(path)
  assert.equal(sha(bytes), digest, `pinned input changed: ${path}`)
  return JSON.parse(bytes)
}
function fixtureJsonOrBytes(path, digest, base = fixture) {
  const real = realpathSync(join(base, path))
  assert.ok(real.startsWith(base + sep), `fixture file escaped checkout: ${path}`)
  const bytes = readFileSync(real)
  assert.equal(sha(bytes), digest, `pinned DSH file changed: ${path}`)
  return bytes
}
const index = pinnedJson(join(oracleDir, 'built-entry-inventory.json'),
  'b84013e3e3c065ac9ea99fe7b8523141b549eb2edde94f2b043fafc78a301e44')
const declarations = pinnedJson(declarationsPath,
  '09cde9712b27c358d337fa5933d2d226cd16af0f24c3e80c24fbf627b747653f')
assert.equal(git('rev-parse', 'HEAD'), revision)
assert.equal(index.revision, revision)
assert.equal(git('rev-parse', 'HEAD^{tree}'), index.tree)
assert.equal(git('status', '--porcelain'), '')
fixtureJsonOrBytes('apps/cli/lib/bin.js', 'bc25f54b623b9ca507f1508d5c0ed2e201ab4a0c4ad102621bd9cf552e46d84a')
assert.equal(index.rows.length, 200)
assert.equal(declarations.entries.length, index.rows.length)
assert.equal(declarations.generatedFrom.revision, revision)
assert.equal(index.modules.length, 196)
assert.equal(new Set(index.modules.map(module => module.packageName)).size, 193)
const modules = new Map(index.modules.map(module => [module.name, module]))
assert.equal(modules.size, index.modules.length, 'duplicate module')
assert.deepEqual(new Set(index.rows.map(row => row.name)), new Set(modules.keys()), 'module coverage')
assert.equal(new Set(index.rows.map(row => row.id)).size, index.rows.length, 'duplicate row')
for (const module of modules.values()) {
  const manifest = JSON.parse(fixtureJsonOrBytes(module.manifest, module.manifestSha256))
  assert.equal(manifest.name, module.packageName)
  assert.equal(manifest.version, module.version)
  fixtureJsonOrBytes(module.sourceEntry, module.sourceSha256)
  fixtureJsonOrBytes(module.entry, module.sha256)
}
if (mode === 'preflight' && officialPath) {
  const staged = realpathSync(officialPath)
  fixtureJsonOrBytes('apps/cli/lib/bin.js', 'bc25f54b623b9ca507f1508d5c0ed2e201ab4a0c4ad102621bd9cf552e46d84a', staged)
  for (const module of modules.values()) {
    fixtureJsonOrBytes(module.manifest, module.manifestSha256, staged)
    fixtureJsonOrBytes(module.sourceEntry, module.sourceSha256, staged)
    fixtureJsonOrBytes(module.entry, module.sha256, staged)
  }
}
const enablement = { default: 'enabled', conditional: 'conditional', 'explicitly-disabled': 'disabled' }
for (const [i, row] of index.rows.entries()) {
  const entry = declarations.entries[i]
  const module = modules.get(row.name)
  assert.deepEqual(
    [entry.order, entry.id, entry.module, entry.enablement, entry.package, entry.packageVersion,
      join(entry.packagePath, entry.hostExport.defaultPath)],
    [i, row.id, row.name, enablement[row.composition], module.packageName, module.version, module.entry],
    `declaration mismatch at ${i}: ${row.id}`,
  )
}
console.log('PASS pinned fixture and ordered declarations: 200 rows, 196 modules, 193 packages')

function workflow(trace, backend) {
  assert.equal(trace.backend, backend)
  const { backend: _, generations, ...rest } = trace
  assert.equal(generations.length, 2)
  assert.notEqual(generations[0].pid, generations[1].pid)
  for (const generation of generations) {
    assert.ok(Number.isInteger(generation.pid) && generation.pid > 0)
  }
  const [first, second] = generations.map(generation => generation.rpcFacts)
  assert.ok(Number.isSafeInteger(first.historyCursor) && first.historyCursor > 0)
  assert.equal(first.historyCursorBeforeReplay, undefined)
  assert.ok(Number.isSafeInteger(second.historyCursorBeforeReplay))
  assert.ok(second.historyCursorBeforeReplay >= first.historyCursor)
  assert.ok(Number.isSafeInteger(second.historyCursor))
  assert.ok(second.historyCursor >= second.historyCursorBeforeReplay)
  // Absolute offsets include asynchronous non-business events. The runner separately
  // checks that all durable business records survive replay byte-for-byte.
  return {
    ...rest,
    generations: generations.map(({ pid, rpcFacts, ...generation }) => {
      const { historyCursor, historyCursorBeforeReplay, ...stableFacts } = rpcFacts
      return { ...generation, rpcFacts: stableFacts }
    }),
  }
}

if (mode !== 'preflight') {
  const { entry, ...baseline } = pinnedJson(join(oracleDir, 'built-cli-rpc-normalized.json'),
    'de9e9755b578fd6046ae71232e4a78498f17c784d345b60d1c32cdfc849b3177')
  assert.equal(entry, 'apps/cli/lib/bin.js')
  const official = workflow(json(officialPath), 'official')
  assert.deepEqual(official, baseline, 'official run drifted from pinned baseline')
  console.log('PASS fresh official trace matches pinned official baseline')
  if (mode === 'matched') {
    const officialTrace = json(officialPath)
    const rust = json(rustPath)
    const receipt = json(receiptPath)
    assert.equal(receipt.backend, 'rust')
    assert.equal(receipt.revision, revision)
    assert.equal(receipt.generations.length, 2)
    for (const [i, generation] of receipt.generations.entries()) {
      assert.equal(generation.pid, rust.generations[i].pid, 'row evidence must come from the replay process')
      const ledger = generation.preDropDomainLedger
      assert.deepEqual(Object.keys(ledger ?? {}).sort(), [...ledgerNames].sort(),
        `incomplete terminal ledger in generation ${i + 1}`)
      for (const name of ledgerNames) {
        assert.equal(ledger[name], 0, `nonzero terminal ledger ${name} in generation ${i + 1}`)
      }
      assert.equal(generation.rows.length, index.rows.length, 'runtime row coverage')
      const officialInventory = json(`${officialPath}.inventory-${i + 1}.json`)
      assert.equal(officialInventory.pid, officialTrace.generations[i].pid,
        'official inventory must come from the replay process')
      const officialById = new Map(officialInventory.rows.map(row => [row.entryId.replace(/^include:/, ''), row]))
      for (const [j, observed] of generation.rows.entries()) {
        const expected = declarations.entries[j]
        const module = modules.get(expected.module)
        assert.deepEqual(observed.declaration, expected, `modified or reordered declaration: ${expected.id}`)
        assert.equal(observed.builtEntrySha256, module.sha256, `modified built module: ${expected.id}`)
        assert.ok(observed.state === 'active' || observed.state === 'disabled',
          `skipped or unsettled row: ${expected.id}`)
        const effective = officialById.get(expected.id)
        assert.equal(effective?.moduleName, expected.module, `official live identity differs: ${expected.id}`)
        assert.ok(effective.enabled ? effective.fiberPhase === 'active' : effective.fiberPhase === null,
          `official row is not settled: ${expected.id}`)
        assert.equal(observed.state, effective.enabled ? 'active' : 'disabled', expected.id)
        if (expected.enablement === 'conditional') {
          assert.equal(observed.condition, effective.enabled, `condition differs: ${expected.id}`)
        }
      }
    }
    assert.deepEqual(workflow(rust, 'rust'), official, 'shared workflow differs')
    for (const index of [0, 1]) {
      const officialInventory = json(`${officialPath}.inventory-${index + 1}.json`)
      const rustInventory = json(`${rustPath}.inventory-${index + 1}.json`)
      assert.equal(officialInventory.pid, officialTrace.generations[index].pid,
        'official inventory must come from the replay process')
      assert.equal(rustInventory.pid, rust.generations[index].pid,
        'Rust inventory must come from the replay process')
      const comparison = compareLiveInventory(declarations, officialInventory, rustInventory)
      assert.deepEqual(comparison.differences, [], `live inventory differs in generation ${index + 1}`)
      console.log(`PASS generation ${index + 1} live inventory and Loader bootstrap entries`)
    }
    console.log('PASS matched workflow and Rust row receipts')
  }
}
