export async function missingMapFailure() {
  await Promise.resolve()
  throw new Error('missing source map', { cause: { tag: 'missing' } })
}
