//! End-to-end verification suite for pure-`serde` portable codecs,
//! `#[cordis_service(portable, codecs = [...])]` without `rkyv`, unary/stream/tuple
//! stream RPCs, and `Context` `*_serde` events and waterfalls.
#![cfg(feature = "host-static")]

#[path = "../../../tests/support/harness.rs"]
mod harness;

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use cordis_core::Context as CoreContext;
use cordis_plugin_abi::bytes::AbiBytes;
use cordis_plugin_abi::core_bridge::{
    BridgedPublicationHandle, NativeBridgeOps, NativeBridgeService, ProvideServiceRequest,
    RegisterEventRequest, WireStreamRxOps,
};
use cordis_plugin_abi::future::AbiFuture;
use cordis_plugin_abi::stabby_v1::stabby::option::Option as StabbyOption;
use cordis_plugin_abi::stabby_v1::{AbiEnvelope, AbiNativeServiceLease, AbiTypeReport};
use cordis_plugin_abi::v1::{AbiError, AbiStatusCode, CodecMask, ContractFingerprint, WireCodec};
use cordis_plugin_sdk::event::ListenerOptions;
use cordis_plugin_sdk::portable_codec::{
    PortableDispatch, PortableTransport, decode_serde_portable, encode_serde_portable,
};
use cordis_plugin_sdk::prelude::*;
use harness::cordis_test;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::num::NonZeroU32;

/// Pure-`serde` request payload containing types that cannot derive `rkyv::Archive`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct PureSerdeRequest {
    label: String,
    meta: HashMap<String, String>,
    extra: Value,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct PureSerdeReply {
    echoed: String,
    count: u32,
    meta: HashMap<String, String>,
    extra: Value,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct PureSerdeHeader {
    stream_id: String,
    tags: HashMap<String, String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct PureSerdeFooter {
    checksum: u32,
    note: Value,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct PureSerdeChunk {
    seq: u32,
    data: HashMap<String, String>,
    payload: Value,
}

#[cordis_service(name = "serde.demo", portable, codecs = ["json", "cbor", "postcard"])]
trait SerdeDemo: Send + Sync + 'static {
    async fn echo_multi(&self, req: PureSerdeRequest, repeat: u32) -> PluginResult<PureSerdeReply>;
    async fn fail_rpc(&self, reason: String) -> PluginResult<PureSerdeReply>;
    async fn stream_chunks(&self, count: u32) -> PluginResult<CordisStreamRx<PureSerdeChunk>>;
    async fn stream_with_header(
        &self,
        stream_id: String,
        count: u32,
    ) -> PluginResult<(PureSerdeHeader, CordisStreamRx<PureSerdeChunk>)>;
    async fn stream_with_footer(
        &self,
        count: u32,
        checksum: u32,
    ) -> PluginResult<(CordisStreamRx<PureSerdeChunk>, PureSerdeFooter)>;
}

struct SerdeDemoImpl {
    ctx: Context,
}

impl SerdeDemo for SerdeDemoImpl {
    async fn echo_multi(&self, req: PureSerdeRequest, repeat: u32) -> PluginResult<PureSerdeReply> {
        Ok(PureSerdeReply {
            echoed: format!("{}:{repeat}", req.label),
            count: repeat,
            meta: req.meta,
            extra: req.extra,
        })
    }

    async fn fail_rpc(&self, reason: String) -> PluginResult<PureSerdeReply> {
        Err(PluginError::with_code("serde.demo/failed", reason))
    }

    async fn stream_chunks(&self, count: u32) -> PluginResult<CordisStreamRx<PureSerdeChunk>> {
        let (tx, rx) = self
            .ctx
            .open_stream::<PureSerdeChunk>(NonZeroU32::new(8).expect("non-zero"))?;
        tokio::spawn(async move {
            for seq in 0..count {
                let mut data = HashMap::new();
                data.insert("seq".to_owned(), seq.to_string());
                if tx
                    .send_serde(PureSerdeChunk {
                        seq,
                        data,
                        payload: json!({ "idx": seq }),
                    })
                    .await
                    .is_err()
                {
                    break;
                }
            }
            let _ = tx.close();
        });
        Ok(rx)
    }

    async fn stream_with_header(
        &self,
        stream_id: String,
        count: u32,
    ) -> PluginResult<(PureSerdeHeader, CordisStreamRx<PureSerdeChunk>)> {
        let mut tags = HashMap::new();
        tags.insert("kind".to_owned(), "headed".to_owned());
        let rx = self.stream_chunks(count).await?;
        Ok((PureSerdeHeader { stream_id, tags }, rx))
    }

    async fn stream_with_footer(
        &self,
        count: u32,
        checksum: u32,
    ) -> PluginResult<(CordisStreamRx<PureSerdeChunk>, PureSerdeFooter)> {
        let rx = self.stream_chunks(count).await?;
        Ok((
            rx,
            PureSerdeFooter {
                checksum,
                note: json!({ "items": count }),
            },
        ))
    }
}

struct StreamBridge {
    next_id: AtomicU64,
    streams: Mutex<HashMap<u64, Arc<dyn WireStreamRxOps>>>,
}

impl StreamBridge {
    fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            streams: Mutex::new(HashMap::new()),
        }
    }
}

