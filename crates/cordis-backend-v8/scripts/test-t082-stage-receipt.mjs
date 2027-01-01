#!/usr/bin/env node
import { execFileSync } from 'node:child_process'
import { isDeepStrictEqual } from 'node:util'
import { createHash } from 'node:crypto'
import { readFileSync, writeFileSync } from 'node:fs'
import { ledgerNames } from './t082-terminal-ledger.mjs'

const [mode, childPath, compositionPath, outputPath] = process.argv.slice(2)
const expectedTickets = Array.from({ length: 27 }, (_, index) => `T${String(index + 55).padStart(3, '0')}`)
const inventoryBytes = readFileSync(new URL('../../../docs/research/cordis-rs/dsh-web-inventory.json', import.meta.url))
const sha256 = bytes => createHash('sha256').update(bytes).digest('hex')
if (sha256(inventoryBytes) !== '09cde9712b27c358d337fa5933d2d226cd16af0f24c3e80c24fbf627b747653f') {
  throw new Error('pinned DSH inventory bytes changed')
}
const inventory = JSON.parse(inventoryBytes)
const inventoryRows = [...inventory.entries].sort((a, b) => a.order - b.order)

const repo = new URL('../../../', import.meta.url)
const standaloneTickets = new Set(['T060', 'T073', ...expectedTickets.slice(19)])
const addonAuthorities = new Map([
  ['historical', 'e50fcd72bb37a2020b4e42ca5efd59a8ece224ba23ca7a63ca61534dd5f90705'],
  ['pinned-source-rebuild', '6a71a8b16800fca0033298e2ef17b8e3053680ebd070c40bb0968e82ed3b3227'],
])

function cordisTree() {
  const env = { ...process.env }
  for (const name of execFileSync('git', ['rev-parse', '--local-env-vars'], { cwd: repo, encoding: 'utf8' }).trim().split('\n')) {
    delete env[name]
  }
  const git = (...args) => execFileSync('git', args, { cwd: repo, env, encoding: 'utf8' }).trim()
  if (git('ls-files', '-v').split('\n').some(line => /^[a-zS] /.test(line))
      || git('diff', '--name-only', '--ignore-submodules=none', '--')) {
    throw new Error('Cordis tracked worktree must match the staged index')
  }
  return git('write-tree')
}

const pinnedTree = '6cccb3ee8c1501c9d623258a660f7413761dd0f0'
const authorities = new Map([
  ['historical', {
    inventorySha256: inventory.inventorySha256,
    outputSha256: sha256(inventoryBytes),
    reportSha256: sha256(readFileSync(new URL('../../../docs/research/cordis-rs/dsh-web-inventory-report.md', import.meta.url))),
  }],
  ['fixed-path-v1', {
    inventorySha256: 'dc58d940cbc2ee104da33d4a8e1ddb9f76e43a91a75299e5ff5108237ecb7c88',
    outputSha256: '41dd3e2b7977b3e1b18e7722e4fbbb213a0e0d417d5893be62669e90e8cbeb70',
    artifactSha256: '143da9a97185548e7a37ee760599b42191892d26048b5e54b14806c009d8cfc0',
    reportSha256: '50e07551b55565123165e6fcb9b630a163d243600f0d1cf32484b6076e1edc4d',
  }],
])

function validateAuthority(record) {
  const expected = authorities.get(record?.inventoryAuthority)
  if (!expected || !/^[a-f0-9]{64}$/.test(record.artifactSha256) || Object.entries(expected).some(([key, digest]) => record[key] !== digest)) {
    throw new Error('inventory and report bytes do not match the recorded authority')
  }
}

