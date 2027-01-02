import { readFile, writeFile } from 'node:fs/promises'

const [baselineFile, officialFile, probeFile, outputFile] = process.argv.slice(2)
if (!outputFile) throw new Error('usage: node generate-deviation.mjs MATRIX OFFICIAL PROBE OUTPUT')
const baseline = JSON.parse(await readFile(baselineFile, 'utf8'))
const official = JSON.parse(await readFile(officialFile, 'utf8'))
const probe = JSON.parse(await readFile(probeFile, 'utf8'))
for (const input of [official, probe]) {
  for (const scenario of ['context', 'modules']) {
    const value = input.trace?.[scenario]
    if (!value || typeof value !== 'object' || Array.isArray(value) || Object.keys(value).length === 0) {
      throw new Error(`missing ${scenario} trace evidence`)
    }
  }
}
if (JSON.stringify(official.trace) !== JSON.stringify(probe.trace)) throw new Error('official and compatibility traces differ')

const exercised = new Set(['R005', ...Array.from({ length: 11 }, (_, index) => `R${String(84 + index).padStart(3, '0')}`)])
const rows = baseline.rows.map(row => {
  if (row.compatibility === 'documented-exclusion') {
    return { ...row, result: { status: 'documented-exclusion', exact: null, evidence: row.sourceEvidence } }
  }
  if (exercised.has(row.id)) {
    const reason = row.id === 'R093'
      ? 'The unchanged trace passes, but arbitrary runtime-named intercept configuration has no public language-neutral Cordis-rs seam.'
      : 'The unchanged context fixture trace passes, but the row is broader than this single scenario and the complete public shape is not implemented.'
    return { ...row, result: { status: 'differential-subset-pass-not-exact', exact: false, evidence: 'official-selected-trace.json + performance.json', reason } }
  }
  return { ...row, result: { status: 'not-executed', exact: false, evidence: null, reason: 'No Compatibility Domain implementation or differential fixture result in this prototype.' } }
})
const mandatory = rows.filter(row => row.compatibility === 'mandatory-exact')
const output = {
  schemaVersion: 1,
  profile: 'cordis-js-4rc13-exact',
  publishable: false,
  baselines: {
    cordisRs: { commit: 'cd540033487f62c1b574bffd39befb717afb8a35', prototypeParent: '5693c79b1c22b6a521028910cf45c548ebe8ed85' },
    cordisJs: baseline.baselines.cordis,
    loaderJs: baseline.baselines.loader,
    denoCore: '0.413.0',
  },
  summary: {
    totalRows: rows.length,
    mandatoryRows: mandatory.length,
    exactPassed: mandatory.filter(row => row.result.exact === true).length,
    subsetTracePassedNotExact: mandatory.filter(row => row.result.status === 'differential-subset-pass-not-exact').length,
    notExecuted: mandatory.filter(row => row.result.status === 'not-executed').length,
    documentedExclusions: rows.filter(row => row.compatibility === 'documented-exclusion').length,
    officialTraceEqualsCompatibilityTrace: true,
    allImplementedLeakCountersZero: probe.allImplementedLeakCountersZero,
  },
  stopCondition: {
    reached: true,
    category: 'missing-public-core-seam',
    behavior: 'Context.provide(name, arbitraryJsValue) and the dependent dynamic Service identity/convergence surface',
    evidence: 'cordis_core::Service::NAME is an associated static constant and ServiceStore is private; implementing runtime JS service names now would require private core access or a second JS authority.',
    prohibitedAlternatives: ['private ServiceStore rows/locks', 'shadow JavaScript service table'],
    requiredReview: 'Design a public language-neutral dynamic Service occurrence/lookup seam owned by the core before continuing the exact profile.',
  },
  additionalCoverage: {
    esmGraph: { status: 'differential-pass', observables: ['cyclic import', 'top-level await', 'dynamic import', 'module singleton identity'] },
    environment: 'minimal-ecmascript',
  },
  rows,
}
await writeFile(outputFile, `${JSON.stringify(output, null, 2)}\n`)