impl NativeBridgeOps for StreamBridge {
    fn provide_service(
        &self,
        _ctx: &CoreContext,
        _request: ProvideServiceRequest,
    ) -> Result<BridgedPublicationHandle, AbiError> {
        Err(AbiError::new(
            AbiStatusCode::Unavailable,
            "cordis/unused",
            "unused in stream bridge",
        ))
    }

    fn lookup_native(
        &self,
        _ctx: &CoreContext,
        _name: &str,
        _abi_report: &AbiTypeReport,
    ) -> Result<AbiNativeServiceLease, AbiError> {
        Err(AbiError::new(
            AbiStatusCode::NotFound,
            "cordis/not-found",
            "not found",
        ))
    }

    fn register_event(
        &self,
        _ctx: &CoreContext,
        _request: RegisterEventRequest<'_>,
    ) -> Result<u64, AbiError> {
        Ok(1)
    }

    fn emit_event(
        &self,
        _ctx: &CoreContext,
        _event_name: &str,
        _routing: cordis_core::event::Routing,
        _codec: WireCodec,
        _payload: AbiBytes,
        _origin_tag: Option<u64>,
    ) -> AbiFuture<()> {
        AbiFuture::ok(())
    }

    fn query_event(
        &self,
        _ctx: &CoreContext,
        _event_name: &str,
        _routing: cordis_core::event::Routing,
        _codec: WireCodec,
        _payload: AbiBytes,
        _origin_tag: Option<u64>,
    ) -> AbiFuture<StabbyOption<AbiEnvelope>> {
        AbiFuture::ok(StabbyOption::None())
    }

    fn waterfall_event(
        &self,
        _ctx: &CoreContext,
        _event_name: &str,
        _routing: cordis_core::event::Routing,
        _codec: WireCodec,
        _payload: AbiBytes,
        _origin_tag: Option<u64>,
    ) -> AbiFuture<AbiEnvelope> {
        AbiFuture::err(AbiError::new(
            AbiStatusCode::Unavailable,
            "cordis/unused",
            "unused in stream bridge",
        ))
    }

    fn register_native_stream_rx(
        &self,
        _ctx: &CoreContext,
        ops: Arc<dyn WireStreamRxOps>,
        _preferred_codec: WireCodec,
    ) -> Result<u64, AbiError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.streams.lock().insert(id, ops);
        Ok(id)
    }

    fn stream_recv(
        &self,
        _ctx: &CoreContext,
        rx_handle: u64,
    ) -> AbiFuture<StabbyOption<AbiEnvelope>> {
        let ops = self.streams.lock().get(&rx_handle).cloned();
        match ops {
            Some(ops) => ops.recv_wire(WireCodec::Json),
            None => AbiFuture::err(AbiError::new(
                AbiStatusCode::NotFound,
                "cordis/not-found",
                "missing stream handle",
            )),
        }
    }

    fn stream_close(&self, _ctx: &CoreContext, rx_handle: u64) -> Result<(), AbiError> {
        if let Some(ops) = self.streams.lock().remove(&rx_handle) {
            ops.close()?;
        }
        Ok(())
    }
}

