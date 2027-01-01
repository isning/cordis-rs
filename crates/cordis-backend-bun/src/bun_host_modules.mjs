import { plugin } from 'bun'

// Install these aliases before importing any guest module. Each alias refers
// to the same facade objects already bound to this Worker's host operations.
export function registerCordisHostModules(facade) {
  const load = () => ({ exports: facade, loader: 'object' })
  const portable = Object.fromEntries([
    'PortableCapabilityError', 'PortableEventError', 'PortableServiceError',
    'issuePortableCapability', 'onPortableEventAround', 'onPortableEventMapper',
    'onPortableEventObserver', 'onPortableEventQuery', 'providePortable',
    'queryPortableEvent', 'resolvePortable', 'waterfallPortableEvent',
  ].map(name => [name, facade[name]]))
  plugin({
    name: 'Cordis Rust Host modules',
    setup(builder) {
      builder.module('@deepseek-ai/cordis', load)
      builder.module('cordis', load)
      builder.module('cordis:internal-portable', () => ({ exports: portable, loader: 'object' }))
    },
  })
}
