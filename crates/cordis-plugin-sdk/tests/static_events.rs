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
            Routing::Scoped(tenant_a_child.scope().unwrap().as_core().unwrap().clone()),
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
