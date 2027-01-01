import { readFile, realpath } from 'node:fs/promises'
import { resolve, sep } from 'node:path'

export async function readOfficialFixture(root, name) {
  const path = resolve(root, name)
  if (!path.startsWith(root + sep)) throw new Error(`official fixture escaped its checkout: ${name}`)
  const resolved = await realpath(path)
  if (!resolved.startsWith(root + sep)) throw new Error(`official fixture escaped its checkout: ${name}`)
  return readFile(resolved)
}