struct ForcedCodecTransport {
    codec: WireCodec,
    dispatch: Arc<SerdeDemoService>,
    ctx: Context,
}

impl PortableTransport for ForcedCodecTransport {
    fn negotiate_codec(
        &self,
        _service: &str,
        _fingerprint: ContractFingerprint,
    ) -> PluginResult<WireCodec> {
        Ok(self.codec)
    }

    fn negotiate_codec_with_mask(
        &self,
        _service: &str,
        _fingerprint: ContractFingerprint,
        local_codecs: CodecMask,
    ) -> PluginResult<WireCodec> {
        if !local_codecs.contains(self.codec) {
            return Err(PluginError::with_status(
                AbiStatusCode::CodecUnsupported,
                format!("forced codec {:?} excluded by mask", self.codec),
            ));
        }
        Ok(self.codec)
    }

    fn invoke_raw_async(
        &self,
        _service: &str,
        _fingerprint: ContractFingerprint,
        codec: WireCodec,
        method: &str,
        payload: AbiBytes,
    ) -> BoxFuture<'static, PluginResult<(WireCodec, AbiBytes)>> {
        let dispatch = Arc::clone(&self.dispatch);
        let ctx = self.ctx.clone();
        let method = method.to_owned();
        Box::pin(async move {
            let out = dispatch
                .dispatch_portable_with_ctx(Some(&ctx), method, codec, payload)
                .await?;
            Ok((codec, out))
        })
    }

    fn host_context(&self) -> Option<Context> {
        Some(self.ctx.clone())
    }
}

fn sample_request() -> PureSerdeRequest {
    let mut meta = HashMap::new();
    meta.insert("env".to_owned(), "test".to_owned());
    meta.insert("mode".to_owned(), "serde".to_owned());
    PureSerdeRequest {
        label: "hello".to_owned(),
        meta,
        extra: json!({ "nested": [1, true, "ok"] }),
    }
}

fn assert_codec_mask_omits_rkyv() {
    let mask = <SerdeDemoService as CordisService>::PORTABLE_CODECS;
    assert!(mask.contains(WireCodec::Json));
    assert!(mask.contains(WireCodec::Cbor));
    assert!(mask.contains(WireCodec::Postcard));
    assert!(!mask.contains(WireCodec::Rkyv));
}

cordis_test! {
    async fn encode_decode_serde_roundtrip_and_rejections() {
        let req = sample_request();
        for codec in [WireCodec::Json, WireCodec::Cbor] {
            let bytes = encode_serde_portable(codec, &req).expect("encode serde");
            let decoded: PureSerdeRequest =
                decode_serde_portable(codec, bytes.as_slice()).expect("decode serde");
            assert_eq!(decoded, req);
        }

        // Postcard does not support serde_json::Value deserialize_any; verify simple pure-serde map struct.
        let mut map = HashMap::new();
        map.insert("k".to_owned(), "v".to_owned());
        let pc_bytes = encode_serde_portable(WireCodec::Postcard, &map).expect("postcard encode");
        let pc_decoded: HashMap<String, String> =
            decode_serde_portable(WireCodec::Postcard, pc_bytes.as_slice())
                .expect("postcard decode");
        assert_eq!(pc_decoded, map);

        // WireCodec::Rkyv MUST fail closed with CodecUnsupported.
        let enc_err = encode_serde_portable(WireCodec::Rkyv, &req)
            .expect_err("rkyv encode must fail closed");
        assert_eq!(enc_err.status, AbiStatusCode::CodecUnsupported as u32);
        let dec_err = decode_serde_portable::<PureSerdeRequest>(WireCodec::Rkyv, b"{}")
            .expect_err("rkyv decode must fail closed");
        assert_eq!(dec_err.status, AbiStatusCode::CodecUnsupported as u32);

        // JSON 65-level nesting (> 64 limit) MUST be rejected.
        let deep_json = format!("{}{}", "[".repeat(65), "]".repeat(65));
        let depth_err = decode_serde_portable::<Value>(WireCodec::Json, deep_json.as_bytes())
            .expect_err("deep JSON must fail");
        assert_eq!(depth_err.status, AbiStatusCode::InvalidArg as u32);
    }
}

