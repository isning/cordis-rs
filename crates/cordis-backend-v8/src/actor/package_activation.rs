//! Package discovery, configuration, activation, and disposal inside the isolate.

use super::*;

fn literal_inject_package_entry(
    package: &cordis_package::PreparedPackage,
) -> Result<&cordis_package::PackagePath, String> {
    literal_inject_package_subpath_entry(package, ".")
}

fn literal_inject_package_subpath_entry<'a>(
    package: &'a cordis_package::PreparedPackage,
    subpath: &str,
) -> Result<&'a cordis_package::PackagePath, String> {
    if package.exports().is_declared() {
        let target = package
            .exports()
            .get(subpath)
            .ok_or_else(|| format!("package exports does not declare subpath '{subpath}'"))?;
        return select_literal_inject_export(target);
    }
    if subpath == "." {
        return package
            .module_entry()
            .or_else(|| package.main_entry())
            .ok_or_else(|| "package has neither root exports nor main/module entry".to_owned());
    }
    Err(format!(
        "package without exports does not support subpath '{subpath}'"
    ))
}

struct ConfinedPackageEntry {
    specifier: ModuleSpecifier,
    package_name: String,
    package_entry: String,
}

fn resolve_confined_filesystem_package(
    isolate: &JsRuntime,
    package_root_raw: &str,
    package_subpath: &str,
) -> anyhow::Result<ConfinedPackageEntry> {
    let (checker, sandbox_root) = {
        let op_state = isolate.op_state();
        let op_state = op_state.borrow();
        let Some(sandbox) = op_state.try_borrow::<crate::permissions::JsSandboxState>() else {
            anyhow::bail!(
                "filesystem package requires V8EnvironmentProfile::WebCompat or a confined sandbox domain"
            );
        };
        (Arc::clone(&sandbox.checker), sandbox.package_root.clone())
    };
    let requested_root = if let Ok(url) = ModuleSpecifier::parse(package_root_raw) {
        if url.scheme() != "file" {
            anyhow::bail!(
                "confined filesystem package root must use file:// scheme: '{package_root_raw}'"
            );
        }
        if let Some(host) = url.host_str()
            && !host.is_empty()
            && !host.eq_ignore_ascii_case("localhost")
        {
            anyhow::bail!(
                "confined filesystem package root must not specify remote host: '{package_root_raw}'"
            );
        }
        url.to_file_path().map_err(|()| {
            anyhow::anyhow!("malformed file:// package root URL '{package_root_raw}'")
        })?
    } else {
        let path = std::path::PathBuf::from(package_root_raw);
        if !path.is_absolute() {
            anyhow::bail!(
                "confined filesystem package root must be a file:// URL or absolute path: '{package_root_raw}'"
            );
        }
        path
    };
    checker
        .check_module_path(&requested_root, &sandbox_root)
        .map_err(|err| anyhow::anyhow!("permission denied loading package root: {err}"))?;
    let sandbox_dir = cordis_bundle::ConfinedDir::open_root(&sandbox_root).with_context(|| {
        format!(
            "open confined sandbox package root {}",
            sandbox_root.display()
        )
    })?;
    let canonical_sandbox_root = sandbox_dir.root().to_path_buf();
    let canonical_pkg_root = std::fs::canonicalize(&requested_root).with_context(|| {
        format!(
            "canonicalize filesystem package root {}",
            requested_root.display()
        )
    })?;
    if !cordis_permissions::confined_path_starts_with(&canonical_pkg_root, &canonical_sandbox_root)
    {
        anyhow::bail!(
            "permission denied loading package root '{}': escapes sandbox package root",
            requested_root.display()
        );
    }
    let pkg_json_path = canonical_pkg_root.join("package.json");
    checker
        .check_module_path(&pkg_json_path, &canonical_sandbox_root)
        .map_err(|err| anyhow::anyhow!("permission denied reading package.json: {err}"))?;
    let canonical_pkg_json = std::fs::canonicalize(&pkg_json_path)
        .with_context(|| format!("canonicalize {}", pkg_json_path.display()))?;
    let Some(pkg_json_rel_os) = cordis_permissions::confined_path_strip_prefix(
        &canonical_pkg_json,
        &canonical_sandbox_root,
    ) else {
        anyhow::bail!(
            "permission denied reading '{}': escapes sandbox package root",
            pkg_json_path.display()
        );
    };
    let pkg_json_rel_str = pkg_json_rel_os
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("non-UTF-8 path '{}'", canonical_pkg_json.display()))?
        .replace('\\', "/");
    let pkg_json_rel = cordis_bundle::SafeRelPath::parse(&pkg_json_rel_str)
        .map_err(|e| anyhow::anyhow!("invalid package.json relative path: {e}"))?;
    let manifest_bytes = sandbox_dir
        .read_file_bounded(&pkg_json_rel, crate::MAX_JS_MANIFEST_BYTES as u64)
        .with_context(|| format!("read {}", canonical_pkg_json.display()))?;
    let prepared = cordis_package::PackageReader::new()
        .read(cordis_package::PackageSource::bytes(&manifest_bytes))?;
    let selected = literal_inject_package_subpath_entry(&prepared, package_subpath)
        .map_err(anyhow::Error::msg)?;
    let entry_path = canonical_pkg_root.join(selected.as_str().trim_start_matches("./"));
    checker
        .check_module_path(&entry_path, &canonical_sandbox_root)
        .map_err(|err| anyhow::anyhow!("permission denied loading package entry: {err}"))?;
    let canonical_entry = std::fs::canonicalize(&entry_path)
        .with_context(|| format!("canonicalize package entry {}", entry_path.display()))?;
    let Some(entry_rel_os) =
        cordis_permissions::confined_path_strip_prefix(&canonical_entry, &canonical_sandbox_root)
    else {
        anyhow::bail!(
            "permission denied loading package entry '{}': escapes sandbox package root",
            entry_path.display()
        );
    };
    let entry_rel_str = entry_rel_os
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("non-UTF-8 path '{}'", canonical_entry.display()))?
        .replace('\\', "/");
    let entry_rel = cordis_bundle::SafeRelPath::parse(&entry_rel_str)
        .map_err(|e| anyhow::anyhow!("invalid package entry relative path: {e}"))?;
    let (resolved_entry, _entry_file) = sandbox_dir
        .open_file(&entry_rel)
        .with_context(|| format!("open package entry {}", canonical_entry.display()))?;
    let specifier = ModuleSpecifier::from_file_path(&resolved_entry).map_err(|()| {
        anyhow::anyhow!(
            "cannot convert package entry '{}' to file:// URL",
            resolved_entry.display()
        )
    })?;
    let package_entry = match cordis_permissions::confined_path_strip_prefix(
        &resolved_entry,
        &canonical_pkg_root,
    ) {
        Some(rel) => {
            let utf8 = rel.to_str().ok_or_else(|| {
                anyhow::anyhow!(
                    "non-UTF-8 package entry path '{}'",
                    resolved_entry.display()
                )
            })?;
            format!("./{}", utf8.replace('\\', "/"))
        }
        None => selected.as_str().to_owned(),
    };
    Ok(ConfinedPackageEntry {
        specifier,
        package_name: prepared.name().to_owned(),
        package_entry,
    })
}

