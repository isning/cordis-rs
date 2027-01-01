export default function LoaderFixture(_ctx, config) {
  globalThis.__r5LoaderTrace.push(['start', config.value])
  return () => globalThis.__r5LoaderTrace.push(['stop', config.value])
}