function validate(value) {
  if (value?.schemaVersion !== 2 || value.stage !== 'dsh-feature-gate') throw new Error('invalid T082 stage receipt')
  if (value.upstreamRevision !== 'fcc0ad462172522aaf5c93a7b2e01f6b9f0b0159') throw new Error('wrong pinned DSH revision')
  if (JSON.stringify(value.children?.map(child => child.ticket)) !== JSON.stringify(expectedTickets)) throw new Error('T055-T081 coverage is incomplete or reordered')
  for (const child of value.children) {
    if (child.exitStatus !== 0 || child.terminal !== 'passed') throw new Error(`${child.ticket} did not pass`)
    const name = `verify-${child.ticket.toLowerCase()}.sh`
    if (child.verifier !== name
        || child.verifierSha256 !== sha256(readFileSync(new URL(name, import.meta.url)))) {
      throw new Error(`${child.ticket} verifier identity mismatch`)
    }
  }
  if (value.upstreamTree !== pinnedTree) throw new Error('wrong pinned DSH tree')
  for (const child of value.children.filter(child => ['T062', 'T065'].includes(child.ticket))) {
    validateAuthority(child)
    for (const key of ['inventoryAuthority', 'inventorySha256', 'outputSha256', 'reportSha256', 'artifactSha256']) {
      if (child[key] !== value.composition?.[key]) {
        throw new Error(`${child.ticket} ${key} does not match composition`)
      }
    }
  }
  validateComposition(value.composition)
}
function validateComposition(graph) {
  if (graph?.schemaVersion !== 1 || graph.stage !== 'dsh-feature-gate-composition') throw new Error('composition evidence missing')
  if (!Array.isArray(graph.rows) || graph.rows.length !== 200) throw new Error('complete 200-row record missing')
  if (new Set(graph.rows.map(row => row.id)).size !== 200) throw new Error('row identities are not unique')
  validateAuthority(graph)
  if (graph.rows.some((row, index) => row.id !== inventoryRows[index].id
        || row.package !== inventoryRows[index].package)) {
    throw new Error('composition rows do not match the pinned inventory')
  }
  const phases = new Map([
    ['active', 'lifecycle-settlement'],
    ['failed', 'loader-admission'],
  ])
  for (const row of graph.rows) {
    if (row.state === 'pending') {
      const valid = (row.phase === 'lifecycle-settlement' && row.diagnostic === 'Loader occurrence is waiting for required Services')
        || (row.phase === 'composition-enablement' && [
          'Loader occurrence is explicitly disabled',
          'Loader occurrence is pruned by disabled ancestry',
        ].includes(row.diagnostic))
      if (!valid) throw new Error(`invalid pending row phase or diagnostic for ${row.id}`)
    } else if (!phases.has(row.state) || row.phase !== phases.get(row.state)) {
      throw new Error(`invalid row phase for ${row.id}`)
    }
    if (row.state === 'active' && row.diagnostic !== null) throw new Error(`unexpected active row diagnostic for ${row.id}`)
    if (row.state === 'failed' && !(typeof row.diagnostic === 'string' && row.diagnostic.length > 0)) throw new Error(`unexplained row ${row.id}`)
  }
  const counts = Object.fromEntries(['active', 'pending', 'failed'].map(state => [state, graph.rows.filter(row => row.state === state).length]))
  if (!isDeepStrictEqual(graph.counts, { rows: graph.rows.length, ...counts })) throw new Error('row counts are not derived from records')
  if (graph.browser?.passed !== true || graph.browser.exitCode !== 0) throw new Error('browser acceptance did not pass')
  const restart = graph.restart
  const positiveInteger = value => Number.isSafeInteger(value) && value > 0
  if (restart?.row !== 'ui-brand-official'
      || graph.rows.find(row => row.id === restart.row)?.state !== 'active'
      || restart.fiberIdentityContinuous !== true
      || restart.oldGenerationProbesWithdrawn !== 1
      || restart.newGenerationProbesUsable !== 1) throw new Error('restart generation proof missing')
  const { oldRoutedInstanceId, newRoutedInstanceId, closedInstanceIds, allocatedInstanceIds } = restart
  if (!positiveInteger(oldRoutedInstanceId) || !positiveInteger(newRoutedInstanceId)
      || oldRoutedInstanceId === newRoutedInstanceId
      || !Array.isArray(closedInstanceIds) || closedInstanceIds.length !== 1
      || closedInstanceIds[0] !== oldRoutedInstanceId
      || !Array.isArray(allocatedInstanceIds) || allocatedInstanceIds.length !== 1
      || allocatedInstanceIds[0] !== newRoutedInstanceId) throw new Error('restart actor identities do not match the Fiber routes')
  const shutdown = graph.shutdown
  if (shutdown?.coreFibers !== 1 || shutdown.coreServices !== 0 || shutdown.cleanupError !== null) throw new Error('Core shutdown did not settle')
  for (const name of ['domains', 'instances', 'contextHandles', 'generationHandles', 'isolateHandles', 'unjoinedThreads']) if (shutdown.actor?.[name] !== 0) throw new Error(`nonzero actor ${name}`)
  const actualLedgerNames = Object.keys(shutdown.preDropDomainLedger ?? {})
  const missing = ledgerNames.filter(name => !actualLedgerNames.includes(name))
  const unexpected = actualLedgerNames.filter(name => !ledgerNames.includes(name))
  if (missing.length || unexpected.length) throw new Error(
    `pre-drop Domain ledger schema mismatch (missing: ${missing.join(', ')}; unexpected: ${unexpected.join(', ')})`,
  )
  const unmeasured = ledgerNames.filter(name => shutdown.preDropDomainLedger[name] === null)
  if (unmeasured.length) throw new Error(`unmeasured pre-drop Domain resources: ${unmeasured.join(', ')}`)
  for (const name of ledgerNames) if (shutdown.preDropDomainLedger[name] !== 0) throw new Error(`nonzero pre-drop Domain ledger ${name}`)
}

