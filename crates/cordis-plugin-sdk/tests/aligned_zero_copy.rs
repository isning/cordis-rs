//! Forward/invariant tests verifying zero-copy `AlignedBytes16`, `ArchivedView<T>`,
//! `rkyv` cross-boundary events, and `O(1)` `CordisFfiTransfer` pointer ownership.

use cordis_plugin_sdk::{
    AlignedBytes16, ArchivedView, BoxFuture, Context, CordisFfiTransfer, CordisPortableCodec,
    CordisServiceContract, DynamicPortableClient, PluginError, PluginResult, PortableTransport,
    WireCodec, cordis_data, cordis_service, encode_rkyv_aligned, event,
};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

const ONE_MIB: usize = 1024 * 1024;

#[cordis_data]
#[derive(PartialEq, Eq)]
struct LargeBlobPacket {
    id: u64,
    label: String,
    payload: Vec<u8>,
}

fn make_1mib_packet(id: u64) -> LargeBlobPacket {
    let payload: Vec<u8> = (0..ONE_MIB).map(|i| (i.wrapping_mul(31) ^ (id as usize)) as u8).collect();
    LargeBlobPacket {
        id,
        label: format!("blob-{id}"),
        payload,
    }
}

struct LargeBlobEvent;

impl event::Event for LargeBlobEvent {
    const NAME: &'static str = "test.zero_copy.large_blob";
    type Args = LargeBlobPacket;
    type Output = ();
}

#[cordis_service(name = "test.zero_copy.blob_service", portable)]
trait BlobService: Send + Sync + 'static {
    async fn echo_aligned(&self, raw: AlignedBytes16) -> AlignedBytes16;
    async fn fetch_blob(&self, id: u64) -> PluginResult<LargeBlobPacket>;
}

struct BlobServiceImpl {
    last_received_ptr: Arc<AtomicUsize>,
}

impl BlobService for BlobServiceImpl {
    async fn echo_aligned(&self, raw: AlignedBytes16) -> AlignedBytes16 {
        self.last_received_ptr
            .store(raw.as_slice().as_ptr() as usize, Ordering::SeqCst);
        raw
    }

    async fn fetch_blob(&self, id: u64) -> PluginResult<LargeBlobPacket> {
        Ok(make_1mib_packet(id))
    }
}

/// In-process `PortableTransport` that delivers `AlignedBytes16` buffers
/// directly to a `#[cordis_service(portable)]` provider without any `Vec<u8>`
/// downgrade copy.
struct DirectAlignedPortableTransport {
    codec: WireCodec,
    service: BlobServiceService,
}

impl PortableTransport for DirectAlignedPortableTransport {
    fn codec(&self) -> WireCodec {
        self.codec
    }

    fn invoke_sync(
        &self,
        _method: &str,
        _payload: AlignedBytes16,
    ) -> Result<AlignedBytes16, PluginError> {
        Err(PluginError::with_code(
            "cordis/portable-sync-unsupported",
            "async transport only",
        ))
    }

    fn invoke<'a>(
        &'a self,
        method: &'a str,
        payload: AlignedBytes16,
    ) -> BoxFuture<'a, Result<AlignedBytes16, PluginError>> {
        Box::pin(async move {
            // For `echo_aligned` in rkyv mode, pass the aligned buffer directly
            // to the service's zero-copy `echo_aligned` method so the exact
            // sender `AlignedVec<16>` allocation flows untouched.
            if method == "echo_aligned" && self.codec == WireCodec::Rkyv {
                return Ok(self.service.echo_aligned(payload).await);
            }
            self.service
                .dispatch_portable(method, self.codec, &payload)
                .await
        })
    }
}

