import assert from 'node:assert/strict'
import { SESSION_STREAM_SELECTOR_ID, selectSessionStreamFrames } from './t076-stream-selector.mjs'

const socketRequestId = 'mux-1'
const streamId = 'session-follow-1'
const decoyStreamId = 'session-follow-decoy'
const candidates = [
  { direction: 'sent', requestId: socketRequestId,
    value: { type: 'item', streamId, value: { type: 'text-delta', text: 'sent-frame' } } },
  { direction: 'received', requestId: socketRequestId,
    value: { type: 'item', streamId, value: { type: 'text-delta', text: 'target' } } },
  { direction: 'received', requestId: socketRequestId,
    value: { type: 'item', streamId: decoyStreamId, value: { type: 'text-delta', text: 'decoy' } } },
  { direction: 'received', requestId: 'mux-other',
    value: { type: 'item', streamId, value: { type: 'text-delta', text: 'other-socket' } } },
]

const candidateDecoys = candidates.filter(frame => frame.value?.streamId === decoyStreamId)
assert.equal(candidateDecoys.length, 1, 'deleting the same-socket decoy invalidates the evidence')
const selected = selectSessionStreamFrames(candidates, { socketRequestId, streamId })
assert.deepEqual(selected.map(frame => frame.value.value.text), ['target'],
  'removing exact socket/stream filtering admits decoy evidence')
assert.equal(selected.filter(frame => frame.value?.streamId === decoyStreamId).length, 0)
assert.equal(SESSION_STREAM_SELECTOR_ID, 'received/same-socket/exact-session-stream/v1')

for (const identity of [{ socketRequestId }, { streamId }, { socketRequestId, streamId: '' }]) {
  assert.throws(() => selectSessionStreamFrames([{ direction: 'received', value: {} }], identity),
    /requires socket and stream identities/)
}
