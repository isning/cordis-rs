import { core, primordials } from 'ext:core/mod.js'
import { op_cordis_node_stat_sync } from 'ext:core/ops'

const { ArrayPrototypeMap, BigInt, Number, ObjectPrototypeIsPrototypeOf, ErrorPrototype } =
  primordials
const { denoErrorToNodeError } = core.loadExtScript('ext:deno_node/internal/errors.ts')
const { getValidatedPathToString } =
  core.createLazyLoader('ext:deno_node/internal/fs/utils.mjs')()
const fs = core.loadExtScript('ext:deno_node/fs.ts')
const { Stats, BigIntStats } = fs
const notFound = Deno.errors.NotFound.prototype

// Install before node:fs materializes its named exports from this same object.
fs.statSync = function statSync(path, options = { bigint: false }) {
  path = getValidatedPathToString(path)
  const bigint = options.bigint
  try {
    const { fields, times } = op_cordis_node_stat_sync(path)
    if (bigint) {
      const values = ArrayPrototypeMap(fields, field => BigInt(field))
      const ns = ArrayPrototypeMap(times, time => BigInt(time[0]) * 1_000_000_000n + BigInt(time[1]))
      return new BigIntStats(...values, ...ns)
    }
    const values = ArrayPrototypeMap(fields, field => Number(field))
    const ms = ArrayPrototypeMap(times, time => Number(time[0]) * 1000 + time[1] / 1_000_000)
    return new Stats(...values, ...ms)
  } catch (error) {
    if (options?.throwIfNoEntry === false && ObjectPrototypeIsPrototypeOf(notFound, error)) return
    if (ObjectPrototypeIsPrototypeOf(ErrorPrototype, error)) {
      throw denoErrorToNodeError(error, { syscall: 'stat', path })
    }
    throw error
  }
}
