import { writeFile } from 'node:fs/promises'

export const inject = ['connection', 'webServer']

export async function apply(ctx, config = {}) {
  if (typeof config.outputPath !== 'string' || config.outputPath.length === 0) {
    throw new TypeError('browser URL observer requires outputPath')
  }
  const root = new URL('/', ctx.webServer.getOrigin())
  await writeFile(config.outputPath, ctx.connection.authenticatedUrl(root.href), {
    encoding: 'utf8',
    flag: 'wx',
    mode: 0o600,
  })
}

export default apply
