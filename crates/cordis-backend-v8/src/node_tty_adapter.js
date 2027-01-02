/** Preserve Node's tty.ReadStream constructor/prototype contract around native descriptors. */
export function createNativeDescriptorReadStream({
  ReadStream,
  Duplex,
  Buffer,
  isTerminal,
  open,
  read,
  write,
  setRawMode,
  close,
}) {
  class NativeDescriptorReadStream extends Duplex {
    #admittedFd
    #reader

    constructor(fd, options = {}) {
      super({ ...options, autoDestroy: true })
      this.#admittedFd = fd
      this.fd = fd
      this.isRaw = false
      this.isTTY = true
      this.#reader = open(fd)
      this._readingNativeDescriptor = false
      this._nativeRead = undefined
    }

    _read(size) {
      if (this._readingNativeDescriptor) return
      this._readingNativeDescriptor = true
      const operation = (async () => {
        try {
          while (!this.destroyed) {
            const bytes = await read(this.#reader, Math.max(size, 4096))
            if (bytes.byteLength === 0) {
              this.push(null)
              return
            }
            if (!this.push(Buffer.from(bytes))) return
          }
        } catch (error) {
          if (this.destroyed) return
          if (error?.code === 'EIO' || error?.code === 'EBADF') this.push(null)
          else this.destroy(error)
        } finally {
          this._readingNativeDescriptor = false
        }
      })()
      this._nativeRead = operation
      void operation.finally(() => {
        if (this._nativeRead === operation) this._nativeRead = undefined
      })
    }

    setRawMode(mode) {
      const raw = Boolean(mode)
      if (typeof setRawMode === 'function') {
        setRawMode(this.#reader, raw)
      }
      this.isRaw = raw
      return this
    }

    _write(chunk, _encoding, callback) {
      try {
        const bytes = Buffer.from(chunk)
        void Promise.resolve(write(this.#reader, bytes, -1n)).then(written => {
          if (written !== bytes.byteLength) {
            callback(new Error(`native descriptor write completed ${written}/${bytes.byteLength} bytes`))
          } else {
            callback(null)
          }
        }, callback)
      } catch (error) {
        callback(error)
      }
    }

    ref() {
      return this
    }

    unref() {
      return this
    }

    _destroy(error, callback) {
      const pending = this._nativeRead
      const closing = (async () => close(this.#reader, this.#admittedFd))()
      void Promise.allSettled([closing, ...(pending === undefined ? [] : [pending])]).then(results => {
        const failures = results.filter(result => result.status === 'rejected').map(result => result.reason)
        if (error !== null) failures.unshift(error)
        if (failures.length === 0) callback(null)
        else if (failures.length === 1) callback(failures[0])
        else callback(new AggregateError(failures, 'native descriptor read cleanup failed'))
      })
    }
  }

  Object.setPrototypeOf(NativeDescriptorReadStream.prototype, ReadStream.prototype)

  function NativeAwareReadStream(fd, options) {
    if (!new.target) return new NativeAwareReadStream(fd, options)
    if (isTerminal(fd)) return new NativeDescriptorReadStream(fd, options)
    return new ReadStream(fd, options)
  }
  Object.setPrototypeOf(NativeAwareReadStream, ReadStream)
  NativeAwareReadStream.prototype = ReadStream.prototype
  Object.defineProperty(ReadStream.prototype, 'constructor', {
    value: NativeAwareReadStream, writable: true, configurable: true,
  })
  Object.defineProperty(NativeDescriptorReadStream.prototype, 'constructor', {
    value: NativeAwareReadStream, writable: true, configurable: true,
  })
  return NativeAwareReadStream
}
