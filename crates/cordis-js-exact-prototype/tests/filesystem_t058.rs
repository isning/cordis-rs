//! T058 trusted host filesystem and path profile.
#[path = "support/runtime_packages.rs"]
mod runtime_packages;
use runtime_packages::PackageFixture;

use cordis_core::{Context, FiberState, Plugin, PreparedPlugin};
use cordis_executor::ForeignPlugin;
use cordis_js_exact_prototype::{
    V8ActorExecutor, V8ActorTerminal, V8CompatibilityDomainId, V8EnvironmentProfile, V8GuestConfig,
};
use std::{
    fs,
    ops::Deref,
    path::{Path, PathBuf},
    sync::Arc,
};

struct OwnedTemp(PathBuf);
impl OwnedTemp {
    fn new(label: &str) -> Self {
        for _ in 0..64 {
            let mut nonce = [0_u8; 16];
            getrandom::fill(&mut nonce).unwrap();
            let suffix = nonce
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>();
            let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../../target")
                .join(format!("cordis-t058-{label}-{suffix}"));
            let mut builder = fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt as _;
                builder.mode(0o700);
            }
            match builder.create(&path) {
                Ok(()) => return Self(path),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => panic!("create private T058 temp: {error}"),
            }
        }
        panic!("could not allocate private T058 temp")
    }
}
impl Deref for OwnedTemp {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.0
    }
}
impl Drop for OwnedTemp {
    fn drop(&mut self) {
        if self.0.exists() {
            fs::remove_dir_all(&self.0).expect("remove owned T058 temp")
        }
    }
}

fn package(source: &str) -> PackageFixture {
    PackageFixture::new(
        br#"{"name":"t058","type":"module","exports":"./index.js"}"#,
        "index.js",
        source,
    )
}

fn guest_path(path: &Path) -> String {
    serde_json::to_string(path).expect("fixture path is a JavaScript string")
}

async fn assert_no_filesystem_ops(executor: &V8ActorExecutor) {
    assert_eq!(
        executor.observe_runtime_resources().await.unwrap()["filesystemInFlight"],
        0
    );
}

