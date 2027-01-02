export const inject = ['commands', 'connection', 'webServer']

export function apply(ctx) {
  let sequence = 0
  let releaseCommand
  ctx.effect(() => () => { releaseCommand?.() }, 't070: release command trigger')
  ctx.effect(() => ctx.webServer.register({
    kind: 'exact',
    path: '/t070/commands-change',
    handler: (request, response) => {
      const admission = ctx.connection.admit(request)
      if ('rejection' in admission) {
        response.statusCode = admission.rejection
        response.end()
        return
      }
      if (request.method !== 'POST') {
        response.statusCode = 405
        response.setHeader('allow', 'POST')
        response.end()
        return
      }
      releaseCommand?.()
      sequence += 1
      releaseCommand = ctx.commands.register({
        name: `t070_${String(sequence)}`,
        description: 'T070 original command-registry event trigger',
        handler: () => ({ kind: 'error', text: 'T070 trigger commands are not executable' }),
      })
      response.statusCode = 204
      response.end()
    },
  }), 't070: authenticated command-change trigger')
}

export default apply
