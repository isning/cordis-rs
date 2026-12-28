//! Typed Event, listener role (`Observer`, `Responder`, `Mapper`, `Around`),
//! Scope routing, and generation cleanup tests for `cordis-plugin-sdk`.
#![cfg(feature = "host-static")]

use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use cordis_core::Context as CoreContext;
use cordis_plugin_sdk::prelude::*;
use parking_lot::Mutex;

#[cordis_data]
#[derive(PartialEq, Eq)]
struct MessagePayload {
    text: String,
}

struct MessageNotify;
impl Event for MessageNotify {
    const NAME: &'static str = "sdk.test.event.notify";
    type Args = MessagePayload;
    type Output = ();
}

struct CommandQuery;
impl Event for CommandQuery {
    const NAME: &'static str = "sdk.test.event.query";
    type Args = MessagePayload;
    type Output = String;
}

struct TextPipeline;
impl Event for TextPipeline {
    const NAME: &'static str = "sdk.test.event.pipeline";
    type Args = MessagePayload;
    type Output = String;
}

#[derive(Clone)]
struct ListenerCfg {
    tag: String,
    hits: Arc<AtomicUsize>,
    log: Arc<Mutex<Vec<String>>>,
}

impl PluginConfig for ListenerCfg {}

#[cordis_plugin(name = "sdk.test.event_listener", export = false)]
async fn event_listener(ctx: Context, cfg: ListenerCfg) -> PluginResult {
    // 1. Observer
    let obs_tag = cfg.tag.clone();
    let obs_hits = Arc::clone(&cfg.hits);
    let obs_log = Arc::clone(&cfg.log);
    let _ = ctx.on::<MessageNotify, _>(observer_sync(
        move |_ctx: CoreContext, payload: MessagePayload| {
            obs_hits.fetch_add(1, Ordering::SeqCst);
            obs_log
                .lock()
                .push(format!("obs:{}:{}", obs_tag, payload.text));
            Ok::<(), Infallible>(())
        },
    ))?;

    // 2. Responder
    let resp_tag = cfg.tag.clone();
    let _ = ctx.on::<CommandQuery, _>(responder_sync(
        move |_ctx: CoreContext, payload: MessagePayload| {
            if payload.text.starts_with("ping:") {
                Ok::<Option<String>, Infallible>(Some(format!(
                    "pong:{}:{}",
                    resp_tag, payload.text
                )))
            } else {
                Ok(None)
            }
        },
    ))?;

    // 3. Mapper
    let map_tag = cfg.tag.clone();
    let _ = ctx.on::<TextPipeline, _>(mapper_sync(
        move |_ctx: CoreContext, mut payload: MessagePayload| {
            payload.text = format!("[map:{}]{}", map_tag, payload.text);
            Ok::<MessagePayload, Infallible>(payload)
        },
    ))?;

    // 4. Around with single-use `next`
    let around_tag = cfg.tag.clone();
    let _ = ctx.on::<TextPipeline, _>(around(
        move |_ctx: CoreContext, payload: MessagePayload, next: Next<TextPipeline>| {
            let around_tag = around_tag.clone();
            async move {
                let inner = next.call(payload).await?;
                Ok::<String, PluginError>(format!("around<{}>({})", around_tag, inner))
            }
        },
    ))?;

    Ok(())
}

