//! Lightweight in-memory [`RuntimeBackend`] mocks for zero-VM `cordis-loader` tests.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use cordis_core::{Context, InjectSpec, Plugin, PreparedPlugin};
use cordis_loader::backend::{
    ArtifactProbe, BackendCapabilities, BackendLoadError, BackendLoadRequest, BoxFuture,
    RuntimeBackend, SandboxLevel,
};
use cordis_loader::routing::UnifiedArtifactResolver;
use parking_lot::Mutex;

const WASM_COMPONENT_MAGIC: [u8; 8] = [0x00, b'a', b's', b'm', 0x0d, 0x00, 0x01, 0x00];
const CORE_WASM_MAGIC: [u8; 8] = [0x00, b'a', b's', b'm', 0x01, 0x00, 0x00, 0x00];

pub(crate) fn core_wasm_bytes(tag: u8) -> Vec<u8> {
    let mut b = CORE_WASM_MAGIC.to_vec();
    b.push(tag);
    b
}

pub(crate) fn component_wasm_bytes(tag: u8) -> Vec<u8> {
    let mut b = WASM_COMPONENT_MAGIC.to_vec();
    b.push(tag);
    b
}

pub(crate) fn fake_elf_bytes(tag: u8) -> Vec<u8> {
    let mut b = b"\x7fELF\x02\x01\x01\x00".to_vec();
    b.push(tag);
    b
}

#[derive(Clone, Default)]
pub(crate) struct MockBackendStats {
    pub prepare_calls: Arc<AtomicUsize>,
    pub live_instances: Arc<AtomicUsize>,
    pub reclaim_calls: Arc<AtomicUsize>,
    pub saw_staged_lease: Arc<AtomicBool>,
    pub fail_next_prepare: Arc<AtomicBool>,
    pub fail_next_activate: Arc<AtomicBool>,
    pub last_plugin_config: Arc<Mutex<HashMap<String, String>>>,
    pub last_sha256: Arc<Mutex<HashMap<String, String>>>,
}

pub(crate) struct MockPlugin {
    name: String,
    fail_activate: bool,
    live: Arc<AtomicUsize>,
}

impl Plugin for MockPlugin {
    type Config = String;
    type Input = String;
    type PrepareError = std::io::Error;
    type ApplyError = std::io::Error;

    fn name(&self) -> std::borrow::Cow<'_, str> {
        std::borrow::Cow::Borrowed(&self.name)
    }

    fn inject(&self) -> InjectSpec {
        InjectSpec::none()
    }

    fn prepare(&self, config: Self::Config) -> Result<Self::Input, Self::PrepareError> {
        Ok(config)
    }

    async fn apply(&self, ctx: Context, _input: &Self::Input) -> Result<(), Self::ApplyError> {
        if self.fail_activate {
            return Err(std::io::Error::other("mock activate failure"));
        }
        self.live.fetch_add(1, Ordering::SeqCst);
        let live = Arc::clone(&self.live);
        let _ = ctx.effect(move || async move {
            live.fetch_sub(1, Ordering::SeqCst);
        });
        Ok(())
    }
}

#[derive(Clone)]
pub(crate) struct MockBackend {
    id: &'static str,
    caps: BackendCapabilities,
    pub stats: MockBackendStats,
}

impl MockBackend {
    pub(crate) fn wasm() -> Self {
        Self {
            id: "mock-wasm",
            caps: BackendCapabilities {
                sandboxing: SandboxLevel::WasmSandboxed,
                requires_staged_lease: false,
            },
            stats: MockBackendStats::default(),
        }
    }

    pub(crate) fn js() -> Self {
        Self {
            id: "mock-js",
            caps: BackendCapabilities {
                sandboxing: SandboxLevel::JsIsolated,
                requires_staged_lease: false,
            },
            stats: MockBackendStats::default(),
        }
    }

    pub(crate) fn native() -> Self {
        Self {
            id: "mock-native",
            caps: BackendCapabilities {
                sandboxing: SandboxLevel::UnsandboxedNative,
                requires_staged_lease: true,
            },
            stats: MockBackendStats::default(),
        }
    }
}

