import 'cordis';

export const name = 'dsh-call';
export const inject = ['web'];
export async function apply(ctx, config) {
  const result = await ctx.web.fetch({ url: config.origin + '/chunks' });
  globalThis.__cordisPackageServiceProbe = () => ({ dshResult: result });
}
