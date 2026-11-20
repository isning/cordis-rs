import { writeFile } from 'node:fs/promises'

export const inject = ['connection', 'webServer']

export async function apply(ctx, config = {}) {
  if (typeof config.outputPath !== 'string' || config.outputPath.length === 0) {
    throw new TypeError('connection observer requires outputPath')
  }
  const target = new URL('/connect?interactions=answer', ctx.webServer.getOrigin())
  const authenticated = ctx.connection.authenticatedUrl(target.href)
  await writeFile(config.outputPath, authenticated, { encoding: 'utf8', mode: 0o600 })
}

export default apply
