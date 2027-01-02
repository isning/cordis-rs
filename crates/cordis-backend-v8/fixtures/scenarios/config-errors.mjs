import { Context, ValidationError, CordisError } from 'cordis'

const Config = {
  '~standard': {
    version: 1,
    vendor: 'r5',
    validate(value) {
      if (typeof value?.count !== 'number') {
        return { issues: [{ message: 'count must be a number', path: ['count'] }] }
      }
      return { value: { count: value.count * 2 } }
    },
  },
}

export async function run() {
  const root = new Context()
  let resolved
  const component = (_ctx, config) => { resolved = config }
  component.Config = Config
  await root.use(component, { count: 2 })

  let validation
  try {
    await root.use(component, { count: 'bad' })
  } catch (error) {
    validation = {
      name: error.name,
      message: error.message,
      instance: error instanceof ValidationError,
      recognized: ValidationError.is(error),
      issues: error.issues,
    }
  }

  const fiber = await root.use(() => {})
  await fiber.dispose()
  let inactive
  try {
    fiber.ctx.effect(() => () => {})
  } catch (error) {
    inactive = {
      name: error.name,
      message: error.message,
      instance: error instanceof CordisError,
      code: error.code,
    }
  }

  let invalidComponent
  try {
    root.use({})
  } catch (error) {
    invalidComponent = { name: error.name, message: error.message }
  }

  await root.fiber.dispose()
  return { resolved, validation, inactive, invalidComponent }
}
