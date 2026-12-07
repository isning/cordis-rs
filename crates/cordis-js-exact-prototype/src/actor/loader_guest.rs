//! Guest projection of Loader and foreground command-line services.

use deno_core::{JsRuntime, ModuleSpecifier};
use serde_json::Value;

use super::guest_module::evaluate_package_operation_until_settled;
use super::{V8LoaderBuiltinEntry, V8LoaderCatalogEntry, V8ManagedLoaderBridge};

pub(super) async fn evaluate_loader_catalog_provider(
    isolate: &mut JsRuntime,
    instance: u64,
    entries: &[V8LoaderCatalogEntry],
    environment: &serde_json::Map<String, serde_json::Value>,
    managed: Option<V8ManagedLoaderBridge>,
    builtins: &[V8LoaderBuiltinEntry],
    package_service: Option<&Value>,
) -> anyhow::Result<crate::v8_host::FixtureEvaluation> {
    crate::v8_host::install_managed_loader_bridge(isolate, managed);
    let specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-v8-loader-catalog-provider-{instance}.mjs"
    ))?;
    let mut source = format!(
        r#"import {{ Context }} from 'cordis';
const environment = Object.freeze({});
const ctx = globalThis.__cordisOps.op_host_context_factory()(BigInt({instance}), undefined, {{
  baseUrl: {}[0]?.base_url ?? import.meta.url,
}});
const profiles = globalThis.__cordisLoaderProfiles ??= new Map();
const liveOccurrences = globalThis.__cordisLoaderLiveOccurrences ??= new Map();
const pendingOwners = globalThis.__cordisLoaderPendingOwners ??= new Map();
const profileKey = BigInt({instance});
const profile = {{
  active: false,
  disposed: false,
  revision: 0,
  pending: new Map(),
  occurrences: new Map([...liveOccurrences.values()].map(value => [value.id, value.occurrence])),
  settlementScheduled: false,
  waiters: new Set(),
}};
profiles.set(profileKey, profile);
globalThis.__cordisLoaderProfileRetire = (key) => {{
  const owner = profiles.get(key);
  if (!owner) return;
  owner.disposed = true;
  profiles.delete(key);
  for (const occurrence of owner.pending.keys()) pendingOwners.delete(occurrence);
  owner.pending.clear();
  owner.occurrences.clear();
  const error = new Error('loader generation was disposed while awaiting settlement');
  owner.bootstrap?.reject(error);
  for (const waiter of owner.waiters) waiter.reject(error);
  owner.waiters.clear();
}};
const settle = (owner) => {{
  if (owner.disposed || owner.waiters.size === 0 || owner.settlementScheduled) return;
  owner.settlementScheduled = true;
  queueMicrotask(() => {{
    owner.settlementScheduled = false;
    if (owner.disposed || owner.waiters.size === 0 || owner.pending.size !== 0) return;
    const revision = owner.revision;
    queueMicrotask(() => {{
      if (owner.disposed || owner.waiters.size === 0) return;
      if (owner.pending.size !== 0 || owner.revision !== revision) {{
        settle(owner);
        return;
      }}
      for (const waiter of owner.waiters) waiter.resolve();
      owner.waiters.clear();
    }});
  }});
}};
const selectedProfile = () => {{
  const owned = [...profiles].filter(([, candidate]) => !candidate.disposed);
  return owned.length === 1 ? owned[0] : undefined;
}};
globalThis.__cordisLoaderOccurrenceBegin = (id, occurrence) => {{
  const selected = selectedProfile();
  if (!selected) return;
  const [ownerKey, owner] = selected;
  const projected = Object.freeze({{
    ...occurrence,
    fiber: occurrence.ctx.fiber,
  }});
  owner.pending.set(occurrence.instance, {{ id, occurrence: projected }});
  pendingOwners.set(occurrence.instance, ownerKey);
  owner.revision += 1;
  const entry = catalog.find(entry => entry.id === id);
  if (entry) {{
    const next = {{ ...(projected.options ?? {{}}), id: entry.options.id, name: entry.options.name, disabled: entry.options.disabled }};
    for (const key of Reflect.ownKeys(entry.options)) delete entry.options[key];
    Object.assign(entry.options, next);
    projected.fiber.parent = entry.ctx;
    projected.fiber.entry = entry;
    const inject = entry.options.inject ?? {{}};
    if (Array.isArray(inject)) {{
      for (const name of inject) projected.fiber.inject[name] = null;
    }} else {{
      for (const name in inject) projected.fiber.inject[name] = inject[name] ?? null;
    }}
  }}
  ctx.emit('internal/plugin', projected.fiber);
  settle(owner);
}};
globalThis.__cordisLoaderOccurrenceCommit = (id, occurrence) => {{
  const ownerKey = pendingOwners.get(occurrence.instance);
  const owner = profiles.get(ownerKey);
  const pending = owner?.pending.get(occurrence.instance);
  if (!owner || !pending || !owner.pending.delete(occurrence.instance)) return;
  pendingOwners.delete(occurrence.instance);
  const committed = Object.freeze({{
    ...pending.occurrence,
    options: occurrence.options,
  }});
  liveOccurrences.set(occurrence.instance, {{ id, occurrence: committed }});
  owner.occurrences.set(id, committed);
  owner.revision += 1;
  settle(owner);
}};
globalThis.__cordisLoaderOccurrenceAbort = (occurrenceInstance) => {{
  const ownerKey = pendingOwners.get(occurrenceInstance);
  const owner = profiles.get(ownerKey);
  pendingOwners.delete(occurrenceInstance);
  if (!owner) return;
  if (owner.pending.delete(occurrenceInstance)) owner.revision += 1;
  settle(owner);
}};
globalThis.__cordisLoaderOccurrenceRemove = (occurrenceInstance) => {{
  pendingOwners.delete(occurrenceInstance);
  liveOccurrences.delete(occurrenceInstance);
  for (const owner of profiles.values()) {{
    const changed = owner.pending.delete(occurrenceInstance);
    let removed = changed;
    for (const [id, occurrence] of owner.occurrences) {{
      if (occurrence.instance !== occurrenceInstance) continue;
      owner.occurrences.delete(id);
      removed = true;
    }}
    if (removed) owner.revision += 1;
    settle(owner);
  }}
}};
const rootEntries = new Map();
const rootStore = Object.create(null);
const entryKey = Symbol.for('cordis.entry');
const treeContext = ctx.extend({{ baseUrl: {}[0]?.base_url ?? import.meta.url }});
const managedTree = {{ ctx: treeContext, store: rootStore }};
const managedGroup = {{ ctx: treeContext, tree: managedTree, data: [] }};
const managedMode = globalThis.__cordisOps.op_loader_managed_enabled();
const withManagedLiveUpdate = async (id, config, update) => {{
  const token = await globalThis.__cordisOps.op_loader_managed_begin_update(id, config);
  try {{
    await update();
  }} catch (error) {{
    globalThis.__cordisOps.op_loader_managed_abort_update(token);
    throw error;
  }}
  globalThis.__cordisOps.op_loader_managed_finish_update(token);
}};
const packageResolutionBaseUrl = treeContext.baseUrl;
const loader = {{ ctx }};
// The facade owns the same Entry lifecycle boundary as Loader's built-in
// isolate hook. Entry contexts receive inherited maps at construction and
// resolve declared realms immediately before their Fiber is admitted.
const localRealms = new WeakMap();
const labeledRealms = new Map();
ctx.on('internal/plugin', (fiber) => {{
  const entry = fiber.parent[entryKey];
  if (entry && !fiber.entry) fiber.entry = entry;
}});
ctx.on('loader/entry-init', (entry) => {{
  entry.ctx[Context.isolate] = Object.create(entry.ctx[Context.isolate]);
  entry.ctx[Context.intercept] = Object.create(entry.ctx[Context.intercept]);
  const patchContext = entry._patchContext.bind(entry);
  entry._patchContext = async (diff) => {{
    const parentIsolate = entry.parent.ctx[Context.isolate];
    const isolate = entry.ctx[Context.isolate];
    Object.setPrototypeOf(isolate, parentIsolate);
    for (const name of Object.keys(isolate)) delete isolate[name];
    for (const [name, label] of Object.entries(entry.options.isolate ?? {{}})) {{
      if (!label) continue;
      let realm;
      if (label === true) {{
        realm = localRealms.get(entry);
        if (!realm) localRealms.set(entry, realm = Symbol(`${{name}}#${{entry.id}}`));
      }} else {{
        const key = `${{name}}@${{label}}`;
        realm = labeledRealms.get(key);
        if (!realm) labeledRealms.set(key, realm = Symbol(key));
      }}
      isolate[name] = realm;
    }}
    const intercept = entry.ctx[Context.intercept];
    Object.setPrototypeOf(intercept, entry.parent.ctx[Context.intercept]);
    for (const name of Object.keys(intercept)) delete intercept[name];
    Object.assign(intercept, entry.options.intercept ?? {{}});
    await patchContext(diff);
  }};
}});
// Matches the official Loader expression boundary: the raw expression stays
// on Entry.options and is evaluated against that Entry's Context.
const evaluateDisabled = new Function('ctx', 'expr', `with (ctx) {{ return eval(expr) }}`);
const committedConfigs = new Map();
const catalog = {}.map((seed) => {{
  const occurrence = profile.occurrences.get(seed.id);
  const options = {{
    id: seed.id,
    name: seed.name,
    disabled: seed.disabled,
    ...(occurrence?.options ?? {{}}),
  }};
  const entry = {{
  loader,
  ctx: undefined,
  moduleNamespace: undefined,
  parent: managedGroup,
  options,
  subgroup: undefined,
  subtree: undefined,
  _initTask: undefined,
  get id() {{ return this.options.id; }},
  get disabled() {{
    const value = this.options.disabled;
    const expression = value && typeof value === 'object'
      ? (value.__jsExpr ?? value.expression)
      : undefined;
    if (typeof expression !== 'string') return Boolean(value);
    return Boolean(evaluateDisabled(this.ctx, expression));
  }},
  get fiber() {{
    if (!profile.active || profile.disposed) return Object.freeze({{}});
    const occurrence = profile.occurrences.get(seed.id)
      ?? [...profile.pending.values()].find(candidate => candidate.id === seed.id)?.occurrence;
    return occurrence?.fiber;
  }},
  async update(change) {{
    if (!globalThis.__cordisOps.op_loader_managed_enabled()) {{
      throw new Error('Loader occurrence is not lifecycle-managed');
    }}
    const next = structuredClone(change?.config ?? {{}});
    await withManagedLiveUpdate(seed.id, next, () => this.fiber.update(next, true));
    const trace = {{ provider: 'loader-managed-fiber', operation: 'update', id: seed.id, noSave: true }};
    (globalThis.__cordisManagedLoaderUpdates ??= []).push(trace);
    globalThis.__cordisOps.op_record_trace(trace);
    committedConfigs.set(seed.id, structuredClone(next));
    entry.options.config = structuredClone(next);
  }},
  }};
  entry.ctx = treeContext.extend({{ [entryKey]: entry, baseUrl: seed.base_url }});
  rootStore[seed.id] = entry;
  rootEntries.set(seed.id, entry);
  managedGroup.data.push(options);
  return entry;
}});
managedTree.entries = function* entries() {{
  for (const entry of Object.values(this.store)) {{
    yield entry;
    if (entry.subtree?.entries) yield* entry.subtree.entries();
  }}
}};
const managedEntryBindings = new WeakMap();
const adoptionScopes = new WeakMap();
const unclaimedManagedEntries = new Set(catalog);
let managedProjectionClaimed = false;
let claimNextManagedProjection = false;
let bootstrapInclude;
ctx.on('loader/entry-init', (entry) => {{
  const update = entry.update.bind(entry);
  entry.update = async (...args) => {{
    const options = args[0];
    const id = options?.id ?? entry.options?.id;
    const owner = entry.parent?.tree?.ctx?.fiber?.entry;
    let managed = managedEntryBindings.get(entry);
    const adoptionScope = owner === undefined ? undefined : adoptionScopes.get(owner);
    if (managed === undefined && !entry.fiber) {{
      managed = adoptionScope?.get(id);
      if (!unclaimedManagedEntries.has(managed)) managed = undefined;
    }}
    if (managed !== undefined && !entry.fiber) {{
      adoptionScope.delete(id);
      unclaimedManagedEntries.delete(managed);
      managedEntryBindings.set(entry, managed);
      entry.options = options;
      entry.fiber = managed.fiber;
      if (entry.fiber) {{
        entry.fiber.parent = entry.ctx;
        entry.fiber.entry = entry;
      }}
      managed.managedAlias = true;
      return;
    }}
    if (managed === undefined || !entry.fiber) {{
      await update(...args);
      return;
    }}
    const next = structuredClone(
      Object.prototype.hasOwnProperty.call(options ?? {{}}, 'config')
        ? options?.config ?? {{}}
        : entry.options.config ?? {{}},
    );
    if (JSON.stringify(next) === JSON.stringify(managed.options.config ?? {{}})) {{
      await update(...args);
      return;
    }}
    await withManagedLiveUpdate(managed.id, next, () => update(...args));
    const trace = {{ provider: 'loader-managed-fiber', operation: 'update', id: managed.id, noSave: true }};
    (globalThis.__cordisManagedLoaderUpdates ??= []).push(trace);
    globalThis.__cordisOps.op_record_trace(trace);
    committedConfigs.set(managed.id, structuredClone(next));
    managed.options.config = structuredClone(next);
  }};
}}, {{ global: true }});
const resolutions = new Map({}.map((entry) => [entry.name, entry.module_url]));
const builtinCatalog = new Map({}.map((entry) => [entry.name, entry]));
Object.assign(loader, {{
  builtins: new Proxy(Object.create(null), {{
    get(target, name) {{
      if (Reflect.has(target, name)) return Reflect.get(target, name);
      const entry = builtinCatalog.get(String(name));
      if (!entry) return undefined;
      return import(entry.module_url).then(module => module[entry.export]);
    }},
  }}),
  store: rootStore,
  unwrapExports(module) {{ return module?.default ?? module; }},
  showLog() {{}},
  getTasks() {{
    return [...loader.entries()]
      .map(entry => entry._initTask ?? entry.fiber?.inertia)
      .filter(task => task !== undefined && task !== null);
  }},
  *entries() {{
    for (const entry of managedTree.entries()) {{
      if (entry.managedAlias) continue;
      yield entry;
    }}
  }},
  resolve(id) {{
    const parts = String(id).split(':');
    let tree = managedTree;
    const final = parts.pop();
    for (const part of parts) {{
      tree = tree.store[part]?.subtree;
      if (!tree) throw new Error(`cannot resolve entry ${{id}}`);
    }}
    const entry = tree.store[final];
    if (!entry) throw new Error(`cannot resolve entry ${{id}}`);
    return entry;
  }},
  async create(options) {{
    let id = options.id && String(options.id);
    if (!id) do id = Math.random().toString(16).slice(2, 10);
    while (rootEntries.has(id) || catalog.some(entry => entry.id === id));
    options.id = id;
    if (rootEntries.has(id)) throw new Error(`duplicate Loader entry: ${{id}}`);
    const builtin = String(options.name).startsWith('cordis:')
      ? loader.builtins[String(options.name).slice('cordis:'.length)]
      : undefined;
    const imported = builtin ? undefined : await import(
      resolutions.get(options.name)
        ?? globalThis.__cordisOps.op_node_package_resolve(options.name, packageResolutionBaseUrl)
    );
    const component = builtin ?? imported.default ?? imported;
    let fiber;
    const projection = {{
      id,
      options: structuredClone(options),
      parent: managedGroup,
      get fiber() {{ return fiber; }},
      async update(change) {{
        const next = structuredClone(change?.config ?? {{}});
        await fiber.update(next);
        projection.options = {{ ...projection.options, config: next }};
      }},
    }};
    if (claimNextManagedProjection) {{
      claimNextManagedProjection = false;
      managedProjectionClaimed = true;
      adoptionScopes.set(
        projection,
        new Map([...unclaimedManagedEntries].map(candidate => [candidate.id, candidate])),
      );
    }}
    rootEntries.set(id, projection);
    rootStore[id] = projection;
    const entryContext = treeContext.extend({{ [entryKey]: projection }});
    fiber = entryContext.use(component, options.config);
    // Bind the admitted Core Fiber to the exact entry created by this Loader.
    const admitted = fiber.ctx.fiber;
    admitted.parent = entryContext;
    admitted.entry = projection;
    if (id === 'include' && options.name === 'cordis:include') bootstrapInclude ??= projection;
    await admitted.await();
    return id;
  }},
  async remove(id) {{
    id = String(id);
    const entry = rootEntries.get(id);
    if (!entry) return;
    adoptionScopes.delete(entry);
    rootEntries.delete(id);
    delete rootStore[id];
    await entry.fiber?.dispose();
  }},
  entriesManaged: catalog,
  async drainDshAgentLoop() {{
    // The pinned factory stops admission, cancels live agents, and joins their
    // drivers. Its regular Effect disposer runs after the Core gate closes.
    await ctx.get('agentLoop', true).ownership.dispose();
  }},
  async awaitBootstrapInclude() {{
    try {{
      const entry = bootstrapInclude;
      if (!entry) throw new Error('missing cordis:include bootstrap occurrence');
      await entry.fiber[Symbol.for('cordis.loader.await-active')]();
      if (rootEntries.get(entry.id) !== entry) {{
        throw new Error('cordis:include bootstrap occurrence was disposed');
      }}
      profile.bootstrap?.resolve();
    }} catch (error) {{
      profile.bootstrap?.reject(error);
      throw error;
    }}
  }},
  claimManagedProjection() {{
    if (managedProjectionClaimed || claimNextManagedProjection) {{
      throw new Error('managed Loader projection is already claimed');
    }}
    claimNextManagedProjection = true;
  }},
  async await() {{
    if (profile.bootstrap) await profile.bootstrap.promise;
    return loader.awaitComposition();
  }},
  async awaitComposition() {{
    while (true) {{
      if (profile.disposed) throw new Error('loader generation was disposed while awaiting settlement');
      const tasks = loader.getTasks();
      if (tasks.length) {{
        await Promise.allSettled(tasks);
        continue;
      }}
      if (profile.pending.size === 0) {{
        const revision = profile.revision;
        await Promise.resolve();
        if (profile.pending.size === 0 && profile.revision === revision && loader.getTasks().length === 0) return;
        continue;
      }}
      await new Promise((resolve, reject) => {{
        const waiter = {{ resolve, reject }};
        profile.waiters.add(waiter);
        settle(profile);
      }});
    }}
  }},
  activateEnvironment(requireBootstrapInclude = false) {{
    // Guest readiness consumers can subscribe during composition, before the
    // foreground host mounts the root Include.
    if (requireBootstrapInclude && !profile.bootstrap) {{
      profile.bootstrap = Promise.withResolvers();
      profile.bootstrap.promise.catch(() => {{}});
    }}
    for (const [name, value] of Object.entries(environment)) ctx.provide(name, Object.freeze(value));
    profile.active = true;
    profile.revision += 1;
    settle(profile);
    return {{ activated: Object.keys(environment) }};
  }},
  effectiveDisabled() {{
    return Object.fromEntries(catalog.map(entry => [entry.id, entry.disabled]));
  }},
  internal: Object.freeze({{
    version: 'v2',
    async import(specifier, baseUrl) {{
      const url = resolutions.get(specifier)
        ?? globalThis.__cordisOps.op_node_package_resolve(specifier, baseUrl);
      return import(url);
    }},
    resolveSync(baseUrl, request) {{
      const url = resolutions.get(request.specifier)
        ?? globalThis.__cordisOps.op_node_package_resolve(request.specifier, baseUrl);
      return {{ url }};
    }},
  }}),
}});
ctx.provide('loader', loader);
globalThis.__cordisOps.op_record_trace({{ provider: 'loader', entries: catalog.length }});
"#,
        serde_json::to_string(environment)?,
        serde_json::to_string(entries)?,
        serde_json::to_string(entries)?,
        serde_json::to_string(entries)?,
        serde_json::to_string(entries)?,
        serde_json::to_string(builtins)?,
    );
    if let Some(config) = package_service {
        source.push_str(&format!(
            "\nimport {{ installDshPackageService }} from {};\nawait installDshPackageService(ctx, ...{});\n",
            serde_json::to_string(crate::v8_host::DSH_PACKAGE_SERVICE_SPECIFIER)?,
            config
        ));
    }
    evaluate_package_operation_until_settled(isolate, specifier, source, "loader-catalog-provider")
        .await
}

pub(super) async fn evaluate_cmdline_provider(
    isolate: &mut JsRuntime,
    instance: u64,
    args: &[String],
) -> anyhow::Result<crate::v8_host::FixtureEvaluation> {
    let specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-v8-cmdline-provider-{instance}.mjs"
    ))?;
    let source = format!(
        r#"import 'cordis';
const ctx = globalThis.__cordisOps.op_host_context_factory()(BigInt({instance}));
const args = Object.freeze({});
ctx.provide('cmdlineArgs', Object.freeze({{ get() {{ return args; }} }}));
ctx.provide('appExit', () => {{}});
ctx.provide('appReady', Object.freeze({{
  onReady(listener) {{
    if (typeof listener !== 'function') throw new TypeError('appReady listener must be a function');
    queueMicrotask(listener);
    return () => {{}};
  }},
}}));
globalThis.__cordisOps.op_record_trace({{ provider: 'cmdlineArgs', args: args.length }});
"#,
        serde_json::to_string(args)?,
    );
    evaluate_package_operation_until_settled(isolate, specifier, source, "cmdline-provider").await
}
