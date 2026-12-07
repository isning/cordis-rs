import { Worker } from 'node:worker_threads'

const worker = new Worker(new URL('./embedded-worker-spin.cjs', import.meta.url))
const pid = await new Promise((resolve, reject) => {
  worker.once('message', resolve)
  worker.once('error', reject)
  worker.once('exit', code => reject(new Error(`worker exited before checkpoint: ${code}`)))
})
if (pid !== process.pid) throw new Error('expected an in-process Worker')
globalThis.workerToInterrupt = worker

globalThis.stopEmbeddedWorker = async expected => {
  const code = await worker.terminate()
  if (code !== expected) throw new Error(`unexpected Worker exit code: ${code}`)
  return code
}

const peer = new Worker(new URL('./embedded-worker-peer.cjs', import.meta.url))
globalThis.pingEmbeddedPeer = value => new Promise((resolve, reject) => {
  peer.once('message', resolve)
  peer.once('error', reject)
  peer.postMessage(value)
})
globalThis.stopEmbeddedPeer = () => peer.terminate()
