const { parentPort } = require('node:worker_threads')
parentPort.postMessage(process.pid)
for (;;) {}