#[tokio::test]
async fn portable_service_rkyv_zero_copy_pointer_invariant() {
    let packet = make_1mib_packet(7);
    let encoded = encode_rkyv_aligned(&packet).expect("encode_rkyv_aligned 1 MiB");
    assert!(encoded.is_aligned_16());
    let sender_base_ptr = encoded.as_slice().as_ptr() as usize;
    let sender_len = encoded.len();

    // 1. Direct AlignedBytes16 delivery through PortableTransport into ArchivedView<T>:
    //    exact pointer equality (backing_base_ptr == sender_base_ptr, 0 realignment copies).
    let seen_ptr = Arc::new(AtomicUsize::new(0));
    let svc = BlobServiceService::new(BlobServiceImpl {
        last_received_ptr: Arc::clone(&seen_ptr),
    });
    let transport: Arc<dyn PortableTransport> = Arc::new(DirectAlignedPortableTransport {
        codec: WireCodec::Rkyv,
        service: svc.clone(),
    });
    let client = BlobServiceService::from_portable_transport(Arc::clone(&transport));

    let returned = client.echo_aligned(encoded.clone()).await;
    assert_eq!(seen_ptr.load(Ordering::SeqCst), sender_base_ptr);

    let view = LargeBlobPacket::access_archived(returned).expect("ArchivedView::access");
    let backing_base_ptr = view.backing().as_slice().as_ptr() as usize;
    assert_eq!(
        backing_base_ptr, sender_base_ptr,
        "portable service delivery must preserve exact AlignedVec<16> base pointer with zero realignment copy"
    );

    let payload_ptr = view.get().payload.as_ptr() as usize;
    let payload_len = view.get().payload.len();
    assert_eq!(payload_len, ONE_MIB);
    assert!(
        payload_ptr >= sender_base_ptr && payload_ptr + payload_len <= sender_base_ptr + sender_len,
        "archived 1 MiB payload pointer must lie inside the sender's original AlignedVec<16> buffer"
    );
    assert_eq!(view.get().id.to_native(), 7);
    assert_eq!(view.get().label.as_str(), "blob-7");
    assert_eq!(view.get().payload.as_slice(), packet.payload.as_slice());

    // 2. Portable endpoint (`into_portable_endpoint`) returning 1 MiB via
    //    `into_abi_owned_bytes` -> `from_abi_owned_bytes` preserves 16-byte
    //    alignment and exact AbiOwnedBytes pointer with zero copy.
    let (state, dispatch_fn, drop_fn) = svc
        .into_portable_endpoint()
        .expect("portable endpoint enabled");
    let req_args = 99u64.encode_wire(WireCodec::Rkyv).expect("encode id");
    let method = "fetch_blob";
    let abi_res = dispatch_fn(
        state,
        cordis_plugin_abi::c_abi_v1::CODEC_RKYV,
        method.as_ptr(),
        method.len(),
        req_args.as_ptr(),
        req_args.len(),
    )
    .await;
    drop_fn(state);

    let abi_payload = match abi_res {
        cordis_plugin_abi::stabby_v1::AbiBytesResult::Ok { payload, .. } => payload,
        other => panic!("unexpected portable dispatch result: {other:?}"),
    };
    assert!(abi_payload.is_aligned_16());
    let abi_base_ptr = abi_payload.as_slice().as_ptr() as usize;

    let adopted = AlignedBytes16::from_abi_owned_bytes(abi_payload);
    assert_eq!(
        adopted.as_slice().as_ptr() as usize,
        abi_base_ptr,
        "from_abi_owned_bytes must adopt 16-byte-aligned AbiOwnedBytes with zero copy"
    );

    let decoded = PluginResult::<LargeBlobPacket>::decode_wire(WireCodec::Rkyv, &adopted)
        .expect("decode Result<LargeBlobPacket, PluginError>")
        .expect("Ok(LargeBlobPacket)");
    assert_eq!(decoded.id, 99);
    assert_eq!(decoded.payload.len(), ONE_MIB);
    assert_eq!(decoded.payload, make_1mib_packet(99).payload);

    // 3. DynamicPortableClient::call_raw_aligned delivers exact pointer end-to-end.
    let dyn_client = DynamicPortableClient::from_transport(
        "test.zero_copy.blob_service",
        WireCodec::Rkyv,
        transport,
    );
    let dyn_resp = dyn_client
        .call_raw_aligned("echo_aligned", encoded)
        .await
        .expect("call_raw_aligned");
    assert_eq!(dyn_resp.as_slice().as_ptr() as usize, sender_base_ptr);
}

