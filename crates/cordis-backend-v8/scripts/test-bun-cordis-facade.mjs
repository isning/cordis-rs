import assert from 'node:assert/strict'
import { Worker } from 'node:worker_threads'
import { installBunController } from '../src/bun_worker_controller.mjs'

globalThis.verifyCordisBunFacade = async () => {
  const worker = new Worker(new URL('./bun-cordis-facade-worker.mjs', import.meta.url))
  try {
    return await new Promise((resolve, reject) => {
      worker.once('message', resolve)
      worker.once('error', reject)
      worker.once('exit', code => reject(new Error(`Bun facade Worker exited before replying: ${code}`)))
    })
  } finally {
    await worker.terminate()
  }
}
if (import.meta.main) assert.equal(await globalThis.verifyCordisBunFacade(), 0)

const probe = installBunController(new URL('./bun-cordis-facade-worker.mjs', import.meta.url))
globalThis.officialBunWebPort = () => probe('official-web-port')
globalThis.verifyOfficialBunModules = () => probe('official-modules')
