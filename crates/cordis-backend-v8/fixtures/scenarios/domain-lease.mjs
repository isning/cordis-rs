let anchor
const symbol = Symbol.for('cordis-rs.t026.shared-domain')
const lifecycle = []
let activationCount = 0

export function activate(label, value) {
  if (typeof label !== 'string' || !label) {
    throw new TypeError('domain generation label must be a non-empty string')
  }
  activationCount += 1
  const firstInDomain = activationCount === 1
  if (firstInDomain) anchor = value
  lifecycle.push(`activate:${label}`)
  return {
    kind: 'activate',
    label,
    value: Object.keys(value),
    firstInDomain,
    sameObjectIdentity: value === anchor,
    sameSymbolIdentity: symbol === Symbol.for('cordis-rs.t026.shared-domain'),
    order: [...lifecycle],
  }
}

export function dispose(label) {
  lifecycle.push(`dispose:${label}`)
  return {
    kind: 'dispose',
    label,
    order: [...lifecycle],
  }
}

export function fail() {
  return activate(null, null)
}
