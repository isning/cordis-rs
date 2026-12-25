//! Forward invariant tests for portable wire codecs, depth limits,
//! aligned byte buffers, and `#[cordis_data]` serde attributes.
#![allow(missing_docs, dead_code)]

use cordis_plugin_sdk::prelude::*;
use cordis_plugin_sdk::{
    AbiBytes, AbiStatusCode, AlignedBytes, PluginResult, WireCodec, decode_portable,
    encode_portable,
};

#[cordis_data]
#[derive(PartialEq, Eq)]
struct BigArrayFrame {
    digest: [u8; 64],
    raw: AlignedBytes,
}

#[test]
fn cordis_data_big_array_and_aligned_bytes_roundtrip_all_codecs() {
    let mut digest = [0u8; 64];
    for (i, b) in digest.iter_mut().enumerate() {
        *b = (i as u8).wrapping_mul(3).wrapping_add(1);
    }
    let frame = BigArrayFrame {
        digest,
        raw: AlignedBytes::from_slice(&[0xDE, 0xAD, 0xBE, 0xEF, 0x42]),
    };

    for codec in [
        WireCodec::Json,
        WireCodec::Cbor,
        WireCodec::Postcard,
        WireCodec::Rkyv,
    ] {
        let encoded = encode_portable(codec, &frame).expect("encode");
        assert_eq!(
            encoded.as_slice().as_ptr() as usize % cordis_plugin_sdk::ABI_BYTES_ALIGN,
            0
        );
        let decoded: BigArrayFrame = decode_portable(codec, &encoded).expect("decode");
        assert_eq!(decoded, frame);
        let raw_bytes: &[u8] = &decoded.raw;
        assert_eq!(
            raw_bytes.as_ptr() as usize % cordis_plugin_sdk::ABI_BYTES_ALIGN,
            0
        );
    }
}

#[cordis_data]
struct SimplePayload {
    x: i64,
}

#[test]
fn decode_portable_rejects_excessive_json_nesting_depth() {
    let mut deep = String::new();
    for _ in 0..80 {
        deep.push('[');
    }
    deep.push('1');
    for _ in 0..80 {
        deep.push(']');
    }
    let bytes = AbiBytes::from_slice(deep.as_bytes());
    let err = decode_portable::<SimplePayload>(WireCodec::Json, &bytes)
        .expect_err("must reject deep JSON");
    assert_eq!(err.status_code(), AbiStatusCode::InvalidArg);
}

#[test]
fn aligned_bytes_cbor_rejects_forged_huge_array_length_without_oom() {
    // 5-byte CBOR array header declaring 0xFFFF_FFFF elements (4 GiB)
    let forged = AbiBytes::from_slice(&[0x9A, 0xFF, 0xFF, 0xFF, 0xFF]);
    let err = decode_portable::<AlignedBytes>(WireCodec::Cbor, &forged)
        .expect_err("forged CBOR length must error cleanly without OOM");
    assert_eq!(err.status_code(), AbiStatusCode::InvalidArg);
}

#[test]
fn postcard_depth_limited_deserializer_preserves_binary_human_readable_flag() {
    let addr = std::net::IpAddr::V4(std::net::Ipv4Addr::new(10, 0, 42, 7));
    let bytes = encode_portable(WireCodec::Postcard, &addr).expect("encode IpAddr postcard");
    let decoded: std::net::IpAddr =
        decode_portable(WireCodec::Postcard, &bytes).expect("decode IpAddr postcard");
    assert_eq!(decoded, addr);
}

#[cordis_service(name = "acme.hygiene_mask", portable)]
#[allow(dead_code)]
trait MaskNamedSvc {
    async fn codec_mask(&self) -> PluginResult<u32>;
}

#[test]
fn cordis_data_respects_nested_serde_attrs_before_custom_with_and_service_method_named_codec_mask() {
    mod custom_arr {
        use serde::{Deserialize, Deserializer, Serialize, Serializer};
        pub fn serialize<S: Serializer>(v: &[u8; 64], s: S) -> Result<S::Ok, S::Error> {
            v.as_slice().serialize(s)
        }
        pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<[u8; 64], D::Error> {
            let v = Vec::<u8>::deserialize(d)?;
            v.try_into()
                .map_err(|_| serde::de::Error::custom("expected 64 bytes"))
        }
    }

    #[cordis_data]
    #[derive(PartialEq, Eq)]
    struct NestedAttrArr {
        #[serde(rename(serialize = "buf", deserialize = "buf"), with = "custom_arr")]
        data: [u8; 64],
    }

    let sample = NestedAttrArr { data: [7u8; 64] };
    let enc = encode_portable(WireCodec::Json, &sample).expect("encode");
    let dec: NestedAttrArr = decode_portable(WireCodec::Json, &enc).expect("decode");
    assert_eq!(dec, sample);
}