impl RuntimeBackend for MockBackend {
    fn backend_id(&self) -> &'static str {
        self.id
    }

    fn capabilities(&self) -> BackendCapabilities {
        self.caps
    }

    fn supports_bundle_target(&self, target: &str, abi: &str) -> bool {
        let t = target.to_ascii_lowercase();
        let a = abi.to_ascii_lowercase();
        match self.caps.sandboxing {
            SandboxLevel::WasmSandboxed => {
                t == "wasm" && matches!(a.as_str(), "wasm-component-v1" | "core-wasm-v1")
            }
            SandboxLevel::JsIsolated => {
                t.starts_with("js") || t.starts_with("node") || t.starts_with("v8")
            }
            SandboxLevel::UnsandboxedNative => {
                t == "native" && matches!(a.as_str(), "stabby-v1" | "c-abi-v1")
            }
        }
    }

    fn matches(&self, probe: &ArtifactProbe<'_>) -> bool {
        if let Some((t, a)) = probe.target_abi {
            return self.supports_bundle_target(t, a);
        }
        match self.caps.sandboxing {
            SandboxLevel::WasmSandboxed => {
                probe.header_bytes.starts_with(&WASM_COMPONENT_MAGIC)
                    || probe.header_bytes.starts_with(&CORE_WASM_MAGIC)
            }
            SandboxLevel::JsIsolated => {
                probe
                    .extension
                    .is_some_and(|e| matches!(e, "js" | "mjs" | "cjs" | "ts" | "mts" | "cts"))
                    || probe
                        .display_path
                        .is_some_and(|p| p.join("package.json").is_file())
            }
            SandboxLevel::UnsandboxedNative => {
                probe
                    .extension
                    .is_some_and(|e| matches!(e, "so" | "dylib" | "dll"))
                    || probe.header_bytes.starts_with(b"\x7fELF")
            }
        }
    }

    fn prepare<'a>(
        &'a self,
        request: BackendLoadRequest<'a>,
    ) -> BoxFuture<'a, Result<PreparedPlugin, BackendLoadError>> {
        self.stats.prepare_calls.fetch_add(1, Ordering::SeqCst);
        if request.staged_lease.is_some() {
            self.stats.saw_staged_lease.store(true, Ordering::SeqCst);
        }
        let key_id = request.plugin_id.unwrap_or(request.logical_key).to_owned();
        if let Some(bytes) = request.verified_bytes {
            let digest = cordis_bundle::sha256_of(bytes);
            self.stats
                .last_sha256
                .lock()
                .insert(key_id.clone(), digest.to_hex());
        }
        let config_str = serde_json::to_string(&request.config).unwrap_or_default();
        self.stats
            .last_plugin_config
            .lock()
            .insert(key_id.clone(), config_str.clone());

        let fail_prepare = self.stats.fail_next_prepare.swap(false, Ordering::SeqCst);
        let fail_activate = self.stats.fail_next_activate.swap(false, Ordering::SeqCst);
        let live = Arc::clone(&self.stats.live_instances);
        let backend_name = self.id;

        Box::pin(async move {
            if fail_prepare {
                return Err(BackendLoadError::Backend {
                    backend: backend_name,
                    source: Box::new(std::io::Error::other("mock prepare failure")),
                });
            }
            let plugin = MockPlugin {
                name: key_id,
                fail_activate,
                live,
            };
            let input = plugin
                .prepare(config_str)
                .map_err(|e| BackendLoadError::Backend {
                    backend: backend_name,
                    source: Box::new(e),
                })?;
            Ok(PreparedPlugin::from_input(plugin, input))
        })
    }

    fn reclaim_idle(&self, _min_idle: Duration) -> BoxFuture<'_, usize> {
        let count = Arc::clone(&self.stats.reclaim_calls);
        Box::pin(async move {
            count.fetch_add(1, Ordering::SeqCst);
            1
        })
    }
}

pub(crate) fn register_all_mock_backends(
    resolver: &UnifiedArtifactResolver,
) -> (MockBackend, MockBackend, MockBackend) {
    let wasm = MockBackend::wasm();
    let js = MockBackend::js();
    let native = MockBackend::native();
    resolver.register_backend(wasm.clone());
    resolver.register_backend(js.clone());
    resolver.register_backend(native.clone());
    (wasm, js, native)
}
