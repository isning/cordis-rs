//! Unified `cordis-loader` polyglot artifact routing & conformance matrix.
use crate::harness::{self, cordis_test};

use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use cordis_backend_native::NativeUnloadPolicy;
use cordis_core::service::{PortableContract, ServiceName};
use cordis_core::{Context, FiberState, Plugin, PreparedPlugin};
use cordis_foreign::{
    CodecId, CodecRequest, CodecResponse, CodecSet, ForeignContext, ForeignInstance, ForeignPlugin,
    PluginExecutor, bind_codec_service, provide_codec_service,
};
use cordis_loader::outcome::EntryOutcome;
use cordis_loader::plan::{InjectEntry, IsolateEntry, LoadPlanBuilder, PluginEntry, RealmPolicy};
use cordis_loader::routing::{ArtifactKind, UnifiedArtifactResolver, detect_artifact_kind};
use parking_lot::Mutex;

/// Generic portable echo provider used for Static Rust and JS-handler lanes.
struct EchoProviderExec {
    service: String,
    calls: Arc<AtomicUsize>,
}

struct EchoProviderInst {
    service: String,
    calls: Arc<AtomicUsize>,
    retained: Mutex<Vec<Box<dyn std::any::Any + Send + Sync>>>,
}

impl ForeignInstance for EchoProviderInst {
    type Error = Infallible;
    fn activate<'a>(
        &'a mut self,
        context: ForeignContext,
    ) -> cordis_foreign::ExecutorFuture<'a, Result<(), Self::Error>> {
        context
            .bind_portable_execution_domain(
                cordis_core::__internal::PortableExecutionDomain::reentrant(),
            )
            .unwrap();
        let contract = PortableContract::new(
            "cordis.portable",
            "codec-v1",
            self.service.as_str(),
            "1.0.0",
            [0u8; 32],
        )
        .expect("contract");
        let calls = Arc::clone(&self.calls);
        let pub_guard = provide_codec_service(
            &context,
            ServiceName::new(self.service.clone()),
            contract,
            CodecSet::polyglot_default(),
            None,
            move |req: CodecRequest| {
                let calls = Arc::clone(&calls);
                Box::pin(async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    Ok(CodecResponse {
                        codec: req.codec,
                        payload: req.payload,
                    })
                })
            },
        )
        .expect("provide echo service");
        self.retained.lock().push(Box::new(pub_guard));
        Box::pin(async { Ok(()) })
    }
    fn close(self) -> cordis_foreign::ExecutorFuture<'static, Result<(), Self::Error>> {
        Box::pin(async move {
            self.retained.lock().clear();
            Ok(())
        })
    }
}

impl PluginExecutor for EchoProviderExec {
    type Config = ();
    type Definition = ();
    type Instance = EchoProviderInst;
    type Error = Infallible;
    fn prepare(&self, _: ()) -> Result<(), Self::Error> {
        Ok(())
    }
    fn instantiate<'a>(
        &'a self,
        _: (),
    ) -> cordis_foreign::ExecutorFuture<'a, Result<Self::Instance, Self::Error>> {
        let service = self.service.clone();
        let calls = Arc::clone(&self.calls);
        Box::pin(async move {
            Ok(EchoProviderInst {
                service,
                calls,
                retained: Mutex::new(Vec::new()),
            })
        })
    }
}

/// Host math service (`rust.host.math`) callable by C `.so` and Core Wasm.
struct RustMathExec {
    calls: Arc<AtomicUsize>,
}

struct RustMathInst {
    calls: Arc<AtomicUsize>,
    retained: Mutex<Vec<Box<dyn std::any::Any + Send + Sync>>>,
}

impl ForeignInstance for RustMathInst {
    type Error = Infallible;
    fn activate<'a>(
        &'a mut self,
        context: ForeignContext,
    ) -> cordis_foreign::ExecutorFuture<'a, Result<(), Self::Error>> {
        context
            .bind_portable_execution_domain(
                cordis_core::__internal::PortableExecutionDomain::reentrant(),
            )
            .unwrap();
        let contract = PortableContract::new(
            "cordis.portable",
            "codec-v1",
            "rust.host.math",
            "1.0.0",
            [0u8; 32],
        )
        .expect("contract");
        let calls = Arc::clone(&self.calls);
        let pub_guard = provide_codec_service(
            &context,
            ServiceName::from("rust.host.math"),
            contract,
            CodecSet::polyglot_default(),
            None,
            move |req: CodecRequest| {
                let calls = Arc::clone(&calls);
                Box::pin(async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    let val: serde_json::Value = match req.codec {
                        CodecId::Json => serde_json::from_slice(&req.payload).unwrap(),
                        CodecId::Cbor => ciborium::from_reader(req.payload.as_slice()).unwrap(),
                        _ => unreachable!(),
                    };
                    let a = val.get("a").and_then(|v| v.as_i64()).unwrap_or(0);
                    let b = val.get("b").and_then(|v| v.as_i64()).unwrap_or(0);
                    let out = serde_json::json!({ "sum": a + b });
                    let payload = match req.codec {
                        CodecId::Json => serde_json::to_vec(&out).unwrap(),
                        CodecId::Cbor => {
                            let mut buf = Vec::new();
                            ciborium::into_writer(&out, &mut buf).unwrap();
                            buf
                        }
                        _ => unreachable!(),
                    };
                    Ok(CodecResponse {
                        codec: req.codec,
                        payload,
                    })
                })
            },
        )
        .expect("provide rust.host.math");
        self.retained.lock().push(Box::new(pub_guard));
        Box::pin(async { Ok(()) })
    }
    fn close(self) -> cordis_foreign::ExecutorFuture<'static, Result<(), Self::Error>> {
        Box::pin(async move {
            self.retained.lock().clear();
            Ok(())
        })
    }
}

