import { mkdir, realpath, symlink } from 'node:fs/promises'
import { join } from 'node:path'

export async function linkOfficialCordis(officialPackage, workRoot) {
  const official = await realpath(officialPackage)
  const modules = join(workRoot, 'node_modules')
  const linked = join(modules, 'cordis')
  await mkdir(modules, { recursive: true })
  try {
    await symlink(official, linked, 'dir')
  } catch (error) {
    if (error.code !== 'EEXIST') throw error
    if (await realpath(linked) !== official) throw new Error('oracle work directory has a different Cordis package')
  }
}
