//! [`RuntimeBackend`] implementation for WebAssembly (`wasm-component-v1` and `core-wasm-v1`).

use std::sync::Arc;

use cordis_core::{InjectSpec, PreparedPlugin};
use cordis_foreign::CodecId;
use cordis_loader::backend::{
    ArtifactProbe, BackendCapabilities, BackendLoadError, BackendLoadRequest, BoxFuture,
    RuntimeBackend, SandboxLevel,
};
use cordis_loader::plan::InjectEntry;

use crate::wasm_executor::{WasmComponentDefinition, WasmtimeExecutor};

/// WebAssembly runtime backend powered by Wasmtime (Component Model and Core Wasm).
#[derive(Clone)]
pub struct WasmBackend {
    executor: Arc<WasmtimeExecutor>,
}

impl WasmBackend {
    /// Creates a new [`WasmBackend`] backed by a fresh [`WasmtimeExecutor`].
    pub fn new() -> Result<Self, crate::wasm_executor::WasmLoadError> {
        Ok(Self {
            executor: Arc::new(WasmtimeExecutor::new()?),
        })
    }

    /// Creates a new [`WasmBackend`] wrapping an existing [`WasmtimeExecutor`].
    #[must_use]
    pub fn with_executor(executor: Arc<WasmtimeExecutor>) -> Self {
        Self { executor }
    }

    /// Returns the underlying [`WasmtimeExecutor`].
    #[must_use]
    pub fn executor(&self) -> &Arc<WasmtimeExecutor> {
        &self.executor
    }
}

fn build_inject_spec(entries: &[InjectEntry]) -> Result<InjectSpec, BackendLoadError> {
    let mut spec = InjectSpec::default();
    for entry in entries {
        match entry {
            InjectEntry::Required(name) | InjectEntry::Configured { service: name, .. } => {
                if name.trim().is_empty() {
                    return Err(BackendLoadError::InvalidArtifact {
                        backend: "wasm",
                        detail: "inject service name must not be empty".to_owned(),
                    });
                }
                spec = spec.require(name.clone());
            }
        }
    }
    Ok(spec)
}

impl RuntimeBackend for WasmBackend {
    fn backend_id(&self) -> &'static str {
        "wasm"
    }

    fn live_instance_count(&self) -> usize {
        self.executor.live_store_count()
    }

    fn capabilities(&self) -> BackendCapabilities {
        BackendCapabilities {
            sandboxing: SandboxLevel::WasmSandboxed,
            requires_staged_lease: false,
        }
    }

    fn supports_bundle_target(&self, target: &str, abi: &str) -> bool {
        target == "wasm" && matches!(abi, "wasm-component-v1" | "core-wasm-v1")
    }

    fn matches(&self, probe: &ArtifactProbe<'_>) -> bool {
        if let Some((target, abi)) = probe.target_abi {
            return self.supports_bundle_target(target, abi);
        }
        if probe.extension == Some("wasm") {
            return true;
        }
        probe.header_bytes.starts_with(b"\x00asm")
    }

    fn prepare<'a>(
        &'a self,
        req: BackendLoadRequest<'a>,
    ) -> BoxFuture<'a, Result<PreparedPlugin, BackendLoadError>> {
        let logical_key = req.logical_key.to_owned();
        let display_path = req.display_path.map(std::path::Path::to_path_buf);
        let file_stamp = req.file_stamp;
        let verified_bytes = req.verified_bytes.map(<[u8]>::to_vec);
        let target_abi = req.target_abi.map(|(t, a)| (t.to_owned(), a.to_owned()));
        let wasm_extension = req.wasm_extension.cloned();
        let config = req.config;
        let inject = req.inject.to_vec();
        let authority = req.authority;
        let executor = Arc::clone(&self.executor);

        Box::pin(async move {
            if let Some((ref target, ref abi)) = target_abi
                && !(target == "wasm"
                    && matches!(abi.as_str(), "wasm-component-v1" | "core-wasm-v1"))
            {
                return Err(BackendLoadError::AbiMismatch {
                    backend: "wasm",
                    detail: format!("unsupported bundle target/abi `{target}`/`{abi}`"),
                });
            }

            let config_bytes =
                serde_json::to_vec(&config).map_err(|err| BackendLoadError::InvalidArtifact {
                    backend: "wasm",
                    detail: format!("failed to serialize plugin config: {err}"),
                })?;

            let mut def = match verified_bytes {
                Some(bytes) => {
                    WasmComponentDefinition::from_bytes(&logical_key, &logical_key, bytes)
                        .map(|d| d.with_file_stamp(file_stamp))
                }
                None => match display_path {
                    Some(path) => {
                        WasmComponentDefinition::from_file(&logical_key, &logical_key, &path)
                    }
                    None => {
                        return Err(BackendLoadError::InvalidArtifact {
                            backend: "wasm",
                            detail: "wasm backend requires verified bytes or an artifact path"
                                .to_owned(),
                        });
                    }
                },
            }
            .map_err(|err| BackendLoadError::InvalidArtifact {
                backend: "wasm",
                detail: err.to_string(),
            })?
            .with_config(CodecId::Json, config_bytes)
            .with_authority(authority);

            if let Some(ref ext) = wasm_extension {
                def = def.with_bundle_extension(ext);
            }
            if !inject.is_empty() {
                def = def.with_inject(vec![build_inject_spec(&inject)?]);
            }

            executor
                .prepare_plugin(def)
                .map_err(|err| BackendLoadError::Backend {
                    backend: "wasm",
                    source: Box::new(err),
                })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wasm_backend_contract_metadata_and_matching() {
        let backend = WasmBackend::new().expect("default WasmBackend constructs cleanly");
        assert_eq!(backend.backend_id(), "wasm");
        assert_eq!(
            backend.capabilities().sandboxing,
            SandboxLevel::WasmSandboxed
        );
        assert!(!backend.capabilities().requires_staged_lease);
        assert!(backend.supports_bundle_target("wasm", "wasm-component-v1"));
        assert!(backend.supports_bundle_target("wasm", "core-wasm-v1"));
        assert!(!backend.supports_bundle_target("native", "stabby-v1"));
        assert!(backend.matches(&ArtifactProbe {
            display_path: Some(std::path::Path::new("plugin.wasm")),
            extension: Some("wasm"),
            target_abi: None,
            header_bytes: b"",
        }));
        assert!(backend.matches(&ArtifactProbe {
            display_path: None,
            extension: None,
            target_abi: None,
            header_bytes: b"\x00asm\x01\x00\x00\x00",
        }));
        assert!(!backend.matches(&ArtifactProbe {
            display_path: Some(std::path::Path::new("libfoo.so")),
            extension: Some("so"),
            target_abi: None,
            header_bytes: b"\x7fELF",
        }));
    }
}