fn select_literal_inject_export(
    target: &cordis_package::ExportTarget,
) -> Result<&cordis_package::PackagePath, String> {
    match target {
        cordis_package::ExportTarget::Path(path) => Ok(path),
        cordis_package::ExportTarget::Blocked => Err("package root export is blocked".to_owned()),
        cordis_package::ExportTarget::Conditions(branches) => branches
            .iter()
            .find(|branch| matches!(branch.name(), "import" | "default"))
            .ok_or_else(|| {
                "package root export has no supported import/default condition".to_owned()
            })
            .and_then(|branch| select_literal_inject_export(branch.target())),
        cordis_package::ExportTarget::Alternatives(targets) => {
            let mut diagnostic = "package root export alternatives did not match".to_owned();
            for target in targets {
                match select_literal_inject_export(target) {
                    Ok(path) => return Ok(path),
                    Err(error) => diagnostic = error,
                }
            }
            Err(diagnostic)
        }
        _ => Err("unsupported package root export target".to_owned()),
    }
}

fn verify_confined_inline_specifier(
    isolate: &JsRuntime,
    specifier: &ModuleSpecifier,
) -> anyhow::Result<()> {
    let (checker, sandbox_root) = {
        let op_state = isolate.op_state();
        let op_state = op_state.borrow();
        let Some(sandbox) = op_state.try_borrow::<crate::permissions::JsSandboxState>() else {
            return Ok(());
        };
        (Arc::clone(&sandbox.checker), sandbox.package_root.clone())
    };
    if specifier.scheme() != "file" {
        anyhow::bail!(
            "inline package module specifier '{specifier}' must use file:// scheme in confined sandbox mode"
        );
    }
    if let Some(host) = specifier.host_str()
        && !host.is_empty()
        && !host.eq_ignore_ascii_case("localhost")
    {
        anyhow::bail!(
            "inline package module specifier '{specifier}' must not specify remote host in confined sandbox mode"
        );
    }
    let canonical = specifier.as_str();
    let base = canonical.split(['?', '#']).next().unwrap_or(canonical);
    if base.starts_with("file:///cordis-v8-")
        || base.starts_with("file:///cordis-package-prepare-")
        || base.starts_with("file:///cordis-js-")
    {
        anyhow::bail!(
            "inline package module specifier '{specifier}' collides with reserved host wrapper prefix in confined sandbox mode"
        );
    }
    let path = specifier.to_file_path().map_err(|()| {
        anyhow::anyhow!(
            "inline package module specifier '{specifier}' is not a valid local file path"
        )
    })?;
    checker
        .check_module_path(&path, &sandbox_root)
        .map_err(|err| {
            anyhow::anyhow!("permission denied loading inline package module '{specifier}': {err}")
        })?;
    Ok(())
}

