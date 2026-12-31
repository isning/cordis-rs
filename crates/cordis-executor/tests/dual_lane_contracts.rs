//! Dual-lane service contract tests (NativeAbi zero-serialization + multi-codec Portable).

#[path = "../../../tests/support/harness.rs"]
mod harness;
use harness::cordis_test;

use cordis_core::service::{
    ExecutorLocalLookupError, PortableContract, PortableServiceError, PortableValueNode,
    ServiceName, ValuePacket,
};
use cordis_core::{Context, Plugin, PreparedPlugin};
use cordis_executor::{
    CodecCacheTarget, CodecId, CodecNegotiationError, CodecRequest, CodecResponse,
    CodecServiceError, CodecSet, ExecutorFuture, ForeignContext, ForeignInstance, ForeignPlugin,
    NativeAbiContract, NativeAbiError, NativeAbiTable, PluginExecutor, PortableCodecCache,
    bind_codec_service, provide_codec_service,
};
use cordis_plugin_abi::v1::ContractFingerprint;
use parking_lot::Mutex;
use std::convert::Infallible;
use std::num::NonZeroU64;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Default)]
struct Captures(Mutex<Vec<ForeignContext>>);

struct CaptureExecutor(Arc<Captures>);

impl PluginExecutor for CaptureExecutor {
    type Config = ();
    type Definition = ();
    type Instance = CaptureInstance;
    type Error = Infallible;

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    fn instantiate(&self, (): ()) -> ExecutorFuture<'_, Result<CaptureInstance, Infallible>> {
        let captures = Arc::clone(&self.0);
        Box::pin(async move { Ok(CaptureInstance(captures)) })
    }
}

struct CaptureInstance(Arc<Captures>);

impl ForeignInstance for CaptureInstance {
    type Error = Infallible;

    fn activate(&mut self, context: ForeignContext) -> ExecutorFuture<'_, Result<(), Infallible>> {
        assert!(
            context
                .bind_portable_execution_domain(
                    cordis_core::__internal::PortableExecutionDomain::reentrant()
                )
                .is_ok()
        );
        self.0.0.lock().push(context);
        Box::pin(async { Ok(()) })
    }

    fn close(self) -> ExecutorFuture<'static, Result<(), Infallible>> {
        Box::pin(async { Ok(()) })
    }
}

async fn spawn_pair(
    root: &Context,
) -> (
    cordis_core::FiberHandle,
    ForeignContext,
    cordis_core::FiberHandle,
    ForeignContext,
) {
    let captures = Arc::new(Captures::default());
    let mut handles = Vec::new();
    for name in ["provider", "consumer"] {
        let plugin = ForeignPlugin::new(name, Arc::new(CaptureExecutor(Arc::clone(&captures))));
        let input = Plugin::prepare(&plugin, ()).unwrap();
        handles.push(
            root.spawn(PreparedPlugin::from_input(plugin, input))
                .await
                .unwrap(),
        );
    }
    let contexts = std::mem::take(&mut *captures.0.lock());
    let consumer_handle = handles.pop().unwrap();
    let provider_handle = handles.pop().unwrap();
    (
        provider_handle,
        contexts[0].clone(),
        consumer_handle,
        contexts[1].clone(),
    )
}

struct ZeroCopyCounter {
    hits: AtomicUsize,
}

impl ZeroCopyCounter {
    fn bump(&self, delta: usize) -> usize {
        self.hits.fetch_add(delta, Ordering::SeqCst) + delta
    }
}

