import { Buffer } from 'node:buffer'

function assertNonNegativeSafeInteger(name, value, max) {
  if (typeof value !== 'number' || !Number.isSafeInteger(value) || value < 0 || (max !== undefined && value > max)) {
    const error = new RangeError(`The value of "${name}" is out of range. Received ${String(value)}`)
    error.code = 'ERR_OUT_OF_RANGE'
    throw error
  }
}

function normalizePosition(position) {
  if (position === undefined || position === null || position === -1) return -1
  assertNonNegativeSafeInteger('position', position)
  return position
}

function bufferRequest(value, args) {
  if (!ArrayBuffer.isView(value)) {
    const error = new TypeError('The "buffer" argument must be an instance of Buffer, TypedArray, or DataView')
    error.code = 'ERR_INVALID_ARG_TYPE'
    throw error
  }
  const options = args[0] !== null && typeof args[0] === 'object' ? args[0] : undefined
  const offset = options?.offset ?? (args[0] !== undefined && options === undefined ? args[0] : 0)
  assertNonNegativeSafeInteger('offset', offset, value.byteLength)
  const defaultLength = value.byteLength - offset
  const length = options?.length ?? (args[1] !== undefined && options === undefined ? args[1] : defaultLength)
  assertNonNegativeSafeInteger('length', length, defaultLength)
  const rawPosition = options ? options.position : (args.length > 3 ? args[2] : undefined)
  const position = normalizePosition(rawPosition)
  const view = Buffer.from(value.buffer, value.byteOffset, value.byteLength)
  return { bytes: view.subarray(offset, offset + length), position }
}

function stringRequest(value, args) {
  const options = args[0] !== null && typeof args[0] === 'object' ? args[0] : undefined
  let rawPosition = options ? options.position : undefined
  let encoding = options?.encoding ?? 'utf8'
  if (options === undefined && args.length > 1 && args[0] !== undefined && typeof args[0] !== 'string') {
    rawPosition = args[0]
  }
  if (typeof args[0] === 'string') encoding = args[0]
  if (typeof args[1] === 'string') encoding = args[1]
  const position = normalizePosition(rawPosition)
  return { bytes: Buffer.from(value, encoding), position }
}

export function writeOwnedNativeDescriptor(write, owner, value, args) {
  const callback = args.at(-1)
  void (async () => {
    const request = typeof value === 'string' ? stringRequest(value, args) : bufferRequest(value, args)
    return await write(owner, request.bytes, BigInt(request.position))
  })().then(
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
  let hasAdmissionError = false
  let admissionError
  try {
    owner = descriptors.open(fd)
  } catch (error) {
    hasAdmissionError = true
    admissionError = error
  }
  const close = () => {
    const admitted = owner
    owner = undefined
    if (admitted !== undefined) return descriptors.close(admitted)
  }
  const closeBestEffort = () => {
    try {
      void Promise.resolve(close()).catch(() => {})
    } catch {}
  }
  try {
    return original.call(receiver, fd, value, ...args.slice(0, -1), (error, written, returned) => {
      if (error?.code !== 'EBADF') {
        closeBestEffort()
        callback(error, written, returned)
        return
      }
      if (hasAdmissionError || owner === undefined) {
        closeBestEffort()
        callback(admissionError?.code === 'EBADF' ? error : (admissionError ?? error), 0, value)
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
    closeBestEffort()
    throw error
  }
}
