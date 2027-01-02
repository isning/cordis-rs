import { parentPort, workerData } from 'node:worker_threads'
import { CFunction } from 'bun:ffi'

if (workerData.register !== undefined) {
  const register = new CFunction({ ptr: workerData.register, args: [], returns: 'i32' })
  if (register() !== 0) throw new Error('Cordis Worker authority already bound')
}
const readService = new CFunction({ ptr: workerData.readService, args: ['i32'], returns: 'i32' })
const cleanups = new Map()

async function dispatch({ action, id, definition }) {
  switch (action) {
    case 'read':
      return readService(id)
    case 'activate': {
      if (cleanups.has(id)) throw new Error('generation already exists')
      const effects = []
      cleanups.set(id, effects)
      const plugin = await import(definition.module)
      await plugin.apply({
        readService: () => readService(id),
        effect: cleanup => effects.push(cleanup),
      }, definition.config)
      return 0
    }
    case 'retire': {
      const effects = cleanups.get(id)
      if (!effects) throw new Error('generation missing during retirement')
      cleanups.delete(id)
      if (readService(id) !== -1) throw new Error('retiring projection still live')
      for (const cleanup of effects.reverse()) await cleanup()
      return 0
    }
    default:
      throw new Error('unrecognized Worker operation')
  }
}

parentPort.on('message', async command => {
  try {
    parentPort.postMessage({ value: await dispatch(command) })
  } catch (error) {
    parentPort.postMessage({ error: String(error) })
  }
})
