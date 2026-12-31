#![allow(missing_docs)]
//! Shared `#[cordis_data]`, `#[cordis_service]`, Event contracts, and
//! unmodified plugin logic compiled identically into static Fibers and
//! native `stabby` `cdylib` plugins.

use std::ffi::c_void;
use std::fs::OpenOptions;
use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use cordis_plugin_abi::bytes::AbiBytes;
use cordis_plugin_abi::c_abi_v1::{
    LISTENER_FLAG_GLOBAL, ROLE_AROUND, ROLE_MAPPER, ROLE_OBSERVER, ROLE_RESPONDER,
};
use cordis_plugin_abi::stabby_v1::stabby::option::Option as StabbyOption;
use cordis_plugin_abi::stabby_v1::{AbiAroundNext, AbiEnvelope, AbiFuture, AbiOwnedPtr, AbiStr};
use cordis_plugin_abi::v1::{AbiError, AbiOutcome, CodecMask, WireCodec};
use cordis_plugin_sdk::prelude::*;
use serde::{Deserialize, Serialize};

/// DTO struct transferred across `cdylib` boundaries with zero serialization.
#[cordis_data]
#[derive(PartialEq, Eq)]
pub struct CalcRequest {
    /// Left operand.
    pub lhs: i64,
    /// Right operand.
    pub rhs: i64,
    /// Tagged operation enum (`#[repr(C, u8)]`).
    pub op: CalcOp,
}

/// Tagged enum defaulting to `#[repr(C, u8)]` for native Rust `match`.
#[allow(missing_docs)]
#[cordis_data]
#[derive(PartialEq, Eq)]
pub enum CalcOp {
    /// Addition.
    Add,
    /// Scaled multiplication.
    Mul {
        /// Multiplier scale factor.
        scale: i64,
    },
}

/// Idiomatic sync + async service trait with borrowed `&str`/`&[u8]` and
/// `#[cordis_data]` DTOs.
#[cordis_service(name = "sdk.interop.calc", portable)]
pub trait Calculator: Send + Sync + 'static {
    /// Portable slice/string inspection across `cdylib` boundaries.
    async fn inspect_borrowed(&self, label: String, bytes: Vec<u8>) -> Result<usize, PluginError>;
    /// Owned provider tag.
    async fn tag(&self) -> Result<String, PluginError>;
    /// Asynchronous method taking a `#[cordis_data]` struct + `#[repr(C, u8)]` enum.
    async fn eval(&self, req: CalcRequest) -> Result<i64, PluginError>;
}

/// Event payload shared across static and `cdylib` Fibers.
#[cordis_data]
#[derive(PartialEq, Eq)]
pub struct InteropMsg {
    /// Message text.
    pub text: String,
}

/// Notification event (`Observer`).
pub struct InteropNotify;
impl Event for InteropNotify {
    const NAME: &'static str = "sdk.interop.notify";
    type Args = InteropMsg;
    type Output = ();
}

/// Query event (`Responder`).
pub struct InteropQuery;
impl Event for InteropQuery {
    const NAME: &'static str = "sdk.interop.query";
    type Args = InteropMsg;
    type Output = String;
}

/// Waterfall pipeline event (`Mapper` + `Around`).
pub struct InteropPipeline;
impl Event for InteropPipeline {
    const NAME: &'static str = "sdk.interop.pipeline";
    type Args = String;
    type Output = String;
}

/// Provider plugin configuration.
#[derive(Clone, Debug, Serialize, Deserialize, PluginConfig)]
pub struct ProviderCfg {
    /// Provider tag (e.g. `"so-v1"` or `"static-v1"`).
    pub tag: String,
    /// Optional log file path for observer records.
    #[serde(default)]
    pub log_path: Option<String>,
    /// Whether event listeners should be registered as global.
    #[serde(default)]
    pub global_events: bool,
}

/// Consumer plugin configuration.
#[derive(Clone, Debug, Serialize, Deserialize, PluginConfig)]
pub struct ConsumerCfg {
    /// Path where the consumer writes its JSON verification report.
    pub report_path: String,
    /// Whether to dispatch events scoped (`true`) or unscoped (`false`).
    #[serde(default)]
    pub scoped_events: bool,
}

