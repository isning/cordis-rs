import assert from 'node:assert/strict'
import { Buffer } from 'node:buffer'
import stream from 'node:stream'
import tty from 'node:tty'
import { writeWithNativeDescriptor } from '../src/node_write_adapter.js'
import { createNativeDescriptorReadStream } from '../src/node_tty_adapter.js'

const ebadf = Object.assign(new Error('bad descriptor'), { code: 'EBADF' })
const typed = new Uint8Array([97, 98, 99, 100, 101, 102])
const dataView = new DataView(Uint8Array.from([97, 98, 99, 100, 101, 102]).buffer, 1, 4)
const cases = [
  { name: 'buffer defaults', value: Buffer.from('abcdef'), args: [], bytes: 'abcdef', position: -1n },
  { name: 'buffer offset', value: Buffer.from('abcdef'), args: [2], bytes: 'cdef', position: -1n },
  { name: 'buffer range', value: Buffer.from('abcdef'), args: [1, 3], bytes: 'bcd', position: -1n },
  { name: 'buffer position', value: Buffer.from('abcdef'), args: [1, 3, 9], bytes: 'bcd', position: 9n },
  { name: 'buffer options', value: Buffer.from('abcdef'), args: [{ offset: 2, length: 2, position: 5 }], bytes: 'cd', position: 5n },
  { name: 'typed array range', value: typed, args: [1, 3, 9], bytes: 'bcd', position: 9n },
  { name: 'typed array options', value: typed, args: [{ offset: 2, length: 2, position: null }], bytes: 'cd', position: -1n },
  { name: 'data view range', value: dataView, args: [1, 2, 3], bytes: 'cd', position: 3n },
  { name: 'data view options', value: dataView, args: [{ offset: 0, length: 4, position: 8 }], bytes: 'bcde', position: 8n },
  { name: 'string defaults', value: 'hé', args: [], bytes: 'hé', position: -1n },
  { name: 'string position', value: 'hello', args: [7], bytes: 'hello', position: 7n },
  { name: 'string encoding without position', value: '6869', args: ['hex'], bytes: 'hi', position: -1n },
  { name: 'string position and encoding', value: '6869', args: [4, 'hex'], bytes: 'hi', position: 4n },
  { name: 'string options', value: '6869', args: [{ position: 6, encoding: 'hex' }], bytes: 'hi', position: 6n },
]

for (const test of cases) {
  let native
  let callback
  let settle
  const completed = new Promise(resolve => { settle = resolve })
  const returned = writeWithNativeDescriptor(
    (_fd, _value, ...args) => { args.at(-1)(ebadf, 0, test.value); return 'original-return' },
    {
      open: fd => fd + 1,
      write: (owner, bytes, position) => { native = { owner, bytes: Buffer.from(bytes), position }; return bytes.byteLength },
      close: owner => assert.equal(owner, 43),
    },
    undefined, 42, test.value, ...test.args,
    (error, written, value) => { callback = { error, written, value }; settle() },
  )
  assert.equal(returned, 'original-return', test.name)
  await completed
  assert.deepEqual(native, { owner: 43, bytes: Buffer.from(test.bytes), position: test.position }, test.name)
  assert.deepEqual(callback, { error: null, written: Buffer.byteLength(test.bytes), value: test.value }, test.name)
}

let passthrough
writeWithNativeDescriptor((_fd, value, callback) => { callback(null, 2, value) }, { open: () => 2, write: () => assert.fail('native fallback'), close: () => {} },
  undefined, 1, 'ok', (error, written, value) => { passthrough = { error, written, value } })
assert.deepEqual(passthrough, { error: null, written: 2, value: 'ok' })