cordis_test!(
    async fn native_abi_lane_transfers_zero_serialization_endpoint_and_enforces_contract_and_staleness()
     {
        let root = Context::new();
        let (provider_handle, provider_ctx, consumer_handle, consumer_ctx) =
            spawn_pair(&root).await;
        let table = Arc::new(NativeAbiTable::new());
        let service_name = ServiceName::new("cordis.test.native.counter");
        use cordis_plugin_abi::stabby_v1::{AbiStr, AbiTypeReport};
        let report_u64 = AbiTypeReport {
            type_name: AbiStr::from("u64"),
            fingerprint: ContractFingerprint::from_schema("u64"),
            size: std::mem::size_of::<u64>(),
            align: std::mem::align_of::<u64>(),
        };
        let report_u32 = AbiTypeReport {
            type_name: AbiStr::from("u32"),
            fingerprint: ContractFingerprint::from_schema("u32"),
            size: std::mem::size_of::<u32>(),
            align: std::mem::align_of::<u32>(),
        };
        let contract = NativeAbiContract::new("stabby", "72", "counter.v1", &report_u64);
        let wrong_layout = NativeAbiContract::new("stabby", "72", "counter.v1", &report_u32);

        let endpoint = Arc::new(ZeroCopyCounter {
            hits: AtomicUsize::new(0),
        });
        let _pub = table
            .provide(
                &provider_ctx,
                service_name.clone(),
                &contract,
                Arc::clone(&endpoint),
            )
            .unwrap();
        assert_eq!(table.len(), 1);

        // Wrong layout hash fails deterministically before dereferencing any endpoint.
        assert!(matches!(
            table.try_get::<ZeroCopyCounter>(&consumer_ctx, &service_name, &wrong_layout),
            Err(NativeAbiError::Lookup(
                ExecutorLocalLookupError::ContractMismatch { .. }
            ))
        ));

        // Exact contract yields the exact Arc pointer (zero serialization, ptr_eq).
        let resolved = table
            .try_get::<ZeroCopyCounter>(&consumer_ctx, &service_name, &contract)
            .unwrap();
        assert!(Arc::ptr_eq(resolved.get().unwrap(), &endpoint));
        assert_eq!(resolved.get().unwrap().bump(5), 5);
        assert_eq!(endpoint.hits.load(Ordering::SeqCst), 5);

        // Disposing the provider retires the table entry and makes existing refs stale.
        provider_handle.dispose().await.unwrap();
        assert!(table.is_empty());
        assert!(matches!(
            resolved.get(),
            Err(NativeAbiError::Lookup(
                ExecutorLocalLookupError::StaleOccurrence { .. }
            ))
        ));

        consumer_handle.dispose().await.unwrap();
    }
);

cordis_test!(
    async fn portable_lane_negotiates_highest_priority_codec_and_falls_back_cleanly() {
        let root = Context::new();
        let (provider_handle, provider_ctx, consumer_handle, consumer_ctx) =
            spawn_pair(&root).await;
        let service_name = ServiceName::new("cordis.test.portable.echo");
        let contract =
            PortableContract::new("cordis.test", "dual", "echo", "1.0.0", [9; 32]).unwrap();
        let guest_calls = Arc::new(AtomicUsize::new(0));
        let seen_codecs = Arc::new(Mutex::new(Vec::new()));

        let calls_ref = Arc::clone(&guest_calls);
        let seen_ref = Arc::clone(&seen_codecs);
        let _pub = provide_codec_service(
            &provider_ctx,
            service_name.clone(),
            contract.clone(),
            CodecSet::rust_default(),
            None,
            move |req: CodecRequest| {
                let calls_ref = Arc::clone(&calls_ref);
                let seen_ref = Arc::clone(&seen_ref);
                Box::pin(async move {
                    calls_ref.fetch_add(1, Ordering::SeqCst);
                    seen_ref.lock().push(req.codec);
                    Ok(CodecResponse {
                        codec: req.codec,
                        payload: req.payload,
                    })
                })
            },
        )
        .unwrap();

        // Rust consumer prefers rkyv -> negotiates rkyv.
        let rust_client = bind_codec_service(
            &consumer_ctx,
            &service_name,
            &contract,
            &CodecSet::rust_default(),
        )
        .unwrap();
        assert_eq!(rust_client.codec(), CodecId::Rkyv);
        let out = rust_client
            .call("echo", b"hello-rkyv".to_vec())
            .await
            .unwrap();
        assert_eq!(out, b"hello-rkyv");

        // Polyglot consumer supports [cbor, json] -> negotiates cbor.
        let polyglot_client = bind_codec_service(
            &consumer_ctx,
            &service_name,
            &contract,
            &CodecSet::polyglot_default(),
        )
        .unwrap();
        assert_eq!(polyglot_client.codec(), CodecId::Cbor);
        let out = polyglot_client
            .call("echo", b"hello-cbor".to_vec())
            .await
            .unwrap();
        assert_eq!(out, b"hello-cbor");

        assert_eq!(guest_calls.load(Ordering::SeqCst), 2);
        assert_eq!(*seen_codecs.lock(), vec![CodecId::Rkyv, CodecId::Cbor]);

        provider_handle.dispose().await.unwrap();
        consumer_handle.dispose().await.unwrap();
    }
);

