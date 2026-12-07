import assert from 'node:assert/strict'
import fs from 'node:fs'
process.argv[2]='--import'
const {validate}=await import('./verify-t110.mjs')
const receipt=JSON.parse(fs.readFileSync('target/production/T110/receipt.json'))
validate(receipt)
for (const mutate of [r=>r.results.pop(),r=>r.results[0].test='unrelated',r=>r.results[0]=structuredClone(r.results[1]),r=>r.results[0].log+='tampered',r=>r.mutations.pop(),r=>{delete r.inputs[Object.keys(r.inputs)[0]]},r=>r.terminalFacts.pop(),r=>r.assertions[0].status='fail',r=>r.terminal='incomplete',r=>r.status='fail']) {
  const copy=structuredClone(receipt);mutate(copy);assert.throws(()=>validate(copy))
}
console.log('T110 deletion, equal-cardinality substitution, duplicate, digest and terminal controls pass')