/// Verification report emitted by the consumer plugin.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConsumerReport {
    /// Tag returned by `Calculator::tag`.
    pub tag: String,
    /// Result of zero-copy `Calculator::inspect_borrowed`.
    pub borrowed_len: usize,
    /// Result of `Calculator::eval(Add)`.
    pub sum: i64,
    /// Result of `Calculator::eval(Mul)`.
    pub scaled: i64,
    /// Answer from `InteropQuery` (`None` on miss).
    pub query_answer: Option<String>,
    /// Output from `InteropPipeline` waterfall.
    pub pipeline_output: String,
}

struct CalcImpl {
    tag: String,
    calls: Arc<AtomicUsize>,
}

impl Calculator for CalcImpl {
    async fn inspect_borrowed(&self, label: String, bytes: Vec<u8>) -> Result<usize, PluginError> {
        Ok(label.len() * 100 + bytes.len())
    }

    async fn tag(&self) -> Result<String, PluginError> {
        Ok(self.tag.clone())
    }

    async fn eval(&self, req: CalcRequest) -> Result<i64, PluginError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        tokio::task::yield_now().await;
        match req.op {
            CalcOp::Add => Ok(req.lhs + req.rhs),
            CalcOp::Mul { scale } => Ok((req.lhs * req.rhs) * scale),
        }
    }
}

fn append_line(path: &str, line: &str) -> std::io::Result<()> {
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    writeln!(file, "{line}")
}

struct ObserverState {
    tag: String,
    log_path: Option<String>,
}

extern "C" fn stabby_observer_cb(
    state: *mut c_void,
    _codec: WireCodec,
    payload: AbiBytes,
    _next: AbiAroundNext,
) -> AbiFuture<StabbyOption<AbiEnvelope>> {
    let st = unsafe { &*(state as *const ObserverState) };
    let tag = st.tag.clone();
    let log_path = st.log_path.clone();
    let bytes = payload.as_slice().to_vec();
    AbiFuture::new(async move {
        let msg: InteropMsg = match serde_json::from_slice(&bytes) {
            Ok(v) => v,
            Err(e) => return AbiOutcome::Err(AbiError::invalid_arg(e.to_string())),
        };
        if let Some(path) = &log_path
            && let Err(e) = append_line(path, &format!("obs:{tag}:{}", msg.text))
        {
            return AbiOutcome::Err(AbiError::internal(e.to_string()));
        }
        AbiOutcome::Ok(StabbyOption::None())
    })
}

struct TagState {
    tag: String,
}

extern "C" fn stabby_responder_cb(
    state: *mut c_void,
    _codec: WireCodec,
    payload: AbiBytes,
    _next: AbiAroundNext,
) -> AbiFuture<StabbyOption<AbiEnvelope>> {
    let st = unsafe { &*(state as *const TagState) };
    let tag = st.tag.clone();
    let bytes = payload.as_slice().to_vec();
    AbiFuture::new(async move {
        let msg: InteropMsg = match serde_json::from_slice(&bytes) {
            Ok(v) => v,
            Err(e) => return AbiOutcome::Err(AbiError::invalid_arg(e.to_string())),
        };
        if msg.text.starts_with("ping:") {
            let reply = format!("pong:{tag}:{}", msg.text);
            let encoded = match serde_json::to_vec(&reply) {
                Ok(v) => v,
                Err(e) => return AbiOutcome::Err(AbiError::internal(e.to_string())),
            };
            AbiOutcome::Ok(StabbyOption::Some(AbiEnvelope::new(
                WireCodec::Json,
                AbiBytes::from_vec(encoded),
            )))
        } else {
            AbiOutcome::Ok(StabbyOption::None())
        }
    })
}

extern "C" fn stabby_mapper_cb(
    state: *mut c_void,
    _codec: WireCodec,
    payload: AbiBytes,
    _next: AbiAroundNext,
) -> AbiFuture<StabbyOption<AbiEnvelope>> {
    let st = unsafe { &*(state as *const TagState) };
    let tag = st.tag.clone();
    let bytes = payload.as_slice().to_vec();
    AbiFuture::new(async move {
        let text: String = match serde_json::from_slice(&bytes) {
            Ok(v) => v,
            Err(e) => return AbiOutcome::Err(AbiError::invalid_arg(e.to_string())),
        };
        let mapped = format!("[map:{tag}]{text}");
        let encoded = match serde_json::to_vec(&mapped) {
            Ok(v) => v,
            Err(e) => return AbiOutcome::Err(AbiError::internal(e.to_string())),
        };
        AbiOutcome::Ok(StabbyOption::Some(AbiEnvelope::new(
            WireCodec::Json,
            AbiBytes::from_vec(encoded),
        )))
    })
}