cordis_test!(
    async fn portable_lane_rejects_contract_mismatch_unsupported_codec_and_stale_provider_before_guest()
     {
        let root = Context::new();
        let (provider_handle, provider_ctx, consumer_handle, consumer_ctx) =
            spawn_pair(&root).await;
        let service_name = ServiceName::new("cordis.test.portable.strict");
        let contract =
            PortableContract::new("cordis.test", "dual", "strict", "1.0.0", [21; 32]).unwrap();
        let wrong_contract =
            PortableContract::new("cordis.test", "dual", "strict", "1.0.0", [22; 32]).unwrap();
        let fp_expected = ContractFingerprint(NonZeroU64::new(0x1111_2222_3333_4444).unwrap());
        let fp_mismatch = ContractFingerprint(NonZeroU64::new(0x9999_8888_7777_6666).unwrap());
        let guest_calls = Arc::new(AtomicUsize::new(0));

        let calls_ref = Arc::clone(&guest_calls);
        let _pub = provide_codec_service(
            &provider_ctx,
            service_name.clone(),
            contract.clone(),
            CodecSet::new([CodecId::Cbor]),
            Some(fp_expected),
            move |req: CodecRequest| {
                let calls_ref = Arc::clone(&calls_ref);
                Box::pin(async move {
                    calls_ref.fetch_add(1, Ordering::SeqCst);
                    Ok(CodecResponse {
                        codec: req.codec,
                        payload: req.payload,
                    })
                })
            },
        )
        .unwrap();

        // 1. Contract mismatch rejected by core before any codec handshake or guest call.
        assert!(matches!(
            bind_codec_service(
                &consumer_ctx,
                &service_name,
                &wrong_contract,
                &CodecSet::polyglot_default()
            ),
            Err(CodecServiceError::Service(
                PortableServiceError::ContractMismatch { .. }
            ))
        ));

        // 2. Disjoint codec set fails at bind time without invoking guest logic.
        assert!(matches!(
            bind_codec_service(
                &consumer_ctx,
                &service_name,
                &contract,
                &CodecSet::new([CodecId::Rkyv])
            ),
            Err(CodecServiceError::Negotiation(
                CodecNegotiationError::NoCommonCodec { .. }
            ))
        ));
        assert_eq!(guest_calls.load(Ordering::SeqCst), 0);

        // 3. Direct PortableServiceRef packet invocation with unsupported codec (`json`)
        //    is rejected before guest handler runs (`cordis/codec-unsupported`).
        let raw_ref = consumer_ctx.try_portable(&service_name, &contract).unwrap();
        let unsupported_json_packet = ValuePacket {
            root: 0,
            nodes: vec![
                PortableValueNode::Fields(vec![
                    ("codec".into(), 1),
                    ("method".into(), 2),
                    ("payload".into(), 3),
                ]),
                PortableValueNode::Text("json".to_owned()),
                PortableValueNode::Text("run".to_owned()),
                PortableValueNode::Bytes(Vec::new().into()),
            ],
        };
        assert!(matches!(
            raw_ref.invoke(unsupported_json_packet).await,
            Err(PortableServiceError::Provider(ref failure))
                if failure.code == "cordis/codec-unsupported"
        ));
        assert_eq!(guest_calls.load(Ordering::SeqCst), 0);

        // 4. Non-zero ContractFingerprint mismatch is rejected with `cordis/abi-mismatch`
        //    before guest handler runs, while matching fingerprint succeeds.
        let cache = PortableCodecCache::new();
        assert!(matches!(
            cache
                .call_with_invalidation(
                    CodecCacheTarget {
                        realm_key: 0,
                        context: &consumer_ctx,
                        name: &service_name,
                        contract: &contract,
                        fingerprint: Some(fp_mismatch),
                    },
                    &CodecSet::polyglot_default(),
                    "run",
                    |_| Ok(b"payload".to_vec()),
                )
                .await,
            Err(CodecServiceError::Service(PortableServiceError::Provider(ref failure)))
                if failure.code == "cordis/abi-mismatch"
        ));
        assert_eq!(guest_calls.load(Ordering::SeqCst), 0);

        let client = bind_codec_service(
            &consumer_ctx,
            &service_name,
            &contract,
            &CodecSet::polyglot_default(),
        )
        .unwrap();

        // 5. Post-dispose stale handle fails deterministically without invoking guest.
        provider_handle.dispose().await.unwrap();
        assert!(matches!(
            client.call("run", vec![]).await,
            Err(CodecServiceError::Service(
                PortableServiceError::StaleOccurrence { .. }
            ))
        ));
        assert_eq!(guest_calls.load(Ordering::SeqCst), 0);

        consumer_handle.dispose().await.unwrap();
    }
);
