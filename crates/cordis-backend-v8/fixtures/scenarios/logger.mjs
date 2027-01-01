import { Context, Logger } from 'cordis'

export async function run() {
  const root = new Context()
  const messages = []
  const dispose = root.logger.exporter({
    colors: false,
    export(message) {
      messages.push({ name: message.name, type: message.type, level: message.level, args: message.args })
    },
  })
  const log = root.logger('fixture')
  log.info('hello %s', 'world')
  log.warn({ value: 1 })
  const formatted = Logger.format({ colors: false }, {
    sn: 1,
    ts: 0,
    name: 'fixture',
    type: 'info',
    level: 2,
    args: ['hello %s', 'world'],
  })
  await dispose()
  await root.fiber.dispose()
  return { messages, formattedIncludesMessage: formatted.includes('hello world') }
}