#[tokio::test]
async fn all_four_listener_roles_and_generation_cleanup_work() {
    let root = CoreContext::new();
    let hits = Arc::new(AtomicUsize::new(0));
    let log = Arc::new(Mutex::new(Vec::new()));

    let handle = root
        .spawn(
            event_listener
                .prepare_plugin(ListenerCfg {
                    tag: "v1".to_owned(),
                    hits: Arc::clone(&hits),
                    log: Arc::clone(&log),
                })
                .unwrap(),
        )
        .await
        .unwrap();

    let sdk_root = Context::from_core(root.clone());

    // Observer via emit
    sdk_root
        .emit::<MessageNotify>(
            Routing::Unscoped,
            MessagePayload {
                text: "hello".to_owned(),
            },
        )
        .await
        .unwrap();
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert_eq!(*log.lock(), vec!["obs:v1:hello".to_owned()]);

    // Responder via query
    let answer = sdk_root
        .query::<CommandQuery>(
            Routing::Unscoped,
            MessagePayload {
                text: "ping:1".to_owned(),
            },
        )
        .await
        .unwrap();
    assert_eq!(answer, QueryOutcome::Answer("pong:v1:ping:1".to_owned()));

    let miss = sdk_root
        .query::<CommandQuery>(
            Routing::Unscoped,
            MessagePayload {
                text: "other".to_owned(),
            },
        )
        .await
        .unwrap();
    assert_eq!(miss, QueryOutcome::Miss);

    // Mapper + Around via waterfall
    let piped = sdk_root
        .waterfall::<TextPipeline, _, _, Infallible>(
            Routing::Unscoped,
            MessagePayload {
                text: "body".to_owned(),
            },
            |p| async move { Ok(format!("tail({})", p.text)) },
        )
        .await
        .unwrap();
    assert_eq!(piped, "around<v1>(tail([map:v1]body))");

    // Restart replaces generation cleanly -> old listeners unregistered, new ones active
    handle.restart().await.unwrap();
    sdk_root
        .emit::<MessageNotify>(
            Routing::Unscoped,
            MessagePayload {
                text: "after-restart".to_owned(),
            },
        )
        .await
        .unwrap();
    assert_eq!(hits.load(Ordering::SeqCst), 2);

    // Dispose unregisters all listeners -> zero residual callbacks
    handle.dispose().await.unwrap();
    sdk_root
        .emit::<MessageNotify>(
            Routing::Unscoped,
            MessagePayload {
                text: "after-dispose".to_owned(),
            },
        )
        .await
        .unwrap();
    assert_eq!(hits.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn scoped_vs_unscoped_routing_preserves_ancestor_and_tenant_isolation() {
    let root = CoreContext::new();
    let sdk_root = Context::from_core(root.clone());
    let tenant_a = sdk_root.with_child_scope().unwrap();
    let tenant_b = sdk_root.with_child_scope().unwrap();
    let tenant_a_child = tenant_a.with_child_scope().unwrap();

    let log = Arc::new(Mutex::new(Vec::new()));

    // Register global listener on sibling tenant_b, ancestor listener on tenant_a,
    // and isolated listener on tenant_b.
    let log_g = Arc::clone(&log);
    let _g = tenant_b
        .on_with::<MessageNotify, _>(
            observer_sync(move |_ctx: CoreContext, payload: MessagePayload| {
                log_g.lock().push(format!("obs:global:{}", payload.text));
                Ok::<(), Infallible>(())
            }),
            ListenerOptions::default().global(),
        )
        .unwrap();

    let log_a = Arc::clone(&log);
    let _a = tenant_a
        .on::<MessageNotify, _>(observer_sync(
            move |_ctx: CoreContext, payload: MessagePayload| {
                log_a.lock().push(format!("obs:tenant-a:{}", payload.text));
                Ok::<(), Infallible>(())
            },
        ))
        .unwrap();

    let log_b = Arc::clone(&log);
    let _b = tenant_b
        .on::<MessageNotify, _>(observer_sync(
            move |_ctx: CoreContext, payload: MessagePayload| {
                log_b.lock().push(format!("obs:tenant-b:{}", payload.text));
                Ok::<(), Infallible>(())
            },
        ))
        .unwrap();

    // Scoped dispatch in tenant_a_child reaches global + tenant_a (ancestor), NOT tenant_b.
    tenant_a_child
        .emit::<MessageNotify>(
            Routing::Scoped(tenant_a_child.scope().unwrap()),
            MessagePayload {
                text: "scoped-a".to_owned(),
            },
        )
        .await
        .unwrap();
    let scoped_entries = log.lock().clone();
    assert!(scoped_entries.contains(&"obs:global:scoped-a".to_owned()));
    assert!(scoped_entries.contains(&"obs:tenant-a:scoped-a".to_owned()));
    assert!(!scoped_entries.contains(&"obs:tenant-b:scoped-a".to_owned()));

    // Unscoped dispatch reaches all three.
    log.lock().clear();
    tenant_a_child
        .emit::<MessageNotify>(
            Routing::Unscoped,
            MessagePayload {
                text: "all".to_owned(),
            },
        )
        .await
        .unwrap();
    let unscoped_entries = log.lock().clone();
    assert_eq!(unscoped_entries.len(), 3);
    assert!(unscoped_entries.contains(&"obs:tenant-b:all".to_owned()));
}

#[tokio::test]
async fn portable_responder_mapper_around_prefix_query_and_raw_wire_work() {
    use cordis_plugin_sdk::{CodecMask, QueryOutcome, WireCodec, decode_portable, encode_portable};

    let root = CoreContext::new();
    let ctx = Context::from_core(root.clone());

    let _sub_resp = ctx
        .on_portable_responder::<i64, i64, _, _>(
            "demo/query",
            CodecMask::ALL,
            ListenerOptions::default().global(),
            |x| async move { Ok(Some(x * 10)) },
        )
        .expect("responder");

    let mask = ctx.event_wire_codec_mask("demo/query");
    assert!(mask.contains(WireCodec::Json));

    let ans: QueryOutcome<i64> = ctx
        .query_portable("demo/query", Routing::Unscoped, &7i64, CodecMask::ALL)
        .await
        .expect("query_portable");
    assert_eq!(ans, QueryOutcome::Answer(70));

    let raw_in = encode_portable(WireCodec::Json, &9i64).expect("encode");
    let raw_out = ctx
        .query_wire_raw(
            "demo/query",
            Routing::Unscoped,
            WireCodec::Json,
            raw_in,
            Some(42),
        )
        .await
        .expect("query_wire_raw");
    match raw_out {
        QueryOutcome::Answer((c, bytes)) => {
            let val: i64 = decode_portable(c, &bytes).expect("decode");
            assert_eq!(val, 90);
        }
        QueryOutcome::Miss => panic!("expected answer"),
    }

    let _sub_map = ctx
        .on_portable_mapper::<i64, _, _>(
            "demo/wf",
            CodecMask::ALL,
            ListenerOptions::default().global(),
            |x| async move { Ok(x + 5) },
        )
        .expect("mapper");
    let _sub_around = ctx
        .on_portable_around::<i64, _, _>(
            "demo/wf",
            CodecMask::ALL,
            ListenerOptions::default().global().prepend(),
            |x, next| async move {
                let inner = next.call(x * 2).await?;
                Ok(inner + 1)
            },
        )
        .expect("around");

    let wf_out: i64 = ctx
        .waterfall_portable("demo/wf", Routing::Unscoped, &10i64, CodecMask::ALL)
        .await
        .expect("waterfall");
    // around prepends: (10 * 2) -> mapper (+5 = 25) -> around (+1 = 26)
    assert_eq!(wf_out, 26);

    let seen_origin = Arc::new(AtomicUsize::new(0));
    let seen_origin_c = Arc::clone(&seen_origin);
    let _sub_prefix = ctx
        .on_wire_prefix_query(
            "demo/pfx/",
            CodecMask::ALL,
            ListenerOptions::default().global(),
            move |name, codec, payload, origin| {
                let seen_origin_c = Arc::clone(&seen_origin_c);
                async move {
                    if let Some(tag) = origin {
                        seen_origin_c.store(tag as usize, Ordering::Release);
                    }
                    let v: i64 = decode_portable(codec, &payload)?;
                    assert_eq!(name, "demo/pfx/item");
                    let out = encode_portable(codec, &(v + 100))?;
                    Ok(Some((codec, out)))
                }
            },
        )
        .expect("prefix query");

    let pfx_in = encode_portable(WireCodec::Json, &23i64).expect("encode");
    let pfx_out = ctx
        .query_wire_raw(
            "demo/pfx/item",
            Routing::Unscoped,
            WireCodec::Json,
            pfx_in,
            Some(777),
        )
        .await
        .expect("prefix query_wire_raw");
    assert_eq!(seen_origin.load(Ordering::Acquire), 777);
    match pfx_out {
        QueryOutcome::Answer((c, bytes)) => {
            let v: i64 = decode_portable(c, &bytes).expect("decode");
            assert_eq!(v, 123);
        }
        QueryOutcome::Miss => panic!("expected prefix query answer"),
    }

    // Verify 0xFF unregistered intersection and narrowed single-codec (Json-only) negotiation
    // across `event_wire_codec_mask`, `emit_portable`, `query_portable`, and `waterfall_portable`.
    assert_eq!(
        ctx.event_wire_codec_mask("demo/unregistered"),
        CodecMask::ALL
    );
    ctx.emit_portable(
        "demo/unregistered",
        Routing::Unscoped,
        &5i64,
        CodecMask::ALL,
    )
    .await
    .expect("unregistered emit_portable");
    assert_eq!(
        ctx.query_portable::<_, i64>(
            "demo/unregistered",
            Routing::Unscoped,
            &5i64,
            CodecMask::ALL
        )
        .await
        .expect("unregistered query_portable"),
        QueryOutcome::Miss
    );
    assert_eq!(
        ctx.waterfall_portable(
            "demo/unregistered",
            Routing::Unscoped,
            &5i64,
            CodecMask::ALL
        )
        .await
        .expect("unregistered waterfall_portable"),
        5
    );

    let json_only = CodecMask::from_codec(WireCodec::Json);
    let json_emit_seen = Arc::new(Mutex::new(Vec::<(i64, Option<u64>)>::new()));
    let json_emit_seen_c = Arc::clone(&json_emit_seen);
    let _json_obs = root
        .on_wire_with(
            "demo/json-emit",
            cordis_core::event::WireCodecMask::from(json_only),
            cordis_core::event::observer_sync(
                move |_, p: cordis_core::event::OpaqueWirePayload| {
                    assert_eq!(
                        p.codec,
                        cordis_core::event::WireCodecId::from(WireCodec::Json)
                    );
                    let val: i64 = decode_portable(
                        WireCodec::Json,
                        &cordis_plugin_sdk::AbiBytes::from_slice(p.bytes.as_slice()),
                    )
                    .unwrap();
                    json_emit_seen_c.lock().push((val, p.origin_tag));
                    Ok::<_, std::convert::Infallible>(())
                },
            ),
            cordis_core::event::ListenerOptions::default().global(),
        )
        .unwrap();
    assert_eq!(ctx.event_wire_codec_mask("demo/json-emit"), json_only);
    ctx.emit_portable("demo/json-emit", Routing::Unscoped, &11i64, CodecMask::ALL)
        .await
        .expect("json-only emit_portable");
    assert_eq!(json_emit_seen.lock().len(), 1);
    assert_eq!(json_emit_seen.lock()[0].0, 11);
    assert!(
        ctx.emit_portable(
            "demo/json-emit",
            Routing::Unscoped,
            &11i64,
            CodecMask::from_codec(WireCodec::Cbor),
        )
        .await
        .is_err()
    );

    let raw_emit_bytes = encode_portable(WireCodec::Json, &19i64).expect("encode raw emit");
    ctx.emit_wire_raw(
        "demo/json-emit",
        Routing::Unscoped,
        WireCodec::Json,
        raw_emit_bytes,
        Some(888),
    )
    .await
    .expect("json-only emit_wire_raw");
    assert_eq!(json_emit_seen.lock().len(), 2);
    assert_eq!(json_emit_seen.lock()[1], (19, Some(888)));
    assert!(
        ctx.emit_wire_raw(
            "demo/json-emit",
            Routing::Unscoped,
            WireCodec::Cbor,
            cordis_plugin_sdk::AbiBytes::empty(),
            None,
        )
        .await
        .is_err()
    );

    let _json_resp = ctx
        .on_portable_responder::<i64, i64, _, _>(
            "demo/json-q",
            json_only,
            ListenerOptions::default(),
            |x| async move { Ok(Some(x + 3)) },
        )
        .expect("json responder");
    assert_eq!(
        ctx.query_portable::<_, i64>("demo/json-q", Routing::Unscoped, &12i64, CodecMask::ALL)
            .await
            .expect("json-only query_portable"),
        QueryOutcome::Answer(15)
    );

    let _json_map = ctx
        .on_portable_mapper::<i64, _, _>(
            "demo/json-wf",
            json_only,
            ListenerOptions::default(),
            |x| async move { Ok(x + 9) },
        )
        .expect("json mapper");
    assert_eq!(
        ctx.waterfall_portable("demo/json-wf", Routing::Unscoped, &4i64, CodecMask::ALL)
            .await
            .expect("json-only waterfall_portable"),
        13
    );

    drop(root);
}
