// The fixture uses the normal apply(ctx, config) package shape.
export async function apply(ctx, config) {
  if (config.label !== 'generation 测试' || config.nested[1] !== null) {
    throw new Error('package configuration changed in transit')
  }
  if (ctx.readService() !== config.expected) throw new Error('missing Core Service')
  ctx.effect(async () => {
    await Promise.resolve()
    if (ctx.readService() !== -1) throw new Error('Core did not revoke the retiring generation')
  })
  if (config.reject) throw new Error('fixture rejected activation')
}
