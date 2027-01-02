import { execFileSync } from 'node:child_process'
import { mkdir, mkdtemp, readFile, realpath, writeFile } from 'node:fs/promises'
import { join, resolve } from 'node:path'
import { isDeepStrictEqual } from 'node:util'
import { assertAuditedCases, assertEvidenceTree } from './conformance-authority.mjs'
import { canonicalCompiler, sha256 } from './interop-conformance-evidence.mjs'
import { replayWasmAllocation } from './wasm-allocation-evidence.mjs'

const evidenceRoot = 'target/conformance'

export async function verifyP5Cases(root, semantic, record = () => {}) {
  const sourceTree = assertEvidenceTree(root)
  await assertAuditedCases(root, semantic)
  const { env } = await canonicalCompiler(root)
  const manifest = JSON.parse(await readFile(resolve(root, 'scripts/fault-conformance-cases.json'), 'utf8'))
  await mkdir(resolve(root, evidenceRoot), { recursive: true })
  const directory = await mkdtemp(join(root, evidenceRoot, 'p5-'))
  const result = execFileSync(process.execPath, ['scripts/verify-fault-legacy.mjs'], {
    cwd: root, env, encoding: 'utf8',
  })
  const logPath = join(directory, 'aggregate.log')
  await writeFile(logPath, result, { flag: 'wx' })
  const receipts = [...result.matchAll(/^CORDIS_FAULT_RECEIPT=(target\/t107-[a-zA-Z0-9]+\/receipt\.json)$/gm)]
  if (receipts.length !== 1) throw new Error('P5 aggregate did not produce one receipt')
  const [, relativeReceipt] = receipts[0]
  const readEvidence = async path => {
    const absolute = resolve(root, path)
    if (await realpath(absolute) !== absolute) throw new Error('P5 aggregate evidence path was redirected')
    return readFile(absolute)
  }
  const receiptBytes = await readEvidence(relativeReceipt)
  const receipt = JSON.parse(receiptBytes)
  if (receipt.ticket !== 107 || !Array.isArray(receipt.evidence)
      || !isDeepStrictEqual(receipt.evidence.map(({ log, sha256, exactRuns, ...suite }) => suite), manifest)) {
    throw new Error('P5 aggregate suite inventory differs from its reviewed manifest')
  }
  for (const { log, sha256: expectedHash } of [
    receipt.supervision,
    ...receipt.evidence.filter(item => item.log),
    ...receipt.evidence.flatMap(item => item.exactRuns ?? []),
  ]) {
    if (!/^target\/t107-(?:supervisor-)?[a-zA-Z0-9]+\/[^/]+\.log$/.test(log)
        || sha256(await readEvidence(log)) !== expectedHash) {
      throw new Error('P5 aggregate has an invalid evidence log')
    }
  }
  const rows = semantic.cases.filter(({ requirementId }) => requirementId === 'P5')
  if (rows.length !== 3 || rows.some(({ testName }) =>
    !manifest.some(({ tests }) => tests.includes(testName)))) {
    throw new Error('P5 case-to-owner mapping is incomplete')
  }
  const wasmAllocation = await replayWasmAllocation(root, directory, sourceTree)
  assertEvidenceTree(root, sourceTree)
  await writeFile(join(directory, 'receipt.json'), JSON.stringify({
    sourceTree, receipt: relativeReceipt, receiptSha256: sha256(receiptBytes),
    logSha256: sha256(result), wasmAllocation, cases: rows.map(({ id }) => id),
  }, null, 2) + '\n', { flag: 'wx' })
  console.log(`Verified P5 aggregate evidence at ${directory}`)
  const cases = rows.map(({ id }) => `requirement/${id}`)
  record(cases, [join(directory, 'receipt.json'), logPath, relativeReceipt,
    wasmAllocation.executable, ...Object.keys(wasmAllocation.files).map(name => join(wasmAllocation.directory, name)),
    receipt.supervision.log, ...receipt.evidence.flatMap(({ log, exactRuns }) =>
      [...(log ? [log] : []), ...(exactRuns ?? []).map(run => run.log)])])
  return cases
}
