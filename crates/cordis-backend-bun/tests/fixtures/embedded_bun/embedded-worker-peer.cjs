const { parentPort } = require('node:worker_threads')
parentPort.on('message', value => parentPort.postMessage(value + 1))
