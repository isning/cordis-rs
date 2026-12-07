import { Buffer } from 'node:buffer'

function bufferRequest(value, args) {
  const options = args[0] !== null && typeof args[0] === 'object' ? args[0] : undefined
  const offset = options?.offset ?? (typeof args[0] === 'number' ? args[0] : 0)
  const length = options?.length ?? (typeof args[1] === 'number' ? args[1] : value.byteLength - offset)
  const position = options?.position ?? (typeof args[2] === 'number' ? args[2] : -1)
  const view = Buffer.from(value.buffer, value.byteOffset, value.byteLength)
  return { bytes: view.subarray(offset, offset + length), position }
}

function stringRequest(value, args) {
  const options = args[0] !== null && typeof args[0] === 'object' ? args[0] : undefined
  let position = options?.position ?? -1
  let encoding = options?.encoding ?? 'utf8'
  if (typeof args[0] === 'number') position = args[0]
  if (typeof args[0] === 'string') encoding = args[0]
  if (typeof args[1] === 'string') encoding = args[1]
  return { bytes: Buffer.from(value, encoding), position }
}

export function writeOwnedNativeDescriptor(write, owner, value, args) {
  const callback = args.at(-1)
  const request = typeof value === 'string' ? stringRequest(value, args) : bufferRequest(value, args)
  void write(owner, request.bytes, BigInt(request.position)).then(
    written => callback(null, written, value),
    error => callback(error, 0, value),
  )
}

/** Preserve Node's write overloads while adding one native-descriptor fallback. */
export function writeWithNativeDescriptor(original, descriptors, receiver, fd, value, ...args) {
  const callback = args.at(-1)
  if (typeof callback !== 'function') return original.call(receiver, fd, value, ...args)
  // The callback may run after the addon closes and reuses fd.
  let owner
  let admissionError
  try {
    owner = descriptors.open(fd)
  } catch (error) {
    admissionError = error
  }
  const close = () => {
    const admitted = owner
    owner = undefined
    if (admitted !== undefined) return descriptors.close(admitted)
  }
  try {
    return original.call(receiver, fd, value, ...args.slice(0, -1), (error, written, returned) => {
      if (error?.code !== 'EBADF') {
        void close()
        callback(error, written, returned)
        return
      }
      if (admissionError) {
        callback(admissionError.code === 'EBADF' ? error : admissionError, 0, value)
        return
      }
      const fallback = async () => {
        try {
          const request = typeof value === 'string' ? stringRequest(value, args) : bufferRequest(value, args)
          return await descriptors.write(owner, request.bytes, BigInt(request.position))
        } finally {
          await close()
        }
      }
      void fallback().then(
        written => callback(null, written, value),
        nativeError => callback(nativeError, 0, value),
      )
    })
  } catch (error) {
    void close()
    throw error
  }
}
