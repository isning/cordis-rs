import { plugin } from 'bun'
import { Buffer } from 'node:buffer'
import * as util from 'node:util'
import * as nodeModule from 'node:module'

export function registerNodeTypeStripper(parserSource) {
  if (typeof nodeModule.stripTypeScriptTypes === 'function') return

  let transform
  function loadParser() {
    if (transform) return transform
    // The configured host Node binary supplies its bundled Amaro code.
    // The parser receives guest programs as text and never executes them.
    const module = { exports: {} }
    const require = name => {
      if (name === 'util') return util
      if (name === 'node:buffer') return { Buffer }
      throw new Error('unexpected dependency in the bundled Node TypeScript parser')
    }
    new Function('module', 'exports', 'require', parserSource)(module, module.exports, require)
    transform = module.exports.transformSync
    if (typeof transform !== 'function') throw new TypeError('invalid Node TypeScript parser')
    return transform
  }

  function error(code, message, ErrorType = TypeError) {
    return Object.assign(new ErrorType(message), { code })
  }

  function stripTypeScriptTypes(code, options = {}) {
    if (typeof code !== 'string' || !options || typeof options !== 'object' || Array.isArray(options)) {
      throw error('ERR_INVALID_ARG_TYPE', 'expected TypeScript source and an options object')
    }
    const { mode = 'strip', sourceMap = false, sourceUrl = '' } = options
    if (typeof sourceMap !== 'boolean' || typeof sourceUrl !== 'string') {
      throw error('ERR_INVALID_ARG_TYPE', 'invalid TypeScript source map or source URL option')
    }
    if ((mode !== 'strip' && mode !== 'transform') || (mode === 'strip' && sourceMap)) {
      throw error('ERR_INVALID_ARG_VALUE', 'invalid TypeScript stripping mode or source map option')
    }

    let result
    try {
      result = loadParser()(code, { mode: mode === 'strip' ? 'strip-only' : 'transform', sourceMap, filename: sourceUrl })
    } catch (cause) {
      if (cause?.code === 'UnsupportedSyntax') throw error('ERR_UNSUPPORTED_TYPESCRIPT_SYNTAX', cause.message, SyntaxError)
      if (cause?.code === 'InvalidSyntax') throw error('ERR_INVALID_TYPESCRIPT_SYNTAX', cause.message, SyntaxError)
      throw cause
    }
    if (result.map) return `${result.code}\n\n//# sourceMappingURL=data:application/json;base64,${Buffer.from(result.map).toString('base64')}`
    return sourceUrl ? `${result.code}\n\n//# sourceURL=${sourceUrl}` : result.code
  }

  const namespace = 'cordis-node'
  const exports = { ...nodeModule, stripTypeScriptTypes }
  plugin({
    name: 'Cordis Node TypeScript compatibility',
    setup(builder) {
      builder.onResolve({ filter: /^module$/, namespace: 'node' }, () => ({ path: 'module', namespace }))
      builder.onLoad({ filter: /^module$/, namespace }, () => ({ exports, loader: 'object' }))
    },
  })
}