const browserStages = new Map([
  ['T075', 'prompt-receipt'], ['T076', 'streamed-assistant-reply'], ['T077', 'workspace-files'],
  ['T078', 'file-transfer'], ['T079', 'terminal-shell'], ['T080', 'plugin-lazy'], ['T081', 'interaction'],
])

function validateStandalone(ticket, record) {
  const zeros = (value, keys) => keys.every(key => value?.[key] === 0)
  let passed
  if (ticket === 'T060') {
    passed = record?.result === 'pass' && record.dsh_commit === 'fcc0ad462172522aaf5c93a7b2e01f6b9f0b0159'
  } else if (ticket === 'T073') {
    passed = record?.runtime?.fibers === 1 && record.runtime.services === 0
      && zeros(record.terminal, ['liveInstances', 'liveContextHandles', 'liveGenerationHandles', 'liveIsolateHandles', 'unjoinedActorThreads'])
  } else if (ticket === 'T074') {
    passed = record?.schemaVersion === 1 && [
      'session-create', 'prompt', 'user', 'stream', 'reply', 'history', 'tree', 'mux-close', 'page-close', 'terminal-zero',
    ].every(key => record.milestones?.[key] === true)
  } else {
    const terminal = record?.terminal
    passed = record?.schemaVersion === 1 && record.stage === browserStages.get(ticket)
      && terminal?.muxClosed === true && terminal.pageClosed === true
      && zeros(terminal, ['instances', 'contextHandles', 'generationHandles', 'isolateHandles', 'unjoinedThreads'])
    if (['T079', 'T080', 'T081'].includes(ticket)) {
      passed = passed && terminal.cleanupError === null && zeros(terminal.domainLedger, ledgerNames)
        && Object.keys(terminal.domainLedger).length === ledgerNames.length
    }
  }
  if (!passed) throw new Error(`invalid ${ticket} standalone receipt`)
}

function collect(directory, revision) {
  const read = name => readFileSync(`${directory}/${name}`)
  const json = name => JSON.parse(read(name))
  const evidence = name => {
    const bytes = read(name)
    if (!bytes.length) throw new Error(`empty evidence file ${name}`)
    return bytes
  }
  const digest = name => sha256(evidence(name))
  const tree = read('cordis-tree').toString().trim()
  if (tree !== cordisTree()) throw new Error('Cordis staged tree mismatch')
  const addon = json('addon.json')
  if (addonAuthorities.get(addon.authority) !== addon.sha256 || !addonAuthorities.has(addon.authority)) {
    throw new Error('T074–T077 addon authority and measured SHA-256 disagree')
  }
  const children = read('children.tsv').toString().trim().split('\n').map(line => {
    const fields = line.split('\t')
    const [ticket, verifier, verifierSha256, exitStatus, terminal] = fields
    if (!expectedTickets.includes(ticket)) throw new Error('unexpected child ticket')
    if (fields.length !== 5 || exitStatus !== '0') throw new Error(`invalid ${ticket} child exit record`)
    const child = { ticket, verifier, verifierSha256, exitStatus: 0, terminal, logSha256: digest(`${ticket}.log`) }
    if (standaloneTickets.has(ticket)) {
      const name = ticket === 'T073' ? 'T073-write.json' : `${ticket}.json`
      const bytes = evidence(name)
      validateStandalone(ticket, JSON.parse(bytes))
      child.receiptSha256 = sha256(bytes)
    }
    if (['T062', 'T065'].includes(ticket)) {
      child.inventoryAuthority = read(`${ticket}.authority`).toString().trim()
      const bytes = evidence(`${ticket}.inventory.json`)
      child.inventorySha256 = JSON.parse(bytes).inventorySha256
      child.outputSha256 = sha256(bytes)
      child.artifactSha256 = digest(`${ticket}.artifacts.json`)
      child.reportSha256 = digest(`${ticket}.report.md`)
    }
    return child
  })
  const composition = json('composition.json')
  if (composition.artifactSha256 !== digest('composition.artifacts.json')
      || composition.artifactSha256 !== digest('post-composition.artifacts.json')) {
    throw new Error('composition artifact manifest changed')
  }
  return {
    schemaVersion: 2, stage: 'dsh-feature-gate', upstreamRevision: revision, upstreamTree: pinnedTree,
    cordisTree: tree, addon, children, composition,
    compositionLogSha256: digest('composition.log'),
    artifactVerificationLogSha256: digest('artifact-verification.log'),
  }
}

