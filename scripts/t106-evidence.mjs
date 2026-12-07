export const terminalFacts = [
  'T106 overlap manual-remove-paused cleanup-observed',
  'T106 overlap cleanup-paused manual-remove-refused',
  'T106 overlap registration-committed close-observed',
  'T106 overlap close-committed registration-refused',
  'T106 overlap removal terminal cleanup=1 stale_callbacks=0 owned_fibers=0',
  'T106 overlap registration terminal cleanup=1 stale_callbacks=0 owned_fibers=0',
  'T106 terminal cleanup=1 owned_fibers=0',
  'T106 terminal stale_callbacks=0',
  'T106 terminal refused_callbacks=0',
]
export const mutationFacts = ['T106 mutation rejected: once responder', 'T106 mutation rejected: once mapper', 'T106 mutation rejected: once around', 'T106 mutation rejected: second Next consumption E0382', 'T106 mutations rejected=4']
export function validateFacts(log) {
  const lines = new Set(log.split(/\r?\n/))
  for (const fact of [...terminalFacts, ...mutationFacts]) {
    if (!lines.has(fact)) throw new Error(`missing T106 evidence: ${fact}`)
  }
}
