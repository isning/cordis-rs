export const stressCommand = ['test', '--locked', '-p', 'cordis-wasm-prototype', '--features', 'test-support',
  '--test', 't097_v8_wasm_bidirectional', '--', '--test-threads=1', '--show-output']
export const legacyStressCommand = [...stressCommand.slice(0, -1), '--nocapture']

const stressPasses = [
  'generated_v8_and_component_adapters_interoperate_both_directions',
  'v8_consumer_cancellation_leaves_admitted_wasm_work_owned_by_provider',
  'wasm_consumer_cancellation_leaves_admitted_v8_work_owned_by_provider',
].map(name => `test ${name} ... ok`)
const v8Counters = ['v8Instances', 'v8Callbacks', 'v8Registrations', 'v8ForeignContexts', 'v8IsolateHandles', 'v8Threads']
const wasmCounters = ['stores', 'instances', 'futures', 'streams', 'handles', 'resources', 'waterfallSuspensions']

export function readStressOutcome(log, cycle, { legacy = false } = {}) {
  const marker = legacy ? /T097_RECEIPT=(\{.*\})$/gm : /^T097_RECEIPT=(\{.*\})$/gm
  const receipts = [...log.matchAll(marker)]
  const outcomes = log.split(/\r?\n/).filter(line => /^test \S+ \.\.\./.test(line)).sort()
  if (!/^test result: ok\. 3 passed; 0 failed; 0 ignored;/m.test(log) || receipts.length !== 1
      || (!legacy && JSON.stringify(outcomes) !== JSON.stringify(stressPasses))) {
    throw new Error(`T113 cycle ${cycle} did not complete all owners with a unique receipt`)
  }
  const { ticket: stressTicket, terminal, loaderShutdowns, eventStore, forward, reverse } = JSON.parse(receipts[0][1])
  if (stressTicket !== 'T097' || terminal.fibers !== 1 || terminal.services !== 0 || terminal.v8Actor !== 'closed'
      || !v8Counters.every(key => terminal[key] === 0)
      || !wasmCounters.every(key => terminal.wasm[key] === 0)
      || eventStore.terminalQuery !== 'miss'
      || forward.staleOccurrence !== 'portable:stale-occurrence'
      || reverse.staleOccurrence.kind !== 'staleOccurrence'
      || loaderShutdowns.length !== 13 || new Set(loaderShutdowns.map(row => row.occurrence)).size !== 13
      || !loaderShutdowns.every(row => row.claim === 'won' && row.finalState === 'disposed' && row.cleanupFailures === 0)) {
    throw new Error(`T113 cycle ${cycle} lacked exact terminal evidence`)
  }
  return receipts[0][1]
}