impl PluginExecutor for RustMathExec {
    type Config = ();
    type Definition = ();
    type Instance = RustMathInst;
    type Error = Infallible;
    fn prepare(&self, _: ()) -> Result<(), Self::Error> {
        Ok(())
    }
    fn instantiate<'a>(
        &'a self,
        _: (),
    ) -> cordis_foreign::ExecutorFuture<'a, Result<Self::Instance, Self::Error>> {
        let calls = Arc::clone(&self.calls);
        Box::pin(async move {
            Ok(RustMathInst {
                calls,
                retained: Mutex::new(Vec::new()),
            })
        })
    }
}

async fn call_portable_service(
    root: &Context,
    service: &str,
    preferred: CodecSet,
    codec: CodecId,
    payload: Vec<u8>,
) -> CodecResponse {
    struct CallerExec {
        service: String,
        preferred: CodecSet,
        codec: CodecId,
        payload: Vec<u8>,
        out: Arc<Mutex<Option<CodecResponse>>>,
    }
    struct CallerInst {
        service: String,
        preferred: CodecSet,
        codec: CodecId,
        payload: Vec<u8>,
        out: Arc<Mutex<Option<CodecResponse>>>,
    }
    impl ForeignInstance for CallerInst {
        type Error = std::io::Error;
        fn activate<'a>(
            &'a mut self,
            context: ForeignContext,
        ) -> cordis_foreign::ExecutorFuture<'a, Result<(), Self::Error>> {
            let service = self.service.clone();
            let preferred = self.preferred.clone();
            let codec = self.codec;
            let payload = self.payload.clone();
            let out = Arc::clone(&self.out);
            Box::pin(async move {
                context
                    .bind_portable_execution_domain(
                        cordis_core::__internal::PortableExecutionDomain::reentrant(),
                    )
                    .unwrap();
                let contract = PortableContract::new(
                    "cordis.portable",
                    "codec-v1",
                    service.as_str(),
                    "1.0.0",
                    [0u8; 32],
                )
                .map_err(|e| std::io::Error::other(e.to_string()))?;
                let svc_name = ServiceName::new(service);
                let bound = bind_codec_service(&context, &svc_name, &contract, &preferred)
                    .map_err(|e| std::io::Error::other(e.to_string()))?;
                assert_eq!(bound.codec(), codec);
                let reply = bound
                    .call("echo", payload)
                    .await
                    .map_err(|e| std::io::Error::other(e.to_string()))?;
                *out.lock() = Some(CodecResponse {
                    codec,
                    payload: reply,
                });
                Ok(())
            })
        }
        fn close(self) -> cordis_foreign::ExecutorFuture<'static, Result<(), Self::Error>> {
            Box::pin(async { Ok(()) })
        }
    }
    impl PluginExecutor for CallerExec {
        type Config = ();
        type Definition = ();
        type Instance = CallerInst;
        type Error = std::io::Error;
        fn prepare(&self, _: ()) -> Result<(), Self::Error> {
            Ok(())
        }
        fn instantiate<'a>(
            &'a self,
            _: (),
        ) -> cordis_foreign::ExecutorFuture<'a, Result<Self::Instance, Self::Error>> {
            let service = self.service.clone();
            let preferred = self.preferred.clone();
            let codec = self.codec;
            let payload = self.payload.clone();
            let out = Arc::clone(&self.out);
            Box::pin(async move {
                Ok(CallerInst {
                    service,
                    preferred,
                    codec,
                    payload,
                    out,
                })
            })
        }
    }
    let out = Arc::new(Mutex::new(None));
    let exec = Arc::new(CallerExec {
        service: service.to_owned(),
        preferred,
        codec,
        payload,
        out: Arc::clone(&out),
    });
    let plugin = ForeignPlugin::new("matrix.caller", exec);
    let input = plugin.prepare(()).unwrap();
    let handle = root
        .spawn(PreparedPlugin::from_input(plugin, input))
        .await
        .expect("spawn caller");
    handle.dispose().await.expect("dispose caller");
    out.lock().take().expect("caller response")
}

fn ensure_stabby_lifecycle_so() -> &'static Path {
    static BUILT: OnceLock<PathBuf> = OnceLock::new();
    BUILT
        .get_or_init(|| crate::fixtures::fixture_dylib_path("stabby_lifecycle_fixture"))
        .as_path()
}

fn compile_c_echo_so(dir: &Path) -> PathBuf {
    let src = crate::fixtures::fixture_dylib_path("matrix_c_echo");
    let so_path = dir.join(format!(
        "{}matrix_c{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX
    ));
    std::fs::copy(&src, &so_path).expect("copy prebuilt matrix_c_echo fixture");
    so_path
}

#[path = "polyglot_conformance_matrix_part1.rs"]
mod part_1;