extern "C" fn stabby_around_cb(
    state: *mut c_void,
    codec: WireCodec,
    payload: AbiBytes,
    next: AbiAroundNext,
) -> AbiFuture<StabbyOption<AbiEnvelope>> {
    let st = unsafe { &*(state as *const TagState) };
    let tag = st.tag.clone();
    AbiFuture::new(async move {
        let inner_env = match next.call(codec, payload).await {
            AbiOutcome::Ok(env) => env,
            AbiOutcome::Err(err) => return AbiOutcome::Err(err),
            AbiOutcome::Panicked(diag) => return AbiOutcome::Panicked(diag),
        };
        let inner: String = match serde_json::from_slice(inner_env.payload.as_slice()) {
            Ok(v) => v,
            Err(e) => return AbiOutcome::Err(AbiError::invalid_arg(e.to_string())),
        };
        let wrapped = format!("around<{tag}>({inner})");
        let encoded = match serde_json::to_vec(&wrapped) {
            Ok(v) => v,
            Err(e) => return AbiOutcome::Err(AbiError::internal(e.to_string())),
        };
        AbiOutcome::Ok(StabbyOption::Some(AbiEnvelope::new(
            WireCodec::Json,
            AbiBytes::from_vec(encoded),
        )))
    })
}

/// Unmodified provider plugin body runnable as static OR `cdylib`.
pub async fn run_provider(ctx: Context, cfg: ProviderCfg) -> PluginResult {
    let _pub = ctx.provide(CalculatorService::new(CalcImpl {
        tag: cfg.tag.clone(),
        calls: Arc::new(AtomicUsize::new(0)),
    }))?;

    if let Some(host) = ctx.stabby_host_context() {
        let vt = unsafe { &*host.vtable() };
        let flags = if cfg.global_events {
            LISTENER_FLAG_GLOBAL
        } else {
            0
        };
        let json_mask = CodecMask::from_codec(WireCodec::Json);

        let reg_obs = (vt.register_event_listener)(
            host.host_data(),
            AbiStr::from(InteropNotify::NAME),
            ROLE_OBSERVER,
            flags,
            json_mask,
            AbiOwnedPtr::new(ObserverState {
                tag: cfg.tag.clone(),
                log_path: cfg.log_path.clone(),
            }),
            stabby_observer_cb,
        );
        if let AbiOutcome::Err(e) = reg_obs {
            return Err(PluginError::from(e));
        }

        let reg_resp = (vt.register_event_listener)(
            host.host_data(),
            AbiStr::from(InteropQuery::NAME),
            ROLE_RESPONDER,
            flags,
            json_mask,
            AbiOwnedPtr::new(TagState {
                tag: cfg.tag.clone(),
            }),
            stabby_responder_cb,
        );
        if let AbiOutcome::Err(e) = reg_resp {
            return Err(PluginError::from(e));
        }

        let reg_map = (vt.register_event_listener)(
            host.host_data(),
            AbiStr::from(InteropPipeline::NAME),
            ROLE_MAPPER,
            flags,
            json_mask,
            AbiOwnedPtr::new(TagState {
                tag: cfg.tag.clone(),
            }),
            stabby_mapper_cb,
        );
        if let AbiOutcome::Err(e) = reg_map {
            return Err(PluginError::from(e));
        }

        let reg_around = (vt.register_event_listener)(
            host.host_data(),
            AbiStr::from(InteropPipeline::NAME),
            ROLE_AROUND,
            flags,
            json_mask,
            AbiOwnedPtr::new(TagState {
                tag: cfg.tag.clone(),
            }),
            stabby_around_cb,
        );
        if let AbiOutcome::Err(e) = reg_around {
            return Err(PluginError::from(e));
        }

        return Ok(());
    }

    #[cfg(feature = "host-static")]
    {
        if let Some(core_ctx) = ctx.as_core()
            && let Ok(bridge) =
                core_ctx.try_service::<cordis_plugin_abi::core_bridge::NativeBridgeService>()
        {
            let flags = if cfg.global_events {
                LISTENER_FLAG_GLOBAL
            } else {
                0
            };
            let json_mask = CodecMask::from_codec(WireCodec::Json);
            bridge
                .ops()
                .register_event(
                    core_ctx,
                    cordis_plugin_abi::core_bridge::RegisterEventRequest {
                        event_name: InteropNotify::NAME,
                        role: ROLE_OBSERVER,
                        flags,
                        codec_mask: json_mask,
                        state: AbiOwnedPtr::new(ObserverState {
                            tag: cfg.tag.clone(),
                            log_path: cfg.log_path.clone(),
                        }),
                        callback: stabby_observer_cb,
                    },
                )
                .map_err(PluginError::from)?;
            bridge
                .ops()
                .register_event(
                    core_ctx,
                    cordis_plugin_abi::core_bridge::RegisterEventRequest {
                        event_name: InteropQuery::NAME,
                        role: ROLE_RESPONDER,
                        flags,
                        codec_mask: json_mask,
                        state: AbiOwnedPtr::new(TagState {
                            tag: cfg.tag.clone(),
                        }),
                        callback: stabby_responder_cb,
                    },
                )
                .map_err(PluginError::from)?;
            bridge
                .ops()
                .register_event(
                    core_ctx,
                    cordis_plugin_abi::core_bridge::RegisterEventRequest {
                        event_name: InteropPipeline::NAME,
                        role: ROLE_MAPPER,
                        flags,
                        codec_mask: json_mask,
                        state: AbiOwnedPtr::new(TagState {
                            tag: cfg.tag.clone(),
                        }),
                        callback: stabby_mapper_cb,
                    },
                )
                .map_err(PluginError::from)?;
            bridge
                .ops()
                .register_event(
                    core_ctx,
                    cordis_plugin_abi::core_bridge::RegisterEventRequest {
                        event_name: InteropPipeline::NAME,
                        role: ROLE_AROUND,
                        flags,
                        codec_mask: json_mask,
                        state: AbiOwnedPtr::new(TagState {
                            tag: cfg.tag.clone(),
                        }),
                        callback: stabby_around_cb,
                    },
                )
                .map_err(PluginError::from)?;
            return Ok(());
        }

        let opts = if cfg.global_events {
            ListenerOptions::default().global()
        } else {
            ListenerOptions::default()
        };

        let obs_tag = cfg.tag.clone();
        let obs_log = cfg.log_path.clone();
        ctx.on_with::<InteropNotify, _>(
            cordis_plugin_sdk::event::observer_sync(move |_ctx, msg: InteropMsg| {
                if let Some(path) = &obs_log {
                    append_line(path, &format!("obs:{obs_tag}:{}", msg.text))
                        .map_err(|e| PluginError::new(e.to_string()))?;
                }
                Ok::<(), PluginError>(())
            }),
            opts,
        )?;

        let resp_tag = cfg.tag.clone();
        ctx.on_with::<InteropQuery, _>(
            cordis_plugin_sdk::event::responder_sync(move |_ctx, msg: InteropMsg| {
                if msg.text.starts_with("ping:") {
                    Ok::<Option<String>, std::convert::Infallible>(Some(format!(
                        "pong:{resp_tag}:{}",
                        msg.text
                    )))
                } else {
                    Ok(None)
                }
            }),
            opts,
        )?;

        let map_tag = cfg.tag.clone();
        ctx.on_with::<InteropPipeline, _>(
            cordis_plugin_sdk::event::mapper_sync(move |_ctx, text: String| {
                Ok::<String, std::convert::Infallible>(format!("[map:{map_tag}]{text}"))
            }),
            opts,
        )?;

        let around_tag = cfg.tag.clone();
        ctx.on_with::<InteropPipeline, _>(
            cordis_plugin_sdk::event::around(
                move |_ctx, text: String, next: cordis_plugin_sdk::event::Next<InteropPipeline>| {
                    let around_tag = around_tag.clone();
                    async move {
                        let inner = next.call(text).await?;
                        Ok::<String, PluginError>(format!("around<{around_tag}>({inner})"))
                    }
                },
            ),
            opts,
        )?;
    }

    Ok(())
}