fn package_config_source(package: &V8PackageModulePlugin) -> anyhow::Result<(String, String)> {
    let Some(adapter) = &package.config_source_adapter else {
        return Ok((String::new(), "return sourceConfig;".to_owned()));
    };
    let mut imports = format!(
        "import * as __cordisConfigInterpolator from {};",
        serde_json::to_string(&adapter.module)?,
    );
    let mut bindings = String::new();
    for (index, binding) in adapter.scope_bindings.iter().enumerate() {
        imports.push_str(&format!(
            "\nimport * as __cordisConfigBinding{index} from {};",
            serde_json::to_string(&binding.module)?,
        ));
        bindings.push_str(&format!(
            "Object.defineProperty(scope, {}, {{ value: __cordisConfigBinding{index}[{}], enumerable: true }});\n",
            serde_json::to_string(&binding.name)?,
            serde_json::to_string(&binding.export)?,
        ));
    }
    let resolution = format!(
        r#"const scope = Object.create(ctx);
{bindings}
const sourceKey = {};
const targetKey = {};
const seen = new WeakSet();
const restore = (value, depth = 0) => {{
  if (!value || typeof value !== 'object') return value;
  if (depth > 64) throw new RangeError('configuration object exceeds maximum nesting depth 64');
  if (seen.has(value)) throw new TypeError('circular reference in configuration object');
  seen.add(value);
  try {{
    if (!Array.isArray(value) && Object.keys(value).length === 1 && Object.hasOwn(value, sourceKey) && typeof value[sourceKey] === 'string') {{
      return {{ [targetKey]: value[sourceKey] }};
    }}
    if (Array.isArray(value)) return value.map((item) => restore(item, depth + 1));
    return Object.fromEntries(Object.entries(value).map(([key, item]) => [key, restore(item, depth + 1)]));
  }} finally {{
    seen.delete(value);
  }}
}};
const interpolate = __cordisConfigInterpolator[{}];
if (typeof interpolate !== 'function') throw new TypeError('configuration interpolator export is not a function');
const resolvedConfig = interpolate(scope, restore(sourceConfig));
const verifyGraph = (value, depth = 0) => {{
  if (!value || typeof value !== 'object') return value;
  const proto = Object.getPrototypeOf(value);
  const isPlain = proto === null || proto === Object.prototype;
  if (!Array.isArray(value) && !isPlain) return value;
  if (depth > 64) throw new RangeError('configuration object exceeds maximum nesting depth 64');
  if (seen.has(value)) throw new TypeError('circular reference in configuration object');
  seen.add(value);
  try {{
    if (Array.isArray(value)) {{
      for (let i = 0; i < value.length; i += 1) verifyGraph(value[i], depth + 1);
    }} else {{
      const keys = Object.keys(value);
      for (let i = 0; i < keys.length; i += 1) {{
        const k = keys[i];
        if (Object.hasOwn(value, k)) verifyGraph(value[k], depth + 1);
      }}
    }}
    return value;
  }} finally {{
    seen.delete(value);
  }}
}};
return verifyGraph(resolvedConfig);"#,
        serde_json::to_string(&adapter.source_key)?,
        serde_json::to_string(&adapter.target_key)?,
        serde_json::to_string(&adapter.export)?,
    );
    Ok((imports, resolution))
}