async fn activate(
    label: &str,
    profile: V8EnvironmentProfile,
    source: &str,
) -> (
    Arc<V8ActorExecutor>,
    cordis_core::FiberHandle,
    PackageFixture,
) {
    let domain = V8CompatibilityDomainId::new(format!("fixture/t058-{label}")).unwrap();
    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain(
            domain.clone(),
            cordis_js_exact_prototype::V8CompatibilityDomainOptions::default()
                .with_environment(profile),
        )
        .unwrap(),
    );
    let base = ForeignPlugin::new(format!("fixture/t058-{label}"), Arc::clone(&executor));
    let fixture = package(source);
    let definition = Plugin::prepare(
        &base,
        V8GuestConfig::package_module_plugin(domain, fixture.plugin()),
    )
    .unwrap();
    let fiber = Context::new()
        .spawn(PreparedPlugin::from_input(base, definition))
        .await
        .unwrap();
    (executor, fiber, fixture)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn host_filesystem_roundtrips_bytes_and_releases_async_ledger() {
    let root = OwnedTemp::new("round'trip");
    let source = format!(
        r#"import 'cordis'; import {{mkdir,readFile,rename,writeFile}} from 'node:fs/promises'; import {{join,dirname}} from 'node:path'; export const name='t058'; export const inject=[]; export async function apply(){{const dir=join({},'config');const temp=join(dir,'next.tmp');const path=join(dir,'profile.yml');await mkdir(dirname(path),{{recursive:true}});await writeFile(temp,'value: 58\n',{{flag:'wx'}});await rename(temp,path);const value=await readFile(path,'utf8');const binaryPath=join(dir,'bytes');await writeFile(binaryPath,new Uint8Array([0,255,1]));const binary=Array.from(await readFile(binaryPath));globalThis.__cordisPackageServiceProbe=()=>({{path,value,binary}})}}"#,
        guest_path(&root)
    );
    let (executor, fiber, _fixture) =
        activate("normal", V8EnvironmentProfile::WebT059, &source).await;
    assert_eq!(fiber.state(), FiberState::Active);
    assert_eq!(
        executor.snapshot().last_trace().unwrap()["value"],
        "value: 58\n"
    );
    assert_eq!(
        executor.snapshot().last_trace().unwrap()["binary"],
        serde_json::json!([0, 255, 1])
    );
    assert!(
        executor.snapshot().last_trace().unwrap()["path"]
            .as_str()
            .unwrap()
            .ends_with("/config/profile.yml")
    );
    assert_no_filesystem_ops(&executor).await;
    assert_eq!(
        fs::read(root.join("config/profile.yml")).unwrap(),
        b"value: 58\n"
    );
    assert_eq!(fs::read(root.join("config/bytes")).unwrap(), [0, 255, 1]);
    assert!(!root.join("config/next.tmp").exists());
    fiber.dispose().await.unwrap();
    assert_no_filesystem_ops(&executor).await;
    executor.release_owner_lease().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn host_paths_and_parent_components_keep_node_semantics() {
    let root = OwnedTemp::new("parent");
    fs::create_dir_all(root.join("child")).unwrap();
    fs::write(root.join("value"), "host").unwrap();
    let path = root.join("child/../value");
    let source = format!(
        r#"import 'cordis'; import {{readFile}} from 'node:fs/promises'; import {{relative}} from 'node:path'; export const name='t058'; export const inject=[]; export async function apply(){{const value=await readFile({},'utf8');const missing={};let shape;try{{await readFile(missing)}}catch(error){{shape=[error.code,error.errno,error.path,error.syscall]}}const relatives=[relative('/','/'),relative('/a','/a'),relative('/a','/a/b'),relative('/a/b','/a')];globalThis.__cordisPackageServiceProbe=()=>({{value,shape,relatives}})}}"#,
        guest_path(&path),
        guest_path(&root.join("missing"))
    );
    let (executor, fiber, _fixture) =
        activate("traversal", V8EnvironmentProfile::WebT059, &source).await;
    assert_eq!(executor.snapshot().last_trace().unwrap()["value"], "host");
    assert_eq!(
        executor.snapshot().last_trace().unwrap()["shape"],
        serde_json::json!(["ENOENT", -2, root.join("missing").to_string_lossy(), "open"])
    );
    assert_eq!(
        executor.snapshot().last_trace().unwrap()["relatives"],
        serde_json::json!(["", "", "b", ".."])
    );
    fiber.dispose().await.unwrap();
    executor.release_owner_lease().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn activation_failure_restart_dispose_and_shutdown_leave_no_inflight_ops() {
    let turnover = OwnedTemp::new("turnover");
    let source = format!(
        r#"import 'cordis'; import {{mkdir,writeFile}} from 'node:fs/promises'; export const name='turnover'; export const inject=[]; export async function apply(){{await mkdir({},{{recursive:true}});await writeFile({},'ok')}}"#,
        guest_path(&turnover),
        guest_path(&turnover.join("value"))
    );
    let (executor, fiber, _fixture) =
        activate("turnover", V8EnvironmentProfile::WebT059, &source).await;
    assert_no_filesystem_ops(&executor).await;
    fiber.restart().await.unwrap();
    assert_no_filesystem_ops(&executor).await;
    fiber.dispose().await.unwrap();
    assert_no_filesystem_ops(&executor).await;
    executor.release_owner_lease().await.unwrap();

    let failure_root = OwnedTemp::new("failure");
    let failure_path = failure_root.join("value");
    let failure = format!(
        r#"import 'cordis'; import {{writeFile}} from 'node:fs/promises'; export const name='failure'; export const inject=[]; export async function apply(){{await writeFile({},'x');throw new Error('after filesystem')}}"#,
        guest_path(&failure_path)
    );
    let domain = V8CompatibilityDomainId::new("fixture/t058-failure").unwrap();
    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain(
            domain.clone(),
            cordis_js_exact_prototype::V8CompatibilityDomainOptions::default()
                .with_environment(V8EnvironmentProfile::WebT059),
        )
        .unwrap(),
    );
    let base = ForeignPlugin::new("fixture/t058-failure", Arc::clone(&executor));
    let fixture = package(&failure);
    let definition = Plugin::prepare(
        &base,
        V8GuestConfig::package_module_plugin(domain, fixture.plugin()),
    )
    .unwrap();
    let error = Context::new()
        .spawn(PreparedPlugin::from_input(base, definition))
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("after filesystem"), "{error}");
    assert_no_filesystem_ops(&executor).await;
    executor.release_owner_lease().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_filesystem_failure_balances_inflight_and_preserves_error() {
    let filesystem = OwnedTemp::new("native-error");
    let path = guest_path(&filesystem.join("missing"));
    let source = format!(
        "import {{ readFile }} from 'node:fs/promises'; export async function apply() {{ await readFile({path}); }}"
    );
    let domain = V8CompatibilityDomainId::new("fixture/t058-join-failure").unwrap();
    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain(
            domain.clone(),
            cordis_js_exact_prototype::V8CompatibilityDomainOptions::default()
                .with_environment(V8EnvironmentProfile::WebT059),
        )
        .unwrap(),
    );
    let base = ForeignPlugin::new("fixture/t058-join-failure", Arc::clone(&executor));
    let fixture = package(&source);
    let definition = Plugin::prepare(
        &base,
        V8GuestConfig::package_module_plugin(domain, fixture.plugin()),
    )
    .unwrap();
    let error = Context::new()
        .spawn(PreparedPlugin::from_input(base, definition))
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("ENOENT"), "{error}");
    assert_no_filesystem_ops(&executor).await;
    assert_eq!(executor.snapshot().terminal(), V8ActorTerminal::Running);
    executor.release_owner_lease().await.unwrap();
    assert_eq!(executor.snapshot().terminal(), V8ActorTerminal::Closed);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "dedicated verifier requires pinned DSH checkout"]
