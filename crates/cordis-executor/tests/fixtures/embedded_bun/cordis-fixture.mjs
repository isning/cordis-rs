import { Worker } from 'node:worker_threads'

const worker = new Worker(new URL('./cordis-worker.mjs', import.meta.url), {
  workerData: { readService: __HOST_SERVICE_PTR__, register: __HOST_REGISTER_PTR__ },
})
let pending
let terminal
function finish(error) {
  terminal ??= error
  pending?.reject(error)
  pending = undefined
}
worker.on('error', finish)
worker.on('exit', code => finish(new Error(`Cordis Worker exited: ${code}`)))
worker.on('message', ({ value, error }) => {
  if (!pending) return
  const { resolve, reject } = pending
  pending = undefined
  if (error) reject(new Error(error))
  else resolve(value)
})

function callWorker(command) {
  if (terminal) return Promise.reject(terminal)
  if (pending) return Promise.reject(new Error('Cordis Worker has a pending claim'))
  return new Promise((resolve, reject) => {
    pending = { resolve, reject }
    try {
      worker.postMessage(command)
    } catch (error) {
      pending = undefined
      reject(error)
    }
  })
}
let retirements = 0
let activeProjection = 0
globalThis.probeCordisActiveProjection = () => activeProjection
globalThis.probeCordisRetirementCount = () => retirements
globalThis.probeCordisReadService = id => callWorker({ action: 'read', id })
globalThis.probeCordisActivate = async (id, payload) => {
  const status = await callWorker({ action: 'activate', id, definition: JSON.parse(payload) })
  if (status === 0) activeProjection = id
  return status
}
globalThis.probeCordisRetire = async id => {
  const status = await callWorker({ action: 'retire', id })
  if (status === 0) retirements++
  return status
}
globalThis.probeCordisStopWorker = () => worker.terminate()

globalThis.probeCordisReadFromPeer = async id => {
  const peer = new Worker(new URL('./cordis-worker.mjs', import.meta.url), {
    workerData: { readService: __HOST_SERVICE_PTR__ },
  })
  try {
    return await new Promise((resolve, reject) => {
      peer.once('error', reject)
      peer.once('exit', code => reject(new Error(`Cordis peer Worker exited before reading: ${code}`)))
      peer.once('message', ({ value, error }) => error ? reject(new Error(error)) : resolve(value))
      peer.postMessage({ action: 'read', id })
    })
  } finally {
    await peer.terminate()
  }
}