/// Unmodified consumer plugin body runnable as static OR `cdylib`.
pub async fn run_consumer(ctx: Context, cfg: ConsumerCfg) -> PluginResult {
    let calc = ctx.service::<CalculatorService>()?;
    let tag = calc.tag().await?;
    let borrowed_len = calc
        .inspect_borrowed("cordis".to_owned(), vec![10, 20, 30, 40])
        .await?;
    let sum = calc
        .eval(CalcRequest {
            lhs: 3,
            rhs: 4,
            op: CalcOp::Add,
        })
        .await?;
    let scaled = calc
        .eval(CalcRequest {
            lhs: 2,
            rhs: 5,
            op: CalcOp::Mul { scale: 10 },
        })
        .await?;

    let (query_answer, pipeline_output) = if let Some(host) = ctx.stabby_host_context() {
        struct ScopeHandleGuard<'a> {
            host: &'a cordis_plugin_abi::stabby_v1::AbiHostContext,
            handle: Option<u64>,
        }
        impl Drop for ScopeHandleGuard<'_> {
            fn drop(&mut self) {
                if let Some(id) = self.handle.take() {
                    let vt = unsafe { &*self.host.vtable() };
                    (vt.drop_handle)(
                        self.host.host_data(),
                        cordis_plugin_abi::stabby_v1::AbiHandleKind::Scope,
                        id,
                    );
                }
            }
        }
        let mut scope_guard = ScopeHandleGuard { host, handle: None };
        let target_scope = if cfg.scoped_events {
            let scope_out = {
                let vt = unsafe { &*host.vtable() };
                (vt.scope)(host.host_data())
            };
            match scope_out {
                AbiOutcome::Ok(id) => {
                    scope_guard.handle = Some(id);
                    StabbyOption::Some(id)
                }
                AbiOutcome::Err(e) => return Err(PluginError::from(e)),
                AbiOutcome::Panicked(d) => {
                    return Err(PluginError::with_code("panic", d.as_str()));
                }
            }
        } else {
            StabbyOption::None()
        };
        let notify_bytes = serde_json::to_vec(&InteropMsg {
            text: "hello".to_owned(),
        })
        .map_err(|e| PluginError::with_code("encode", e.to_string()))?;
        let emit_fut = {
            let vt = unsafe { &*host.vtable() };
            (vt.emit_event)(
                host.host_data(),
                AbiStr::from(InteropNotify::NAME),
                target_scope.clone(),
                WireCodec::Json,
                AbiBytes::from_vec(notify_bytes),
                StabbyOption::None(),
            )
        };
        match emit_fut.await {
            AbiOutcome::Ok(()) => {}
            AbiOutcome::Err(e) => return Err(PluginError::from(e)),
            AbiOutcome::Panicked(d) => {
                return Err(PluginError::with_code("panic", d.as_str()));
            }
        }

        let query_bytes = serde_json::to_vec(&InteropMsg {
            text: "ping:42".to_owned(),
        })
        .map_err(|e| PluginError::with_code("encode", e.to_string()))?;
        let query_fut = {
            let vt = unsafe { &*host.vtable() };
            (vt.query_event)(
                host.host_data(),
                AbiStr::from(InteropQuery::NAME),
                target_scope.clone(),
                WireCodec::Json,
                AbiBytes::from_vec(query_bytes),
                StabbyOption::None(),
            )
        };
        let query_answer = match query_fut.await {
            AbiOutcome::Ok(opt) => match Option::<AbiEnvelope>::from(opt) {
                Some(env) => {
                    let ans: String = serde_json::from_slice(env.payload.as_slice())
                        .map_err(|e| PluginError::with_code("decode", e.to_string()))?;
                    Some(ans)
                }
                None => None,
            },
            AbiOutcome::Err(e) => return Err(PluginError::from(e)),
            AbiOutcome::Panicked(d) => {
                return Err(PluginError::with_code("panic", d.as_str()));
            }
        };

        let pipe_bytes = serde_json::to_vec(&"body".to_owned())
            .map_err(|e| PluginError::with_code("encode", e.to_string()))?;
        let pipe_fut = {
            let vt = unsafe { &*host.vtable() };
            (vt.waterfall_event)(
                host.host_data(),
                AbiStr::from(InteropPipeline::NAME),
                target_scope,
                WireCodec::Json,
                AbiBytes::from_vec(pipe_bytes),
                StabbyOption::None(),
            )
        };
        let pipeline_output = match pipe_fut.await {
            AbiOutcome::Ok(env) => serde_json::from_slice::<String>(env.payload.as_slice())
                .map_err(|e| PluginError::with_code("decode", e.to_string()))?,
            AbiOutcome::Err(e) => return Err(PluginError::from(e)),
            AbiOutcome::Panicked(d) => {
                return Err(PluginError::with_code("panic", d.as_str()));
            }
        };
        drop(scope_guard);
        (query_answer, pipeline_output)
    } else {
        #[cfg(feature = "host-static")]
        {
            if let Some(core_ctx) = ctx.as_core()
                && let Ok(bridge) =
                    core_ctx.try_service::<cordis_plugin_abi::core_bridge::NativeBridgeService>()
            {
                let core_routing = if cfg.scoped_events {
                    cordis_core::event::Routing::Scoped(core_ctx.scope())
                } else {
                    cordis_core::event::Routing::Unscoped
                };
                let notify_bytes = serde_json::to_vec(&InteropMsg {
                    text: "hello".to_owned(),
                })
                .map_err(|e| PluginError::with_code("encode", e.to_string()))?;
                match bridge
                    .ops()
                    .emit_event(
                        core_ctx,
                        InteropNotify::NAME,
                        core_routing.clone(),
                        WireCodec::Json,
                        AbiBytes::from_vec(notify_bytes),
                        None,
                    )
                    .await
                {
                    AbiOutcome::Ok(()) => {}
                    AbiOutcome::Err(e) => return Err(PluginError::from(e)),
                    AbiOutcome::Panicked(d) => {
                        return Err(PluginError::with_code("panic", d.as_str()));
                    }
                }

                let query_bytes = serde_json::to_vec(&InteropMsg {
                    text: "ping:42".to_owned(),
                })
                .map_err(|e| PluginError::with_code("encode", e.to_string()))?;
                let query_answer = match bridge
                    .ops()
                    .query_event(
                        core_ctx,
                        InteropQuery::NAME,
                        core_routing.clone(),
                        WireCodec::Json,
                        AbiBytes::from_vec(query_bytes),
                        None,
                    )
                    .await
                {
                    AbiOutcome::Ok(opt) => match Option::<AbiEnvelope>::from(opt) {
                        Some(env) => {
                            let ans: String = serde_json::from_slice(env.payload.as_slice())
                                .map_err(|e| PluginError::with_code("decode", e.to_string()))?;
                            Some(ans)
                        }
                        None => None,
                    },
                    AbiOutcome::Err(e) => return Err(PluginError::from(e)),
                    AbiOutcome::Panicked(d) => {
                        return Err(PluginError::with_code("panic", d.as_str()));
                    }
                };

                let pipe_bytes = serde_json::to_vec(&"body".to_owned())
                    .map_err(|e| PluginError::with_code("encode", e.to_string()))?;
                let pipeline_output = match bridge
                    .ops()
                    .waterfall_event(
                        core_ctx,
                        InteropPipeline::NAME,
                        core_routing,
                        WireCodec::Json,
                        AbiBytes::from_vec(pipe_bytes),
                        None,
                    )
                    .await
                {
                    AbiOutcome::Ok(env) => serde_json::from_slice::<String>(env.payload.as_slice())
                        .map_err(|e| PluginError::with_code("decode", e.to_string()))?,
                    AbiOutcome::Err(e) => return Err(PluginError::from(e)),
                    AbiOutcome::Panicked(d) => {
                        return Err(PluginError::with_code("panic", d.as_str()));
                    }
                };
                (query_answer, pipeline_output)
            } else {
                let routing = if cfg.scoped_events {
                    Routing::Scoped(ctx.scope()?)
                } else {
                    Routing::Unscoped
                };

                ctx.emit::<InteropNotify>(
                    routing.clone(),
                    InteropMsg {
                        text: "hello".to_owned(),
                    },
                )
                .await?;

                let query_answer = match ctx
                    .query::<InteropQuery>(
                        routing.clone(),
                        InteropMsg {
                            text: "ping:42".to_owned(),
                        },
                    )
                    .await?
                {
                    QueryOutcome::Answer(ans) => Some(ans),
                    QueryOutcome::Miss => None,
                };

                let pipeline_output = ctx
                    .waterfall::<InteropPipeline, _, _, std::convert::Infallible>(
                        routing,
                        "body".to_owned(),
                        |val| async move { Ok(val) },
                    )
                    .await?;
                (query_answer, pipeline_output)
            }
        }
        #[cfg(not(feature = "host-static"))]
        {
            return Err(PluginError::with_code(
                "unsupported",
                "neither stabby nor static context available",
            ));
        }
    };

    let report = ConsumerReport {
        tag,
        borrowed_len,
        sum,
        scaled,
        query_answer,
        pipeline_output,
    };
    let json = serde_json::to_string(&report)
        .map_err(|e| PluginError::with_code("report-encode", e.to_string()))?;
    std::fs::write(&cfg.report_path, json)
        .map_err(|e| PluginError::with_code("report-write", e.to_string()))?;
    Ok(())
}