async fn unchanged_dsh_atomic_write_executes_real_lock_and_replace_workflow() {
    let upstream = std::path::PathBuf::from(
        std::env::var_os("CORDIS_T058_DSH_ROOT").expect("missing pinned DSH root"),
    )
    .canonicalize()
    .unwrap();
    let fixture = OwnedTemp::new("atomic");
    let target = fixture.join("profile.yml");
    fs::write(&target, "old: true\n").unwrap();
    let mut exited = std::process::Command::new("true").spawn().unwrap();
    let exited_pid = exited.id();
    assert!(exited.wait().unwrap().success());
    fs::write(
        format!("{}.lock", target.display()),
        format!("{exited_pid}\n"),
    )
    .unwrap();
    let caller = PackageFixture::new(
        include_bytes!("../fixtures/dsh/t058-caller/package.json"),
        "index.js",
        include_str!("../fixtures/dsh/t058-caller/index.js")
            .replace("apply()", "apply(_ctx, config)")
            .replace("Deno.core.ops.op_t058_acceptance_path()", "config.path"),
    );
    caller.link_dependency(
        "@deepseek-ai/dsh-atomic-write",
        &upstream.join("packages/util/atomic-write"),
    );
    let domain = V8CompatibilityDomainId::new("fixture/t058-real-atomic").unwrap();
    let executor = Arc::new(
        V8ActorExecutor::start_compatibility_domain(
            domain.clone(),
            cordis_js_exact_prototype::V8CompatibilityDomainOptions::default()
                .with_environment(V8EnvironmentProfile::WebT059),
        )
        .unwrap(),
    );
    let base = ForeignPlugin::new("fixture/t058-real-atomic", Arc::clone(&executor));
    let definition = Plugin::prepare(
        &base,
        V8GuestConfig::package_module_plugin(
            domain,
            caller
                .plugin()
                .with_config(serde_json::json!({"path": target})),
        ),
    )
    .unwrap();
    let fiber = Context::new()
        .spawn(PreparedPlugin::from_input(base, definition))
        .await
        .unwrap();
    assert_eq!(
        executor.snapshot().last_trace().unwrap()["value"],
        "value: 58\n"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    assert_no_filesystem_ops(&executor).await;
    assert!(!std::path::Path::new(&format!("{}.lock", target.display())).exists());
    fiber.dispose().await.unwrap();
    executor.release_owner_lease().await.unwrap();
}
