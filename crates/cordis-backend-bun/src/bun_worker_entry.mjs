import { parentPort, workerData } from 'node:worker_threads'
import { startBunWorker } from './bun_worker_runtime.mjs'

await startBunWorker(workerData, parentPort)