#[tokio::test]
async fn cross_boundary_event_on_observer_archived_zero_copy_pointer_invariant() {
    let core_ctx = cordis_core::Context::new();
    let sdk_ctx = Context::from_core(core_ctx);

    let packet = make_1mib_packet(42);
    let encoded = encode_rkyv_aligned(&packet).expect("encode_rkyv_aligned 1 MiB");
    assert!(encoded.is_aligned_16());
    let sender_base_ptr = encoded.as_slice().as_ptr() as usize;
    let sender_len = encoded.len();

    let observed_base_ptr = Arc::new(AtomicUsize::new(0));
    let observed_payload_ptr = Arc::new(AtomicUsize::new(0));
    let observed_count = Arc::new(AtomicUsize::new(0));
    let expected_payload = Arc::new(packet.payload.clone());

    {
        let observed_base_ptr = Arc::clone(&observed_base_ptr);
        let observed_payload_ptr = Arc::clone(&observed_payload_ptr);
        let observed_count = Arc::clone(&observed_count);
        let expected_payload = Arc::clone(&expected_payload);

        sdk_ctx
            .on_observer_archived::<LargeBlobEvent, _, _>(
                event::ListenerOptions::default(),
                move |view: ArchivedView<LargeBlobPacket>| {
                    let observed_base_ptr = Arc::clone(&observed_base_ptr);
                    let observed_payload_ptr = Arc::clone(&observed_payload_ptr);
                    let observed_count = Arc::clone(&observed_count);
                    let expected_payload = Arc::clone(&expected_payload);
                    async move {
                        let base_ptr = view.backing().as_slice().as_ptr() as usize;
                        let payload_ptr = view.get().payload.as_ptr() as usize;
                        assert_eq!(view.get().id.to_native(), 42);
                        assert_eq!(view.get().label.as_str(), "blob-42");
                        assert_eq!(view.get().payload.len(), ONE_MIB);
                        assert_eq!(view.get().payload.as_slice(), expected_payload.as_slice());

                        observed_base_ptr.store(base_ptr, Ordering::SeqCst);
                        observed_payload_ptr.store(payload_ptr, Ordering::SeqCst);
                        observed_count.fetch_add(1, Ordering::SeqCst);
                        Ok(())
                    }
                },
            )
            .expect("register on_observer_archived");
    }

    // 1. Emit pre-encoded AlignedBytes16 directly -> verify exact pointer equality.
    sdk_ctx
        .emit_event_aligned::<LargeBlobEvent>(false, encoded)
        .await
        .expect("emit_event_aligned");

    assert_eq!(observed_count.load(Ordering::SeqCst), 1);
    let rx_base_ptr = observed_base_ptr.load(Ordering::SeqCst);
    let rx_payload_ptr = observed_payload_ptr.load(Ordering::SeqCst);
    assert_eq!(
        rx_base_ptr, sender_base_ptr,
        "on_observer_archived must receive the exact AlignedVec<16> base pointer with zero realignment copy"
    );
    assert!(
        rx_payload_ptr >= sender_base_ptr && rx_payload_ptr + ONE_MIB <= sender_base_ptr + sender_len,
        "archived 1 MiB payload pointer must lie inside the sender's AlignedVec<16> buffer"
    );

    // 2. Emit via codec-negotiated `emit_event_portable` (selects CODEC_BIT_RKYV
    //    automatically for `on_observer_archived` listeners).
    sdk_ctx
        .emit_event_portable::<LargeBlobEvent>(false, packet)
        .await
        .expect("emit_event_portable with CODEC_BIT_RKYV negotiation");

    assert_eq!(observed_count.load(Ordering::SeqCst), 2);
    assert_eq!(observed_base_ptr.load(Ordering::SeqCst) % 16, 0);
}

#[test]
fn cordis_ffi_transfer_aligned_bytes16_preserves_pointer_ownership_in_o1() {
    let packet = make_1mib_packet(101);
    let aligned = encode_rkyv_aligned(&packet).expect("encode_rkyv_aligned 1 MiB");
    let orig_ptr = aligned.as_slice().as_ptr() as usize;
    let orig_len = aligned.len();

    // Unique ownership O(1) transfer across CordisFfiTransfer.
    let abi = <AlignedBytes16 as CordisFfiTransfer>::into_abi(aligned);
    let restored = <AlignedBytes16 as CordisFfiTransfer>::from_abi(abi);
    assert!(restored.is_aligned_16());
    assert_eq!(restored.len(), orig_len);
    assert_eq!(
        restored.as_slice().as_ptr() as usize,
        orig_ptr,
        "CordisFfiTransfer for AlignedBytes16 must move pointer ownership in O(1) without copying"
    );

    // Shared (cloned Arc) O(1) transfer must STILL preserve the exact pointer.
    let keepalive = restored.clone();
    let abi2 = <AlignedBytes16 as CordisFfiTransfer>::into_abi(restored);
    let restored2 = <AlignedBytes16 as CordisFfiTransfer>::from_abi(abi2);
    assert_eq!(restored2.as_slice().as_ptr() as usize, orig_ptr);

    let view = ArchivedView::<LargeBlobPacket>::access(restored2).expect("ArchivedView::access");
    assert_eq!(view.backing().as_slice().as_ptr() as usize, orig_ptr);
    assert_eq!(view.get().id.to_native(), 101);
    assert_eq!(view.get().payload.as_slice(), packet.payload.as_slice());
    drop(keepalive);
}

#[test]
fn result_rkyv_encode_wire_keeps_16_byte_alignment_with_trailing_discriminant() {
    let ok_val: PluginResult<LargeBlobPacket> = Ok(make_1mib_packet(55));
    let enc_ok = ok_val
        .encode_wire(WireCodec::Rkyv)
        .expect("Result::Ok rkyv encode_wire");
    assert!(enc_ok.is_aligned_16());
    assert_eq!(enc_ok.as_slice().last(), Some(&0u8));
    let dec_ok =
        PluginResult::<LargeBlobPacket>::decode_wire(WireCodec::Rkyv, &enc_ok).expect("decode ok");
    assert_eq!(dec_ok.expect("Ok").id, 55);

    let err_val: PluginResult<LargeBlobPacket> =
        Err(PluginError::with_code("test/fail", "aligned err"));
    let enc_err = err_val
        .encode_wire(WireCodec::Rkyv)
        .expect("Result::Err rkyv encode_wire");
    assert!(enc_err.is_aligned_16());
    assert_eq!(enc_err.as_slice().last(), Some(&1u8));
    let dec_err = PluginResult::<LargeBlobPacket>::decode_wire(WireCodec::Rkyv, &enc_err)
        .expect("decode err");
    assert_eq!(
        dec_err.unwrap_err(),
        PluginError::with_code("test/fail", "aligned err")
    );
}
