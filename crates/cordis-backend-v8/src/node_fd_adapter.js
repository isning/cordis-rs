// Trusted Node addons return operating-system descriptors, while Deno's Node
// `fs` compatibility normally addresses its resource table. Preserve the
// standard path and use the host descriptor only when that path reports EBADF.
import fs from 'node:fs'
import Module from 'node:module'
import stream from 'node:stream'
import tty from 'node:tty'
import {
  op_dsh_pty_addon,
  op_dsh_pty_validate,
  op_node_os_fd_is_terminal,
  op_node_os_fd_read,
  op_node_os_fd_reader_close,
  op_node_os_fd_reader_open,
  op_node_os_fd_set_raw_mode,
  op_node_os_fd_write,
  op_node_pty_master_adopt,
} from 'ext:core/ops'
import { writeOwnedNativeDescriptor, writeWithNativeDescriptor } from 'ext:cordis_node_core_bridge/src/node_write_adapter.js'
import { createNativeDescriptorReadStream } from 'ext:cordis_node_core_bridge/src/node_tty_adapter.js'

// Embedded executors are not necessarily Node binaries. Packages that launch
// Node runner scripts need the executable selected by the host profile.
const nodeExecutable = process.env.CORDIS_JS_NODE_EXECUTABLE
if (nodeExecutable) process.execPath = nodeExecutable

const ptyMasters = new Map()
const dshPtyAddon = op_dsh_pty_addon()
const ptyAddon = dshPtyAddon ?? process.env.CORDIS_JS_NODE_PTY_ADDON
if (ptyAddon) {
  const loadNative = Module._extensions['.node']
  Module._extensions['.node'] = function (module, filename) {
    if (dshPtyAddon && filename === dshPtyAddon) op_dsh_pty_validate()
    loadNative.call(this, module, filename)
    if (filename !== ptyAddon) return
    const fork = module.exports.fork
    module.exports.fork = function (...args) {
      const terminal = Reflect.apply(fork, this, args)
      const staleOwner = ptyMasters.get(terminal.fd)
      if (staleOwner !== undefined) {
        ptyMasters.delete(terminal.fd)
        void Promise.resolve().then(() => op_node_os_fd_reader_close(staleOwner)).catch(() => {})
      }
      const owner = op_node_pty_master_adopt(terminal.fd)
      ptyMasters.set(terminal.fd, owner)
      return terminal
    }
  }
}

const write = fs.write
const nativeDescriptors = {
  open: op_node_os_fd_reader_open,
  write: op_node_os_fd_write,
  close: op_node_os_fd_reader_close,
}

fs.write = function nativeDescriptorWrite(fd, value, ...args) {
  if (typeof args.at(-1) !== 'function') return write.call(this, fd, value, ...args)
  const owner = ptyMasters.get(fd)
  if (owner !== undefined) return writeOwnedNativeDescriptor(op_node_os_fd_write, owner, value, args)
  return writeWithNativeDescriptor(write, nativeDescriptors, this, fd, value, ...args)
}

tty.ReadStream = createNativeDescriptorReadStream({
  ReadStream: tty.ReadStream,
  Duplex: stream.Duplex,
  Buffer,
  isTerminal: op_node_os_fd_is_terminal,
  open: fd => ptyMasters.get(fd) ?? op_node_os_fd_reader_open(fd),
  read: op_node_os_fd_read,
  write: op_node_os_fd_write,
  setRawMode: op_node_os_fd_set_raw_mode,
  async close(owner, fd) {
    try {
      await op_node_os_fd_reader_close(owner)
    } finally {
      if (ptyMasters.get(fd) === owner) ptyMasters.delete(fd)
    }
  },
})