pub(super) async fn evaluate_package_component_metadata(
    isolate: &mut JsRuntime,
    package: &V8PackageModulePlugin,
    #[cfg(feature = "node-compat")] node_package_resolver: Option<
        &crate::v8_host::node_host::PackageResolver,
    >,
) -> anyhow::Result<PackageMetadata> {
    #[cfg(feature = "node-compat")]
    let resolved_by_node = if let Some(resolver) = node_package_resolver {
        let entry = resolver
            .resolve_package_entry(&package.filesystem_root()?, package.filesystem_subpath()?)?;
        let module = isolate.load_side_es_module(&entry.specifier).await?;
        evaluate_loaded_module(isolate, module, "package component entry").await?;
        Some(entry.specifier)
    } else {
        None
    };
    #[cfg(not(feature = "node-compat"))]
    let resolved_by_node: Option<ModuleSpecifier> = None;
    let entry = if let Some(specifier) = resolved_by_node {
        specifier
    } else if let Some((package_root, package_subpath)) = package.filesystem_source() {
        let entry = resolve_confined_filesystem_package(isolate, package_root, package_subpath)?;
        let module = isolate.load_side_es_module(&entry.specifier).await?;
        evaluate_loaded_module(isolate, module, "package component entry").await?;
        entry.specifier
    } else if let Some(graph) = package.graph() {
        let _lease = isolate
            .op_state()
            .borrow()
            .borrow::<crate::v8_host::PackageGraphRegistry>()
            .install(graph)?;
        let specifier = graph.entry_specifier();
        let result = async {
            let module = isolate.load_side_es_module(&specifier).await?;
            evaluate_loaded_module(isolate, module, "package component entry").await
        }
        .await;
        result?;
        specifier
    } else {
        let (package_root, manifest, entry_source) = package
            .inline()
            .ok_or_else(|| anyhow::anyhow!("prepared package graph was not installed"))?;
        let manifest = cordis_package::PackageReader::new()
            .read(cordis_package::PackageSource::bytes(manifest))?;
        let selected = literal_inject_package_entry(&manifest).map_err(anyhow::Error::msg)?;
        let specifier = ModuleSpecifier::parse(package_root)?.join(selected.as_str())?;
        verify_confined_inline_specifier(isolate, &specifier)?;
        let module = isolate
            .load_side_es_module_from_code(&specifier, entry_source.to_owned())
            .await?;
        evaluate_loaded_module(isolate, module, "package component entry").await?;
        specifier
    };
    let probe = ModuleSpecifier::parse(&format!(
        "file:///cordis-package-prepare-{}.mjs",
        NEXT_PACKAGE_PREPARE_PROBE.fetch_add(1, Ordering::Relaxed)
    ))?;
    let source = format!(
        r#"import {{ ops }} from 'cordis:internal-bridge';
import * as namespace from {};
const component = 'default' in namespace ? namespace.default : namespace;
const callback = typeof component === 'function' ? component : component?.apply;
if (typeof callback !== 'function') throw new TypeError('invalid component, expected function/class/object apply');
function resolveInject(value, result = Object.create(null)) {{
  if (!value) return result;
  if (Array.isArray(value)) {{ for (const name of value) result[name] = true; return result; }}
  if (typeof value === 'object') {{ resolveInject(Object.getPrototypeOf(value), result); for (const name of Object.keys(value)) result[name] = true; }}
  return result;
}}
const names = Object.keys(resolveInject(component.inject));
const metadata = {{ names }};
if ({}) {{
  const GeneratorFunction = function* () {{}}.constructor;
  const AsyncGeneratorFunction = async function* () {{}}.constructor;
  metadata.shape = callback !== component ? 'object'
    : component.prototype && !(component instanceof GeneratorFunction) && !(component instanceof AsyncGeneratorFunction)
      ? 'constructor' : 'function';
  metadata.name = typeof component.name === 'string' && component.name || null;
  metadata.hasConfig = Reflect.has(component, 'Config');
}}
ops.op_record_trace(metadata);"#,
        serde_json::to_string(entry.as_str())?,
        cfg!(feature = "test-support"),
    );
    let module = crate::v8_host::load_host_wrapper_es_module(isolate, &probe, source).await?;
    evaluate_loaded_module(isolate, module, "package component metadata probe").await?;
    let value = take_recorded_trace(isolate).context("component metadata probe did not report")?;
    let names: Vec<String> = serde_json::from_value(value["names"].clone())?;
    Ok(PackageMetadata {
        inject: names.into_iter().fold(InjectSpec::none(), |inject, name| {
            cordis_core::__internal::require_executor_local(
                inject,
                ServiceName::new(name),
                crate::v8_host::service_contract(),
            )
        }),
        #[cfg(feature = "test-support")]
        name: value["name"].as_str().map(str::to_owned),
        #[cfg(feature = "test-support")]
        shape: match value["shape"].as_str() {
            Some("object") => V8ComponentShape::ObjectApply,
            Some("constructor") => V8ComponentShape::Constructor,
            Some("function") => V8ComponentShape::Function,
            _ => anyhow::bail!("unexpected component shape"),
        },
        #[cfg(feature = "test-support")]
        has_config: value["hasConfig"]
            .as_bool()
            .context("missing Config presence")?,
    })
}

