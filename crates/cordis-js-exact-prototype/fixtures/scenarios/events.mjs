import { Context } from 'cordis'

export async function run() {
  const root = new Context()
  const trace = []
  const event = Symbol.for('r5.event')
  root.on(event, value => { trace.push(['emit:first', value]); return null })
  root.on(event, value => { trace.push(['emit:second', value]); return value })
  root.emit(event, 1)
  const bail = root.bail(event, 2)
  const serial = await root.serial(event, 3)

  let onceCount = 0
  let nested = false
  root.on('nested', () => {
    if (!nested) {
      nested = true
      root.emit('nested')
    }
  })
  root.once('nested', () => { onceCount++ })
  root.emit('nested')

  root.on('flow', (value, next) => value + next())
  root.on('flow', (value, next) => value * next())
  const waterfall = root.waterfall('flow', 2, () => 3)

  const mutation = []
  let remove
  root.on('mutation', () => remove())
  remove = root.on('mutation', () => mutation.push('removed'))
  root.on('mutation', () => mutation.push('remaining'))
  root.emit('mutation')

  root.on('parallel-error', async () => { throw new TypeError('first') })
  root.on('parallel-error', () => { throw new RangeError('second') })
  let aggregate
  try {
    await root.parallel('parallel-error')
  } catch (error) {
    aggregate = {
      name: error.name,
      message: error.message,
      errors: error.errors.map(item => ({ name: item.name, message: item.message })),
    }
  }

  root.on('double-next', (_value, next) => {
    next()
    return next()
  })
  let doubleNext
  try {
    root.waterfall('double-next', 1, () => 2)
  } catch (error) {
    doubleNext = { name: error.name, message: error.message }
  }

  await root.fiber.dispose()
  return { trace, bail, serial, onceCount, waterfall, mutation, aggregate, doubleNext }
}