const OriginalReadStream = tty.ReadStream
const closeFailure = new Error('native close failed synchronously')
let closedReader
let rejectClose = false
let releaseBackpressuredWrite
let writerJoined = false
let writeStarted
let markWriterJoined
const backpressuredWriteStarted = new Promise(resolve => { writeStarted = resolve })
const writerCompletion = new Promise(resolve => { markWriterJoined = resolve })
const PatchedReadStream = createNativeDescriptorReadStream({
  ReadStream: OriginalReadStream,
  Duplex: stream.Duplex,
  Buffer,
  isTerminal: fd => fd === 42,
  open: fd => fd + 1,
  read: async () => new Uint8Array(),
  write: (owner, bytes, _position) => new Promise(resolve => {
    assert.equal(owner, 43)
    writeStarted()
    releaseBackpressuredWrite = () => {
      writerJoined = true
      markWriterJoined()
      resolve(bytes.byteLength)
    }
  }),
  close(reader, fd) {
    assert.equal(fd, 42, 'cleanup must use the admitted descriptor number')
    if (rejectClose) throw closeFailure
    return writerCompletion.then(() => {
      assert.equal(writerJoined, true, 'stream close waited for its owned writer occurrence')
      closedReader = reader
    })
  },
})
const native = new PatchedReadStream(42)
assert(native instanceof PatchedReadStream)
assert(native instanceof OriginalReadStream)
assert.equal(native.constructor, PatchedReadStream)
assert.equal(PatchedReadStream.prototype, OriginalReadStream.prototype)
assert.equal(Object.getPrototypeOf(PatchedReadStream), OriginalReadStream)
assert.equal(native.isTTY, true)
assert.equal(native.isRaw, false)
assert.equal(native.setRawMode(true), native)
assert.equal(native.isRaw, true)
assert.equal(native.ref(), native)
assert.equal(native.unref(), native)
for (const method of ['setTimeout', 'setNoDelay', 'setKeepAlive', 'address']) {
  assert.equal(typeof native[method], 'function', `native tty preserves Socket.${method}`)
}
for (const name of Object.getOwnPropertyNames(OriginalReadStream.prototype)) {
  assert(name in native, `native tty preserves ReadStream.${name}`)
}
let writeCallbackCount = 0
native.fd = 99
native._nativeDescriptorReader = 100
native.write(Buffer.alloc(1024 * 1024, 7), error => {
  assert.ifError(error)
  writeCallbackCount += 1
})
await backpressuredWriteStarted
const closed = new Promise(resolve => native.once('close', resolve))
native.destroy()
await new Promise(resolve => setImmediate(resolve))
assert.equal(closedReader, undefined, 'destroy cannot close before the writer joins')
releaseBackpressuredWrite()
await closed
assert.equal(closedReader, 43)
assert.equal(writeCallbackCount, 1, 'write callback settles exactly once')

rejectClose = true
const failingClose = new PatchedReadStream(42)
const closeError = new Promise(resolve => failingClose.once('error', resolve))
failingClose.destroy()
assert.equal(await closeError, closeFailure)

assert.throws(() => writeWithNativeDescriptor(
  (_fd, _value, callback) => {
    assert.equal(callback, undefined)
    throw new TypeError('callback required')
  },
  { open: () => assert.fail('malformed write must not acquire a native descriptor') },
  undefined, 42, 'no callback',
), /callback required/)

console.log('native descriptor write overloads and tty.ReadStream contracts are preserved')

const originalEndpoint = []
const replacementEndpoint = []
let endpoint = originalEndpoint
let finishOriginal
let pinnedEndpoint
const fallbackCompleted = new Promise((resolve, reject) => {
  writeWithNativeDescriptor((_fd, _value, callback) => { finishOriginal = callback }, {
    open: () => { pinnedEndpoint = endpoint; return 1 },
    write: (owner, bytes) => {
      assert.equal(owner, 1)
      pinnedEndpoint.push(bytes.toString())
      return bytes.length
    },
    close: () => { pinnedEndpoint = undefined },
  }, undefined, 42, 'fallback', error => error ? reject(error) : resolve())
})
endpoint = replacementEndpoint
finishOriginal(ebadf)
await fallbackCompleted
assert.deepEqual(originalEndpoint, ['fallback'])
assert.deepEqual(replacementEndpoint, [])
assert.equal(pinnedEndpoint, undefined)
console.log('delayed EBADF writes to the admitted endpoint and releases its lease')