pub(super) type PackageActivationFuture = futures::future::LocalBoxFuture<
    'static,
    Result<v8::Global<v8::Value>, Box<deno_core::error::JsError>>,
>;

pub(super) async fn evaluate_package_module_plugin(
    isolate: &mut JsRuntime,
    instance: u64,
    package: &V8PackageModulePlugin,
    #[cfg(feature = "node-compat")] resolver: Option<&crate::v8_host::node_host::PackageResolver>,
) -> anyhow::Result<crate::v8_host::FixtureEvaluation> {
    let (evaluation, cancel) = start_package_activation(
        isolate,
        instance,
        package,
        #[cfg(feature = "node-compat")]
        resolver,
    )
    .await?;
    let result = isolate
        .with_event_loop_promise(evaluation, Default::default())
        .await
        .map(|_| ())
        .context("evaluate package activation task");
    if result.is_err() {
        drop(isolate.call(&cancel));
    }
    finish_package_activation(isolate, instance, package, result)
}

pub(super) async fn start_package_activation(
    isolate: &mut JsRuntime,
    instance: u64,
    package_plugin: &V8PackageModulePlugin,
    #[cfg(feature = "node-compat")] node_package_resolver: Option<
        &crate::v8_host::node_host::PackageResolver,
    >,
) -> anyhow::Result<(PackageActivationFuture, v8::Global<v8::Function>)> {
    let is_confined = isolate
        .op_state()
        .borrow()
        .try_borrow::<crate::permissions::JsSandboxState>()
        .is_some();
    if is_confined {
        if package_plugin.config_source_adapter.is_some() {
            anyhow::bail!("config source adapters are not permitted in confined sandbox mode");
        }
        if package_plugin.loader_occurrence_id.is_some() {
            anyhow::bail!("loader occurrence hooks are not permitted in confined sandbox mode");
        }
    }
    let config = package_plugin
        .config
        .as_ref()
        .map(serde_json::to_string)
        .transpose()?
        .unwrap_or_else(|| "undefined".to_owned());
    let environment_base_url = package_plugin.environment_base_url.clone();
    let loader_occurrence_id = package_plugin.loader_occurrence_id.clone();
    let loader_occurrence_inject = package_plugin.loader_occurrence_inject.clone();
    let (config_imports, config_resolution) = package_config_source(package_plugin)?;
    let mut graph_lease = None;
    #[cfg(feature = "node-compat")]
    let node_entry = if let Some(resolver) = node_package_resolver {
        let entry = resolver.resolve_package_entry(
            &package_plugin.filesystem_root()?,
            package_plugin.filesystem_subpath()?,
        )?;
        let module = isolate
            .load_side_es_module(&entry.specifier)
            .await
            .context("load Node package entry")?;
        Some((
            entry.specifier,
            entry.package_name,
            entry.package_entry,
            module,
        ))
    } else {
        None
    };
    #[cfg(not(feature = "node-compat"))]
    let node_entry: Option<(ModuleSpecifier, String, String, deno_core::ModuleId)> = None;
    let (entry_specifier, package_name, entry_name, entry_module) = if let Some(tuple) = node_entry
    {
        tuple
    } else if let Some((package_root, package_subpath)) = package_plugin.filesystem_source() {
        let entry = resolve_confined_filesystem_package(isolate, package_root, package_subpath)?;
        let module = isolate
            .load_side_es_module(&entry.specifier)
            .await
            .context("load confined filesystem package entry")?;
        (
            entry.specifier,
            entry.package_name,
            entry.package_entry,
            module,
        )
    } else if let Some(graph) = package_plugin.graph() {
        graph_lease = Some(
            isolate
                .op_state()
                .borrow()
                .borrow::<crate::v8_host::PackageGraphRegistry>()
                .install(graph)?,
        );
        let specifier = graph.entry_specifier();
        let module = isolate
            .load_side_es_module(&specifier)
            .await
            .context("load prepared package graph")?;
        (
            specifier,
            graph.entry_package().to_owned(),
            "prepared-graph".to_owned(),
            module,
        )
    } else {
        let (package_root, manifest, entry_source) = package_plugin
            .inline()
            .ok_or_else(|| anyhow::anyhow!("prepared package graph was not installed"))?;
        let package = cordis_package::PackageReader::new()
            .read(cordis_package::PackageSource::bytes(manifest))?;
        let entry = literal_inject_package_entry(&package).map_err(anyhow::Error::msg)?;
        let specifier = ModuleSpecifier::parse(package_root)?.join(entry.as_str())?;
        verify_confined_inline_specifier(isolate, &specifier)?;
        let module = isolate
            .load_side_es_module_from_code(&specifier, entry_source.to_owned())
            .await
            .context("load unchanged package module entry")?;
        (
            specifier,
            package.name().to_owned(),
            entry.as_str().to_owned(),
            module,
        )
    };
    evaluate_loaded_module(isolate, entry_module, "package entry module").await?;
    let service_probe_expr = if is_confined {
        "{}"
    } else {
        "globalThis.__cordisPackageServiceProbe ? await globalThis.__cordisPackageServiceProbe() : {}"
    };
    let specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-v8-package-module-plugin-{instance}.mjs"
    ))?;
    let source = format!(
        r#"import {{ ops, timerOwnership as bridgeTimerOwnership, packageModuleDisposers, loaderHooks }} from 'cordis:internal-bridge';
import * as plugin from {};
{}
import {{ ValidationError }} from 'cordis';
let cancelled = false;
const retirement = Promise.withResolvers();
export function cancel() {{
  cancelled = true;
  retirement.resolve();
}}
export async function activate() {{
try {{
const packageName = {};
const ctx = ops.op_host_context_factory()(BigInt({instance}), undefined, {{ baseUrl: {} }});
const component = 'default' in plugin ? plugin.default : plugin;
const apply = typeof component === 'function' ? component : component?.apply;
const inject = component?.inject ?? [];
const name = typeof component?.name === 'string' && component.name ? component.name : packageName;
if (typeof apply !== 'function') throw new TypeError('unsupported normalized package component');
if (Array.isArray(inject)) {{
  for (const service of inject) ctx.fiber.inject[service] ??= null;
}} else {{
  for (const service in inject) ctx.fiber.inject[service] = inject[service] ?? null;
}}
for (const service of Array.isArray(inject) ? inject : Object.keys(inject)) if (!(service in ctx)) throw new Error(`required ${{service}} Service did not resolve through core`);
const GeneratorFunction = function* () {{}}.constructor;
const AsyncGeneratorFunction = async function* () {{}}.constructor;
const constructor = typeof component === 'function' && component.prototype && !(component instanceof GeneratorFunction) && !(component instanceof AsyncGeneratorFunction);
let disposer;
const sourceConfig = {};
const loaderOccurrenceId = {};
const loaderOccurrenceInject = {};
if (loaderOccurrenceId !== null) {{
  const loaderOptions = Object.freeze({{
    id: loaderOccurrenceId,
    name: packageName,
    ...(loaderOccurrenceInject.length ? {{ inject: loaderOccurrenceInject }} : {{}}),
    ...(sourceConfig === undefined ? {{}} : {{ config: sourceConfig }}),
  }});
  loaderHooks.begin?.(loaderOccurrenceId, Object.freeze({{
    instance: BigInt({instance}),
    ctx,
    options: loaderOptions,
  }}));
}}
const resolvedConfig = (() => {{
  {}
}})();
const resolveConfig = (schema, input) => {{
  const runtime = {{ Config: schema }};
  if (!runtime.Config) return input;
  const result = runtime.Config['~standard'].validate(input);
  if ('then' in result) throw new TypeError('Async config validation is not supported');
  if (result.issues) throw new ValidationError(result.issues);
  return result.value;
}};
const initialize = () => {{
if (constructor) {{
  const config = resolveConfig(component.Config, resolvedConfig);
  ctx.fiber.config = resolvedConfig;
  ctx.fiber.effectiveConfig = config;
  ctx.fiber.runtime = Object.freeze({{ name, callback: component, target: component, Config: component.Config }});
  const value = new component(ctx, config);
  for (const hook of value?.[Symbol.for('cordis.initHooks')] ?? []) hook();
  disposer = value?.[Symbol.for('cordis.init')]?.();
}} else {{
  const config = resolveConfig(component?.Config, resolvedConfig);
  ctx.fiber.config = resolvedConfig;
  ctx.fiber.effectiveConfig = config;
  ctx.fiber.runtime = Object.freeze({{ name, callback: apply, target: component, Config: component?.Config }});
  disposer = apply(ctx, config);
}}
  return disposer;
}};
const timerOwnership = bridgeTimerOwnership;
let registeredDisposer;
const registerDisposer = () => {{
  disposer = initialize();
  const cleanup = timerOwnership && disposer !== null && typeof disposer === 'object' && 'then' in disposer
    ? Promise.race([disposer, retirement.promise])
    : disposer;
  registeredDisposer = ctx.effect(() => cleanup, `${{name}}.cleanup`);
  return registeredDisposer;
}};
if (timerOwnership) {{
  await timerOwnership.activate(BigInt({instance}), registerDisposer);
}} else {{
  await registerDisposer();
}}
if (cancelled) return;
if (loaderOccurrenceId !== null) {{
  const loaderOptions = Object.freeze({{
    id: loaderOccurrenceId,
    name: packageName,
    ...(loaderOccurrenceInject.length ? {{ inject: loaderOccurrenceInject }} : {{}}),
    ...(sourceConfig === undefined ? {{}} : {{ config: sourceConfig }}),
  }});
  const occurrence = Object.freeze({{
    instance: BigInt({instance}),
    ctx,
    options: loaderOptions,
  }});
  loaderHooks.commit?.(loaderOccurrenceId, occurrence);
}}
packageModuleDisposers.set(BigInt({instance}), registeredDisposer);
const serviceTrace = {service_probe_expr};
if (cancelled) return;
ops.op_record_correlated_trace(BigInt({instance}), {{
  name, inject,
  package: packageName,
  packageEntry: {},
  moduleEvaluated: true,
  applied: true,
  capabilities: {{
    timers: typeof setTimeout === 'function',
    microtasks: typeof queueMicrotask === 'function',
    url: typeof URL === 'function' && typeof URLSearchParams === 'function',
    abort: typeof AbortController === 'function' && typeof AbortSignal === 'function',
    ...(typeof ReadableStream === 'function' ? {{
      streams: true,
      blob: typeof Blob === 'function' && typeof File === 'function',
      fetchData: typeof FormData === 'function' && typeof Headers === 'function' && typeof Request === 'function' && typeof Response === 'function',
      fetch: typeof fetch === 'function',
    }} : {{}}),
  }},
  ...serviceTrace,
}});
}} catch (error) {{
  if (cancelled) return;
  let name;
  let message = 'JavaScript package activation threw an unprintable value';
  let stack;
  try {{
    if (error?.name !== undefined) name = String(error.name);
  }} catch {{}}
  try {{
    message = String(error?.message ?? error);
  }} catch {{}}
  try {{
    if (error?.stack !== undefined) stack = String(error.stack);
  }} catch {{}}
  ops.op_record_correlated_trace(BigInt({instance}), {{
    __cordisPackageActivationError: {{
      name,
      message,
      stack,
    }},
  }});
}}
}}
"#,
        serde_json::to_string(entry_specifier.as_str())?,
        config_imports,
        serde_json::to_string(&package_name)?,
        serde_json::to_string(
            environment_base_url
                .as_deref()
                .unwrap_or(entry_specifier.as_str()),
        )?,
        config,
        serde_json::to_string(&loader_occurrence_id)?,
        serde_json::to_string(&loader_occurrence_inject)?,
        config_resolution,
        serde_json::to_string(&entry_name)?,
    );
    let module = crate::v8_host::load_host_wrapper_es_module(isolate, &specifier, source)
        .await
        .context("load function Plugin package-module-plugin module")?;
    evaluate_loaded_module(isolate, module, "package activation wrapper").await?;
    let namespace = isolate.get_module_namespace(module)?;
    let (activate, cancel) = {
        deno_core::scope!(scope, isolate);
        let namespace = v8::Local::new(scope, namespace);
        let function = |scope: &mut v8::PinScope<'_, '_>, name| {
            let key = v8::String::new(scope, name).expect("package wrapper export name");
            let value = namespace
                .get(scope, key.into())
                .context("read package wrapper export")?;
            let function = v8::Local::<v8::Function>::try_from(value)
                .context("package wrapper export is not a function")?;
            Ok::<_, anyhow::Error>(v8::Global::new(scope, function))
        };
        (function(scope, "activate")?, function(scope, "cancel")?)
    };
    if let Some(lease) = graph_lease {
        let state = isolate.op_state();
        let previous = state
            .borrow_mut()
            .borrow_mut::<crate::v8_host::DomainState>()
            .package_graph_leases
            .insert(instance, lease);
        assert!(previous.is_none(), "package graph lease already installed");
    }
    Ok((Box::pin(isolate.call(&activate)), cancel))
}

