import * as cordis from 'cordis'

const { Context } = cordis

const service = 'fixture.reentry-object'
const event = 'fixture/reentry'
const checkpoints = []
let currentValue
let generation = 0

export const takeCheckpoint = () => checkpoints.shift()
export const remainingCheckpoints = () => [...checkpoints]

export const provider = ctx => {
  const revision = ++generation
  const value = Object.freeze({
    marker: Symbol('reentry'),
    echo(text, suffix) {
      if (this !== value) throw new TypeError('wrong service receiver')
      if (text === 'domain') {
        const error = new Error('local provider rejected the request')
        error.code = 'echo/rejected'
        throw error
      }
      return { text: `${text}:local-${revision}`, bytes: [...suffix].reverse() }
    },
  })
  currentValue = value
  ctx.provide(service, value)
  ctx.on(event, (phase, input, trace) => {
    if (phase !== 'outer') return
    trace.push(['provider:outer', input === value])
    ctx.emit(event, 'inner', input, trace)
    trace.push(['provider:after-inner'])
  })
  checkpoints.push(['provider:active', Context.is(ctx), revision])
  return () => {
    checkpoints.push(['provider:dispose', revision])
    currentValue = undefined
  }
}
provider.provide = [service]

export const consumer = ctx => {
  const value = ctx[service]
  const trace = [['consumer:before-outer', value === currentValue, ctx.get(service) === value]]
  checkEventDispatch(ctx, trace)
  trace.push(['cordis:exports', Object.keys(cordis)])
  ctx.on(event, (phase, input, nestedTrace) => {
    if (phase !== 'inner') return
    nestedTrace.push(['consumer:inner', input === value, input.marker === value.marker])
  })
  ctx.emit(event, 'outer', value, trace)
  trace.push(['consumer:after-outer', value.echo('js', [1, 2])])
  checkpoints.push(trace)
  return () => { checkpoints.push(['consumer:dispose']) }
}
consumer.inject = [service]


function checkEventDispatch(ctx, trace) {
  const first = Symbol('same')
  const second = Symbol('same')
  const shared = Symbol.for('same')
  const removals = [
    ctx.on(first, () => trace.push('first')),
    ctx.on(second, () => trace.push('second')),
    ctx.on(shared, () => trace.push('shared')),
    ctx.on('same', () => trace.push('string')),
  ]
  for (const key of [first, second, Symbol.for('same'), 'same']) ctx.emit(key)

  const receiver = {
    allow: false,
    [Context.filter](owner) {
      trace.push(['filter', this === receiver, owner === ctx])
      return this.allow
    },
  }
  const routed = Symbol('routed')
  removals.push(
    ctx.once(routed, function () { trace.push(['once', this === receiver]) }),
    ctx.on(routed, function () { trace.push(['global', this === receiver]) }, { global: true }),
  )
  ctx.emit(receiver, routed)
  receiver.allow = true
  ctx.emit(receiver, routed)
  ctx.emit(receiver, routed)

  const splice = Symbol('filter-splice')
  const removeCurrent = ctx.on(splice, () => trace.push('unexpected removed listener'))
  removals.push(ctx.on(splice, () => trace.push('unexpected shifted listener')))
  ctx.emit({
    [Context.filter]() {
      trace.push('splice filter')
      removeCurrent()
      return true
    },
  }, splice)

  const prepend = Symbol('filter-prepend')
  removals.push(
    ctx.on(prepend, () => trace.push('revisited first listener')),
    ctx.on(prepend, () => trace.push('unexpected truncated listener')),
  )
  let inserted = false
  ctx.emit({
    [Context.filter]() {
      trace.push('prepend filter')
      if (!inserted) {
        inserted = true
        removals.push(ctx.on(prepend, () => trace.push('unexpected prepended listener'), true))
      }
      return true
    },
  }, prepend)

  const retired = Symbol('filter-retired')
  let retireFirst = ctx.on(retired, () => trace.push('unexpected retired first'))
  let retireSecond = ctx.on(retired, () => trace.push('unexpected retired second'))
  ctx.emit({
    [Context.filter]() {
      trace.push('retire filter')
      retireFirst()
      retireSecond()
      retireFirst = ctx.on(retired, () => trace.push('new list first'))
      retireSecond = ctx.on(retired, () => trace.push('new list second'))
      return true
    },
  }, retired)
  ctx.emit(retired)
  removals.push(retireFirst, retireSecond)

  const reentrant = Symbol('filter-reentry')
  removals.push(
    ctx.once(reentrant, () => trace.push('reentrant once')),
    ctx.on(reentrant, () => trace.push('reentrant global'), {
      get global() {
        trace.push('global getter')
        return true
      },
    }),
  )
  ctx.emit({
    get [Context.filter]() {
      trace.push('filter getter')
      return () => {
        trace.push('outer filter')
        ctx.emit(reentrant)
        return true
      }
    },
  }, reentrant)

  for (const thrown of [undefined, null]) {
    const name = Symbol('throw')
    removals.push(
      ctx.on(name, () => { throw thrown }),
      ctx.on(name, () => trace.push('unexpected later listener')),
    )
    try {
      ctx.emit(name)
      trace.push('unexpected successful emit')
    } catch (error) {
      trace.push(['thrown', typeof thrown, error === thrown])
    }
  }
  for (const remove of removals) remove()
}
