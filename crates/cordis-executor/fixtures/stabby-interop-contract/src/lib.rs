//! Shared `#[cordis_data]`, `#[cordis_service]`, Event contracts, and
//! unmodified plugin logic compiled identically into static Fibers and
//! native `stabby` `cdylib` plugins.

use std::fs::OpenOptions;
use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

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
#[cordis_service(name = "sdk.interop.calc")]
pub trait Calculator: Send + Sync + 'static {
    /// Zero-copy borrowed slice/string inspection.
    fn inspect_borrowed(&self, label: &str, bytes: &[u8]) -> usize;
    /// Synchronous owned return.
    fn tag(&self) -> String;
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
    fn inspect_borrowed(&self, label: &str, bytes: &[u8]) -> usize {
        label.len() * 100 + bytes.len()
    }

    fn tag(&self) -> String {
        self.tag.clone()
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

fn append_line(path: &str, line: &str) {
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(file, "{line}");
    }
}

/// Unmodified provider plugin body runnable as static OR `cdylib`.
pub async fn run_provider(ctx: Context, cfg: ProviderCfg) -> PluginResult {
    let _pub = ctx.provide(CalculatorService::new(CalcImpl {
        tag: cfg.tag.clone(),
        calls: Arc::new(AtomicUsize::new(0)),
    }))?;

    let opts = if cfg.global_events {
        ListenerOptions::default().global()
    } else {
        ListenerOptions::default()
    };

    let obs_tag = cfg.tag.clone();
    let obs_log = cfg.log_path.clone();
    ctx.on_observer_sync::<InteropNotify, _>(opts.clone(), move |msg| {
        if let Some(path) = &obs_log {
            append_line(path, &format!("obs:{obs_tag}:{}", msg.text));
        }
        Ok(())
    })?;

    let resp_tag = cfg.tag.clone();
    ctx.on_responder_sync::<InteropQuery, _>(opts.clone(), move |msg| {
        if msg.text.starts_with("ping:") {
            Ok(Some(format!("pong:{resp_tag}:{}", msg.text)))
        } else {
            Ok(None)
        }
    })?;

    let map_tag = cfg.tag.clone();
    ctx.on_mapper_sync::<InteropPipeline, _>(opts.clone(), move |text| {
        Ok(format!("[map:{map_tag}]{text}"))
    })?;

    let around_tag = cfg.tag.clone();
    ctx.on_around::<InteropPipeline, _, _>(opts, move |text, next| {
        let around_tag = around_tag.clone();
        async move {
            let inner = next.call(text).await?;
            Ok(format!("around<{around_tag}>({inner})"))
        }
    })?;

    Ok(())
}

/// Unmodified consumer plugin body runnable as static OR `cdylib`.
pub async fn run_consumer(ctx: Context, cfg: ConsumerCfg) -> PluginResult {
    let calc = ctx.service::<CalculatorService>()?;
    let tag = calc.tag();
    let borrowed_len = calc.inspect_borrowed("cordis", &[10, 20, 30, 40]);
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

    ctx.emit_event::<InteropNotify>(
        cfg.scoped_events,
        InteropMsg {
            text: "hello".to_owned(),
        },
    )
    .await?;

    let query_answer = match ctx
        .query_event::<InteropQuery>(
            cfg.scoped_events,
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
        .waterfall_event::<InteropPipeline>(cfg.scoped_events, "body".to_owned())
        .await?;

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
    std::fs::write(&cfg.report_path, json)?;
    Ok(())
}
