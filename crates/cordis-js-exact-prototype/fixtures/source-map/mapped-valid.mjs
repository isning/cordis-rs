export async function mappedFailure() {
  await Promise.resolve()
  throw new Error('mapped async rejection', { cause: { tag: 'mapped' } })
}