cordis_test! {
    async fn pure_serde_service_static_and_portable_wire_codecs() {
        assert_codec_mask_omits_rkyv();

        let core_ctx = CoreContext::new();
        let bridge = NativeBridgeService::new(Arc::new(StreamBridge::new()));
        let _bridge_reg = core_ctx.provide(Arc::new(bridge)).expect("provide bridge");
        let sdk_ctx = Context::from_core(core_ctx);

        let local = Arc::new(SerdeDemoService::new(SerdeDemoImpl {
            ctx: sdk_ctx.clone(),
        }));

        // 1. Static lane sanity check.
        let static_reply = local
            .echo_multi(sample_request(), 3)
            .await
            .expect("static echo");
        assert_eq!(static_reply.echoed, "hello:3");
        assert_eq!(static_reply.count, 3);

        // 2. Forced Portable wire transport across Json & Cbor (with Value + HashMap).
        for codec in [WireCodec::Json, WireCodec::Cbor] {
            let transport = Arc::new(ForcedCodecTransport {
                codec,
                dispatch: Arc::clone(&local),
                ctx: sdk_ctx.clone(),
            });
            let proxy =
                SerdeDemoService::from_portable(transport).expect("portable proxy");

            let reply = proxy
                .echo_multi(sample_request(), 2)
                .await
                .expect("portable echo");
            assert_eq!(reply.echoed, "hello:2");
            assert_eq!(reply.extra, json!({ "nested": [1, true, "ok"] }));

            let err = proxy
                .fail_rpc(format!("boom-{codec:?}"))
                .await
                .expect_err("fail_rpc should propagate error");
            assert_eq!(err.code.as_deref(), Some("serde.demo/failed"));

            // Stream-returning RPC.
            let rx = proxy.stream_chunks(3).await.expect("stream_chunks");
            let mut got = Vec::new();
            while let Some(chunk) = rx.recv_serde().await.expect("recv_serde") {
                got.push(chunk.seq);
            }
            assert_eq!(got, vec![0, 1, 2]);

            // Tuple (Header, Stream) RPC.
            let (hdr, hrx) = proxy
                .stream_with_header("s-1".to_owned(), 2)
                .await
                .expect("stream_with_header");
            assert_eq!(hdr.stream_id, "s-1");
            assert_eq!(hdr.tags.get("kind").map(String::as_str), Some("headed"));
            let mut hgot = Vec::new();
            while let Some(chunk) = hrx.recv_serde().await.expect("recv_serde header") {
                hgot.push(chunk.seq);
            }
            assert_eq!(hgot, vec![0, 1]);

            // Tuple (Stream, Footer) RPC.
            let (frx, ftr) = proxy
                .stream_with_footer(2, 99)
                .await
                .expect("stream_with_footer");
            assert_eq!(ftr.checksum, 99);
            assert_eq!(ftr.note, json!({ "items": 2 }));
            let mut fgot = Vec::new();
            while let Some(chunk) = frx.recv_serde().await.expect("recv_serde footer") {
                fgot.push(chunk.seq);
            }
            assert_eq!(fgot, vec![0, 1]);
        }

        // Verify rkyv dispatch is rejected fail-closed by generated codec_mask check.
        let rkyv_err = local
            .dispatch_portable_with_ctx(
                Some(&sdk_ctx),
                "echo_multi".to_owned(),
                WireCodec::Rkyv,
                AbiBytes::from_vec(b"{}".to_vec()),
            )
            .await
            .expect_err("rkyv dispatch must be rejected");
        assert_eq!(rkyv_err.status, AbiStatusCode::CodecUnsupported as u32);

        // Verify Postcard is supported in the pure-serde codec mask.
        assert!(
            local
                .codec_mask()
                .contains(WireCodec::Postcard)
        );
    }
}

