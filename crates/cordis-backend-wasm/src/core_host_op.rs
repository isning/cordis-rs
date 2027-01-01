//! Core-Wasm host-op dispatch helper extracted to keep `cordis-backend-wasm` free of native dependencies.

use std::sync::Arc;

use cordis_core::event::{OpaqueWirePayload, Routing, WireBytes};
use cordis_core::service::ServiceName;
use cordis_foreign::dual_lane::{
    CodecId, CodecSet, MAX_EVENT_PAYLOAD_BYTES, bind_codec_service, decode_cbor_bounded,
    default_portable_contract,
};
use cordis_foreign::error_map::{
    map_codec_service_error, map_foreign_wire_dispatch_error,
};
use cordis_foreign::foreign::ForeignContext;
use cordis_permissions::validate_identifier_256;
use cordis_plugin_abi::c_abi_v1::{
    OP_CALL_SERVICE, OP_EMIT_EVENT, OP_LOG, OP_PROVIDE_SERVICE, STATUS_CODEC_UNSUPPORTED,
    STATUS_INTERNAL, STATUS_INVALID_ARG,
    STATUS_QUOTA_EXCEEDED, STATUS_UNAVAILABLE,
};
use serde::Deserialize;

fn decode_json_bounded<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Result<T, serde_json::Error> {
    serde_json::from_slice(bytes)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CallServiceReq {
    service: String,
    #[serde(default = "default_c_abi_method")]
    method: String,
    #[serde(default)]
    payload: serde_json::Value,
    #[serde(default)]
    codecs: Option<Vec<String>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EmitEventReq {
    event: String,
    #[serde(default)]
    payload: serde_json::Value,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProvideServiceReq {
    service: String,
    #[serde(default)]
    codecs: Option<Vec<String>>,
}



fn default_c_abi_method() -> String {
    "call".to_owned()
}



/// Parse codec names from a `c_abi_v1` JSON descriptor, failing closed on any
/// unknown codec name or non-polyglot (`rkyv` / `postcard`) codec.
pub(crate) fn parse_c_abi_codec_set(names: Option<&[String]>) -> Result<CodecSet, u32> {
    let Some(list) = names else {
        return Ok(CodecSet::polyglot_default());
    };
    if list.is_empty() {
        return Ok(CodecSet::polyglot_default());
    }
    let mut codecs = Vec::with_capacity(list.len());
    for item in list {
        let codec = CodecId::parse(item.as_str()).ok_or(STATUS_CODEC_UNSUPPORTED)?;
        if matches!(codec, CodecId::Rkyv | CodecId::Postcard) {
            return Err(STATUS_CODEC_UNSUPPORTED);
        }
        codecs.push(codec);
    }
    Ok(CodecSet::new(codecs))
}

/// Convert a JSON value to the negotiated [`CodecId`] (`Cbor` or `Json`).
pub(crate) fn encode_json_value_for_codec(
    value: &serde_json::Value,
    codec: CodecId,
) -> Result<Vec<u8>, u32> {
    match codec {
        CodecId::Json => serde_json::to_vec(value).map_err(|_| STATUS_INVALID_ARG),
        CodecId::Cbor => {
            let mut out = Vec::new();
            ciborium::into_writer(value, &mut out).map_err(|_| STATUS_INVALID_ARG)?;
            Ok(out)
        }
        CodecId::Rkyv | CodecId::Postcard | _ => Err(STATUS_CODEC_UNSUPPORTED),
    }
}

/// Decode response bytes in `codec` (`Cbor` or `Json`) into a depth-bounded
/// JSON value for uniform consumption by C and Core Wasm guests.
pub(crate) fn decode_codec_bytes_to_json(
    codec: CodecId,
    bytes: &[u8],
) -> Result<serde_json::Value, u32> {
    match codec {
        CodecId::Json => decode_json_bounded(bytes).map_err(|_| STATUS_INTERNAL),
        CodecId::Cbor => decode_cbor_bounded(bytes).map_err(|_| STATUS_INTERNAL),
        CodecId::Rkyv | CodecId::Postcard | _ => Err(STATUS_CODEC_UNSUPPORTED),
    }
}

/// Shared host-side `c_abi_v1` operation dispatcher used by both native C
/// `.so` plugins and Core Wasm modules.
pub(crate) async fn dispatch_c_abi_host_op_async<A, F>(
    context: &ForeignContext,
    op: u32,
    req_bytes: &[u8],
    authorize: A,
    register_service: F,
) -> Result<Vec<u8>, u32>
where
    A: FnOnce(&str, &str) -> Result<(), u32>,
    F: FnOnce(&str, CodecSet) -> Result<(), u32>,
{
    match op {
        OP_PROVIDE_SERVICE => {
            let req: ProvideServiceReq =
                decode_json_bounded(req_bytes).map_err(|_| STATUS_INVALID_ARG)?;
            validate_identifier_256(&req.service).map_err(|_| STATUS_INVALID_ARG)?;
            authorize("service:provide", &req.service)?;
            let codecs = parse_c_abi_codec_set(req.codecs.as_deref())?;
            register_service(&req.service, codecs)?;
            Ok(br#"{"ok":true}"#.to_vec())
        }
        OP_CALL_SERVICE => {
            let req: CallServiceReq =
                decode_json_bounded(req_bytes).map_err(|_| STATUS_INVALID_ARG)?;
            validate_identifier_256(&req.service).map_err(|_| STATUS_INVALID_ARG)?;
            validate_identifier_256(&req.method).map_err(|_| STATUS_INVALID_ARG)?;
            authorize("service:call", &req.service)?;
            let preferred = parse_c_abi_codec_set(req.codecs.as_deref())?;
            let contract =
                default_portable_contract(&req.service).map_err(|_| STATUS_INVALID_ARG)?;
            let svc_name = ServiceName::new(req.service);
            let bound = bind_codec_service(context, &svc_name, &contract, &preferred)
                .map_err(|err| map_codec_service_error(&err).status as u32)?;
            let codec = bound.codec();
            let wire_payload = encode_json_value_for_codec(&req.payload, codec)?;
            let reply_bytes = bound
                .call(&req.method, wire_payload)
                .await
                .map_err(|err| map_codec_service_error(&err).status as u32)?;
            let decoded = decode_codec_bytes_to_json(codec, &reply_bytes)?;
            let envelope = serde_json::json!({
                "codec": codec.as_str(),
                "payload": decoded,
            });
            serde_json::to_vec(&envelope).map_err(|_| STATUS_INTERNAL)
        }
        OP_EMIT_EVENT => {
            let req: EmitEventReq =
                decode_json_bounded(req_bytes).map_err(|_| STATUS_INVALID_ARG)?;
            validate_identifier_256(&req.event).map_err(|_| STATUS_INVALID_ARG)?;
            authorize("event:emit", &req.event)?;
            let payload_bytes = serde_json::to_vec(&req.payload).map_err(|_| STATUS_INVALID_ARG)?;
            if payload_bytes.len() > MAX_EVENT_PAYLOAD_BYTES {
                return Err(STATUS_QUOTA_EXCEEDED);
            }
            let scope = context.scope().map_err(|_| STATUS_UNAVAILABLE)?;
            let wire_payload = OpaqueWirePayload {
                codec: cordis_core::event::WireCodecId::from(CodecId::Json),
                bytes: WireBytes::Owned(Arc::new(payload_bytes)),
                origin_tag: None,
            };
            context
                .emit_wire(req.event, Routing::Scoped(scope), wire_payload)
                .await
                .map_err(|err| map_foreign_wire_dispatch_error(&err).status as u32)?;
            Ok(br#"{"ok":true}"#.to_vec())
        }
        OP_LOG => {
            let msg = std::str::from_utf8(req_bytes).map_err(|_| STATUS_INVALID_ARG)?;
            context.logger().info(msg);
            Ok(Vec::new())
        }
        // Valid ABI opcodes not exposed over the thin-waist C/Core-Wasm boundary.
        4 | 6..=11 => Err(STATUS_UNAVAILABLE),
        _ => Err(STATUS_INVALID_ARG),
    }
}
