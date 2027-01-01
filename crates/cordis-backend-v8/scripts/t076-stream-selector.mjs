export const SESSION_STREAM_SELECTOR_ID = 'received/same-socket/exact-session-stream/v1'

/**
 * Select evidence from one exact session/follow stream on one physical mux.
 * Pass the complete candidate set so decoy frames can be accounted for.
 */
export function selectSessionStreamFrames(frames, { socketRequestId, streamId }) {
  if (typeof socketRequestId !== 'string' || !socketRequestId || typeof streamId !== 'string' || !streamId) {
    throw new TypeError('session stream selection requires socket and stream identities')
  }
  return frames.filter(frame => frame.direction === 'received'
    && frame.requestId === socketRequestId
    && frame.value?.streamId === streamId)
}