cordis_test! {
    async fn context_pure_serde_events_and_waterfalls() {
        let core_ctx = CoreContext::new();
        let ctx = Context::from_core(core_ctx);
        let json_only = CodecMask::from_codec(WireCodec::Json);

        // Fail-closed rejection when local_codecs == CodecMask::RKYV.
        let rkyv_only = CodecMask::from_codec(WireCodec::Rkyv);
        let rkyv_err = ctx
            .emit_serde("serde.evt.notify", Routing::Unscoped, &json!({"a": 1}), rkyv_only)
            .await
            .expect_err("emit_serde with RKYV mask must fail");
        assert!(matches!(rkyv_err, EventError::CodecUnsupported { .. }));

        // emit_serde + on_serde.
        let observed = Arc::new(Mutex::new(Vec::<Value>::new()));
        let obs_clone = Arc::clone(&observed);
        let _obs_sub = ctx
            .on_serde::<Value, _, _>("serde.evt.notify", json_only, move |val| {
                obs_clone.lock().push(val);
                async { Ok(()) }
            })
            .expect("on_serde");
        ctx.emit_serde(
            "serde.evt.notify",
            Routing::Unscoped,
            &json!({ "msg": "hi" }),
            json_only,
        )
        .await
        .expect("emit_serde");
        assert_eq!(*observed.lock(), vec![json!({ "msg": "hi" })]);

        // query_serde + on_serde_responder.
        let _resp_sub = ctx
            .on_serde_responder::<PureSerdeRequest, Value, _, _>(
                "serde.evt.query",
                json_only,
                ListenerOptions::default(),
                |req| async move { Ok(Some(json!({ "label": req.label, "extra": req.extra }))) },
            )
            .expect("on_serde_responder");
        let qres: QueryOutcome<Value> = ctx
            .query_serde("serde.evt.query", Routing::Unscoped, &sample_request(), json_only)
            .await
            .expect("query_serde");
        assert_eq!(
            qres,
            QueryOutcome::Answer(json!({
                "label": "hello",
                "extra": { "nested": [1, true, "ok"] }
            }))
        );

        // waterfall_serde + on_serde_mapper + on_serde_around.
        let _map_sub = ctx
            .on_serde_mapper::<Value, _, _>(
                "serde.evt.pipe",
                json_only,
                ListenerOptions::default(),
                |mut v| async move {
                    v["mapped"] = json!(true);
                    Ok(v)
                },
            )
            .expect("on_serde_mapper");
        let _around_sub = ctx
            .on_serde_around::<Value, _, _>(
                "serde.evt.pipe",
                json_only,
                ListenerOptions::default(),
                |mut v, next| async move {
                    v["before"] = json!(1);
                    let mut out = next.call(v).await?;
                    out["after"] = json!(2);
                    Ok(out)
                },
            )
            .expect("on_serde_around");
        let wres = ctx
            .waterfall_serde("serde.evt.pipe", Routing::Unscoped, &json!({}), json_only)
            .await
            .expect("waterfall_serde");
        assert_eq!(wres["mapped"], json!(true));
        assert_eq!(wres["before"], json!(1));
        assert_eq!(wres["after"], json!(2));

        // on_serde_prefix + on_serde_prefix_query.
        let seen_prefix = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_clone = Arc::clone(&seen_prefix);
        let _pfx_sub = ctx
            .on_serde_prefix::<Value, _, _>(
                "serde.pfx.",
                json_only,
                ListenerOptions::default(),
                move |name, _val| {
                    seen_clone.lock().push(name);
                    async { Ok(()) }
                },
            )
            .expect("on_serde_prefix");
        ctx.emit_serde("serde.pfx.one", Routing::Unscoped, &json!(1), json_only)
            .await
            .expect("emit prefix");
        assert_eq!(*seen_prefix.lock(), vec!["serde.pfx.one".to_owned()]);

        let _pfx_q_sub = ctx
            .on_serde_prefix_query::<Value, Value, _, _>(
                "serde.pq.",
                json_only,
                ListenerOptions::default(),
                |name, args| async move { Ok(Some(json!({ "name": name, "args": args }))) },
            )
            .expect("on_serde_prefix_query");
        let pqres: QueryOutcome<Value> = ctx
            .query_serde("serde.pq.echo", Routing::Unscoped, &json!({"x": 42}), json_only)
            .await
            .expect("query prefix");
        assert_eq!(
            pqres,
            QueryOutcome::Answer(json!({ "name": "serde.pq.echo", "args": { "x": 42 } }))
        );
    }
}
