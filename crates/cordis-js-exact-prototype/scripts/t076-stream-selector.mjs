export const SESSION_STREAM_SELECTOR_ID = 'received/same-socket/exact-session-stream/v1'

/**
 * Select evidence from one exact session/follow stream on one physical mux.
 * Callers must pass the complete same-socket received-frame candidate set.
 */
export function selectSessionStreamFrames(frames, { socketRequestId, streamId }) {
  return frames.filter(frame => frame.direction === 'received'
    && frame.requestId === socketRequestId
    && frame.value?.streamId === streamId)
}