if (mode === 'capture-tree') {
  console.log(cordisTree())
} else if (mode === 'build') {
  const value = collect(compositionPath, outputPath)
  validate(value)
  writeFileSync(childPath, `${JSON.stringify(value, null, 2)}\n`, { mode: 0o600 })
} else if (mode === 'verify-composition' && childPath && !compositionPath) {
  validateComposition(JSON.parse(readFileSync(childPath, 'utf8')))
} else if (mode === 'verify') {
  const value = JSON.parse(readFileSync(childPath, 'utf8'))
  const observed = collect(compositionPath, value.upstreamRevision)
  const check = receipt => {
    validate(receipt)
    if (!isDeepStrictEqual(receipt, observed)) {
      throw new Error('T082 receipt disagrees with the staged tree or evidence files')
    }
  }
  check(value)
  const mutations = [
    receipt => receipt.children.pop(),
    receipt => { receipt.cordisTree = '0'.repeat(40) },
    receipt => { receipt.addon.authority = 'unknown' },
    receipt => { receipt.addon.sha256 = '0'.repeat(64) },
    receipt => { receipt.children[0].logSha256 = '0'.repeat(64) },
    receipt => { delete receipt.children.find(child => child.ticket === 'T073').receiptSha256 },
    receipt => { receipt.composition.rows[0].phase = 'invented-phase' },
    receipt => { receipt.composition.counts.disabled = 1 },
    receipt => {
      const other = receipt.composition.inventoryAuthority === 'historical' ? 'fixed-path-v1' : 'historical'
      for (const child of receipt.children.filter(child => ['T062', 'T065'].includes(child.ticket))) {
        Object.assign(child, authorities.get(other), { inventoryAuthority: other })
      }
    },
    receipt => {
      const other = receipt.composition.inventoryAuthority === 'historical' ? 'fixed-path-v1' : 'historical'
      for (const record of [receipt.composition, ...receipt.children.filter(child => ['T062', 'T065'].includes(child.ticket))]) {
        record.inventoryAuthority = other
      }
    },
    ...['outputSha256', 'reportSha256', 'artifactSha256'].flatMap(key => [
      receipt => { receipt.children.find(child => child.ticket === 'T062')[key] = '0'.repeat(64) },
      receipt => { receipt.composition[key] = '0'.repeat(64) },
    ]),
    receipt => { delete receipt.children.find(child => child.ticket === 'T062').inventoryAuthority },
    receipt => { receipt.children.find(child => child.ticket === 'T065').inventoryAuthority = 'unknown' },
    receipt => { receipt.children[0].exitStatus = 1 },
    receipt => { receipt.children[0].verifier = receipt.children[1].verifier },
    receipt => { receipt.children[0].verifierSha256 = receipt.children[1].verifierSha256 },
    receipt => { receipt.composition.inventorySha256 = '0'.repeat(64) },
    receipt => { receipt.composition.rows[0].id = 'decoy-row' },
    receipt => { receipt.composition.rows[0].package = 'decoy-package' },
    receipt => receipt.composition.rows.pop(),
    receipt => { receipt.composition.rows[1].id = receipt.composition.rows[0].id },
    receipt => { delete receipt.composition.rows[0].phase },
    receipt => { receipt.composition.rows.find(row => row.state !== 'active').diagnostic = '' },
    receipt => { receipt.composition.counts.active += 1 },
    receipt => { receipt.composition.restart.oldGenerationProbesWithdrawn = 0 },
    receipt => { delete receipt.composition.restart.oldGenerationProbesWithdrawn },
    receipt => { delete receipt.composition.restart.newGenerationProbesUsable },
    receipt => { receipt.composition.restart.fiberIdentityContinuous = false },
    receipt => { receipt.composition.restart.allocatedInstanceIds[0] = receipt.composition.restart.closedInstanceIds[0] },
    receipt => { receipt.composition.shutdown.actor.instances = 1 },
    receipt => { receipt.composition.browser = { passed: false, exitCode: 1 } },
    receipt => { delete receipt.composition.browser },
    receipt => { receipt.composition.restart.closedInstanceIds[0] = receipt.composition.restart.newRoutedInstanceId + 1 },
    receipt => { receipt.composition.restart.allocatedInstanceIds.push(receipt.composition.restart.newRoutedInstanceId + 1) },
    ...ledgerNames.flatMap(name => [
      receipt => { delete receipt.composition.shutdown.preDropDomainLedger[name] },
      receipt => { receipt.composition.shutdown.preDropDomainLedger[name] = 1 },
      receipt => { receipt.composition.shutdown.preDropDomainLedger[name] = null },
    ]),
  ]
  for (const mutate of mutations) {
    const decoy = structuredClone(value)
    mutate(decoy)
    let refused = false
    try { check(decoy) } catch { refused = true }
    if (!refused) throw new Error(`T082 validator accepted mutation ${createHash('sha256').update(JSON.stringify(decoy)).digest('hex')}`)
  }
} else {
  throw new Error('usage: test-t082-stage-receipt.mjs capture-tree | build <receipt.json> <evidence-dir> <revision> | verify <receipt.json> <evidence-dir> | verify-composition <composition.json>')
}