pub(super) fn finish_package_activation(
    isolate: &mut JsRuntime,
    instance: u64,
    package: &V8PackageModulePlugin,
    result: anyhow::Result<()>,
) -> anyhow::Result<crate::v8_host::FixtureEvaluation> {
    let trace = crate::v8_host::take_correlated_trace(isolate, instance);
    let result = result.and_then(|()| {
        let trace = trace.context("package activation did not publish its trace")?;
        if let Some(error) = trace.get("__cordisPackageActivationError") {
            anyhow::bail!("{error}");
        }
        Ok(function_plugin_evaluation(isolate, trace))
    });
    if let Err(primary) = result {
        if package.loader_occurrence_id.is_some()
            && let Err(abort_err) =
                crate::v8_host::invoke_loader_occurrence_abort(isolate, instance)
        {
            return Err(anyhow::anyhow!(
                "{primary:#}; additionally failed to abort loader occurrence {instance}: {abort_err:#}"
            ));
        }
        return Err(primary);
    }
    result
}

pub(super) async fn evaluate_package_module_plugin_disposal(
    isolate: &mut JsRuntime,
    instance: u64,
) -> anyhow::Result<crate::v8_host::FixtureEvaluation> {
    let specifier = ModuleSpecifier::parse(&format!(
        "file:///cordis-v8-literal-inject-package-close-{instance}.mjs"
    ))?;
    let source = format!(
        r#"import {{ ops, packageModuleDisposers, loaderHooks }} from 'cordis:internal-bridge';
const key = BigInt({instance});
const disposer = packageModuleDisposers.get(key);
try {{
  if (typeof disposer === 'function') {{
    await disposer();
  }}
  ops.op_record_trace({{ packageModuleClosed: true, asyncDisposerAwaited: typeof disposer === 'function' }});
}} finally {{
  packageModuleDisposers.delete(key);
  loaderHooks.remove?.(key);
}}
"#,
    );
    evaluate_package_operation_until_settled(isolate, specifier, source, "package-module-close")
        .await
}
