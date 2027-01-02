export async function malformedMapFailure() {
  await Promise.resolve()
  throw new Error('malformed source map', { cause: { tag: 'malformed' } })
}
