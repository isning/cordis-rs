import 'cordis'
import { withFileLock, writeFileAtomic } from '@deepseek-ai/dsh-atomic-write'
import { readFile } from 'node:fs/promises'

export const name = 't058-atomic-caller'
export const inject = []
export async function apply() {
  const path = Deno.core.ops.op_t058_acceptance_path()
  await withFileLock(path, async () => writeFileAtomic(path, 'value: 58\n', { mode: 0o600 }))
  const value = await readFile(path, 'utf8')
  globalThis.__cordisPackageServiceProbe = () => ({ value })
}
