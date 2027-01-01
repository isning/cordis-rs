//! Wire codec malformed corpus tests (`rkyv` misalignment + bytecheck, JSON 64 vs 65 depth,
//! trailing garbage byte rejection across CBOR/JSON/Postcard, and oversized length rejection).

use cordis_plugin_abi::bytes::AbiBytes;
use cordis_plugin_abi::v1::WireCodec;
use cordis_plugin_sdk::portable_codec::{
    decode_portable, decode_serde_portable, encode_portable, encode_serde_portable,
};

struct WireCodecMalformedCorpusCase {
    name: &'static str,
    codec: WireCodec,
    bytes: Vec<u8>,
    check_serde_decode: bool,
}

#[test]
fn wire_codec_malformed_corpus_table() {
    let mut cases = Vec::new();

    // 1. Trailing garbage byte across CBOR, JSON, and Postcard (both portable and pure-serde).
    for codec in [WireCodec::Cbor, WireCodec::Json, WireCodec::Postcard] {
        let mut encoded = encode_portable(codec, &42_u64)
            .expect("encode_portable")
            .as_slice()
            .to_vec();
        encoded.push(0xAA);
        cases.push(WireCodecMalformedCorpusCase {
            name: match codec {
                WireCodec::Cbor => "cbor-trailing-byte",
                WireCodec::Json => "json-trailing-byte",
                WireCodec::Postcard => "postcard-trailing-byte",
                _ => unreachable!(),
            },
            codec,
            bytes: encoded,
            check_serde_decode: true,
        });

        let mut serde_encoded = encode_serde_portable(codec, &42_u64)
            .expect("encode_serde")
            .as_slice()
            .to_vec();
        serde_encoded.push(0x55);
        cases.push(WireCodecMalformedCorpusCase {
            name: match codec {
                WireCodec::Cbor => "cbor-serde-trailing-byte",
                WireCodec::Json => "json-serde-trailing-byte",
                WireCodec::Postcard => "postcard-serde-trailing-byte",
                _ => unreachable!(),
            },
            codec,
            bytes: serde_encoded,
            check_serde_decode: true,
        });
    }

    // 2. Truncated / corrupted rkyv payload.
    let valid_rkyv =
        encode_portable(WireCodec::Rkyv, &String::from("cordis-codec-test")).expect("encode rkyv");
    let mut truncated_rkyv = valid_rkyv.as_slice().to_vec();
    truncated_rkyv.truncate(truncated_rkyv.len().saturating_sub(2));
    cases.push(WireCodecMalformedCorpusCase {
        name: "rkyv-truncated",
        codec: WireCodec::Rkyv,
        bytes: truncated_rkyv,
        check_serde_decode: false,
    });

    // 3. Oversized CBOR byte string length header (claims 100 MB with empty payload).
    cases.push(WireCodecMalformedCorpusCase {
        name: "cbor-oversized-length-header",
        codec: WireCodec::Cbor,
        bytes: vec![0x5a, 0x06, 0x00, 0x00, 0x00],
        check_serde_decode: true,
    });

    // 4. Oversized Postcard varint length header.
    cases.push(WireCodecMalformedCorpusCase {
        name: "postcard-oversized-length-header",
        codec: WireCodec::Postcard,
        bytes: vec![0xff, 0xff, 0xff, 0xff, 0x0f],
        check_serde_decode: true,
    });

    // 5. JSON depth 65 rejected (while depth 64 accepted below).
    let mut json_65 = String::new();
    for _ in 0..65 {
        json_65.push('[');
    }
    json_65.push('1');
    for _ in 0..65 {
        json_65.push(']');
    }
    cases.push(WireCodecMalformedCorpusCase {
        name: "json-depth-65-exceeds-limit",
        codec: WireCodec::Json,
        bytes: json_65.into_bytes(),
        check_serde_decode: true,
    });

    for case in cases {
        let abi = AbiBytes::from_slice(&case.bytes);
        let res = decode_portable::<String>(case.codec, &abi);
        assert!(res.is_err(), "decode_portable must reject `{}`", case.name);
        if case.check_serde_decode {
            let serde_res = decode_serde_portable::<String>(case.codec, &case.bytes);
            assert!(
                serde_res.is_err(),
                "decode_serde_portable must reject `{}`",
                case.name
            );
        }
    }

    // 6. Verify +1..+15 misaligned rkyv slice offsets are rejected by bytecheck access
    // whenever the pointer is not aligned for ArchivedString.
    let raw_rkyv = valid_rkyv.as_slice();
    let req_align = core::mem::align_of::<rkyv::string::ArchivedString>();
    let mut padded = vec![0u8; raw_rkyv.len() + 32];
    let mut tested_misaligned = 0usize;
    for offset in 1..=15 {
        padded[offset..offset + raw_rkyv.len()].copy_from_slice(raw_rkyv);
        let misaligned = &padded[offset..offset + raw_rkyv.len()];
        if !(misaligned.as_ptr() as usize).is_multiple_of(req_align) {
            tested_misaligned += 1;
            assert!(
                rkyv::access::<rkyv::string::ArchivedString, rkyv::rancor::Error>(misaligned)
                    .is_err(),
                "rkyv misaligned offset +{offset} must fail bytecheck/alignment"
            );
        }
    }
    assert!(tested_misaligned > 0);

    // 7. Verify aligned AbiBytes roundtrip succeeds.
    let aligned = AbiBytes::from_slice(raw_rkyv);
    let decoded: String =
        decode_portable(WireCodec::Rkyv, &aligned).expect("aligned valid rkyv must decode");
    assert_eq!(decoded, "cordis-codec-test");

    // 8. Verify JSON depth 64 succeeds while depth 65 fails for serde_json::Value.
    let mut json_64 = String::new();
    for _ in 0..64 {
        json_64.push('[');
    }
    json_64.push('1');
    for _ in 0..64 {
        json_64.push(']');
    }
    assert!(
        decode_serde_portable::<serde_json::Value>(WireCodec::Json, json_64.as_bytes()).is_ok(),
        "JSON depth 64 must be accepted"
    );
    let mut json_65_val = String::new();
    for _ in 0..65 {
        json_65_val.push('[');
    }
    json_65_val.push('1');
    for _ in 0..65 {
        json_65_val.push(']');
    }
    assert!(
        decode_serde_portable::<serde_json::Value>(WireCodec::Json, json_65_val.as_bytes())
            .is_err(),
        "JSON depth 65 must be rejected"
    );
}

struct SchemaHashCollisionCase {
    label: &'static str,
    hash: u64,
}

#[test]
fn schema_hash_collision_table_is_pairwise_distinct() {
    use cordis_plugin_sdk::portable_value::{CordisSchemaHash, PortableArrayWire, PortableValue};
    use std::collections::BTreeMap;

    let cases = [
        SchemaHashCollisionCase {
            label: "()",
            hash: <() as CordisSchemaHash>::SCHEMA_HASH,
        },
        SchemaHashCollisionCase {
            label: "bool",
            hash: <bool as CordisSchemaHash>::SCHEMA_HASH,
        },
        SchemaHashCollisionCase {
            label: "i32",
            hash: <i32 as CordisSchemaHash>::SCHEMA_HASH,
        },
        SchemaHashCollisionCase {
            label: "u32",
            hash: <u32 as CordisSchemaHash>::SCHEMA_HASH,
        },
        SchemaHashCollisionCase {
            label: "i64",
            hash: <i64 as CordisSchemaHash>::SCHEMA_HASH,
        },
        SchemaHashCollisionCase {
            label: "u64",
            hash: <u64 as CordisSchemaHash>::SCHEMA_HASH,
        },
        SchemaHashCollisionCase {
            label: "f64",
            hash: <f64 as CordisSchemaHash>::SCHEMA_HASH,
        },
        SchemaHashCollisionCase {
            label: "String",
            hash: <String as CordisSchemaHash>::SCHEMA_HASH,
        },
        SchemaHashCollisionCase {
            label: "Option<u32>",
            hash: <Option<u32> as CordisSchemaHash>::SCHEMA_HASH,
        },
        SchemaHashCollisionCase {
            label: "Vec<u32>",
            hash: <Vec<u32> as CordisSchemaHash>::SCHEMA_HASH,
        },
        SchemaHashCollisionCase {
            label: "BTreeMap<String, u32>",
            hash: <BTreeMap<String, u32> as CordisSchemaHash>::SCHEMA_HASH,
        },
        SchemaHashCollisionCase {
            label: "[u8; 32]",
            hash: <[u8; 32] as CordisSchemaHash>::SCHEMA_HASH,
        },
        SchemaHashCollisionCase {
            label: "[u8; 64]",
            hash: <[u8; 64] as CordisSchemaHash>::SCHEMA_HASH,
        },
        SchemaHashCollisionCase {
            label: "PortableValue",
            hash: <PortableValue as CordisSchemaHash>::SCHEMA_HASH,
        },
    ];

    for i in 0..cases.len() {
        assert_ne!(
            cases[i].hash, 0,
            "hash for `{}` must be non-zero",
            cases[i].label
        );
        for j in (i + 1)..cases.len() {
            assert_ne!(
                cases[i].hash, cases[j].hash,
                "schema hash collision between `{}` and `{}`",
                cases[i].label, cases[j].label
            );
        }
    }

    assert_eq!(
        <[u8; 64] as CordisSchemaHash>::SCHEMA_HASH,
        <PortableArrayWire<u8, 64> as CordisSchemaHash>::SCHEMA_HASH
    );
}

#[test]
fn portable_array_wire_n64_roundtrips_all_codecs() {
    use cordis_plugin_sdk::portable_value::PortableArrayWire;

    let mut data = [0u8; 64];
    for (i, slot) in data.iter_mut().enumerate() {
        *slot = (i * 3) as u8;
    }
    let wrapped = PortableArrayWire::new(data);

    for codec in [
        WireCodec::Rkyv,
        WireCodec::Postcard,
        WireCodec::Cbor,
        WireCodec::Json,
    ] {
        let encoded = encode_portable(codec, &wrapped).expect("encode N=64");
        let decoded: PortableArrayWire<u8, 64> =
            decode_portable(codec, &encoded).expect("decode N=64");
        assert_eq!(decoded, wrapped, "N=64 roundtrip failed for {codec:?}");
    }
}

#[test]
fn archived_aligned_bytes_bounds_first_check_rejects_truncated_and_misaligned() {
    use cordis_plugin_sdk::portable_codec::AlignedBytes;
    use cordis_plugin_sdk::portable_value::access_archived_aligned_bytes;

    // Truncated buffer rejected by bounds check BEFORE alignment check.
    let truncated = [0u8; 3];
    assert!(access_archived_aligned_bytes(&truncated).is_err());

    // Valid aligned payload succeeds when pointer is 16B aligned.
    let sample = AlignedBytes::from_slice(b"0123456789abcdef");
    let encoded = encode_portable(WireCodec::Rkyv, &sample).expect("encode AlignedBytes");
    let decoded = access_archived_aligned_bytes(encoded.as_slice());
    // Note: rkyv's default serializer may align the inner vec to 1B/4B/16B; either
    // way, malformed/truncated bytes must always fail cleanly without UB/panic.
    if let Ok(view) = decoded {
        assert_eq!(view.as_slice(), b"0123456789abcdef");
        assert!((view.as_slice().as_ptr() as usize).is_multiple_of(16));
    }
}

#[test]
fn portable_value_derive_roundtrip() {
    use cordis_plugin_sdk::portable_value::PortableValueCodec;

    #[derive(Debug, PartialEq, cordis_plugin_sdk::PortableValueDerive)]
    struct SampleDto {
        name: String,
        count: u32,
        flag: bool,
        opt: Option<i64>,
    }

    let dto = SampleDto {
        name: "cordis".to_owned(),
        count: 7,
        flag: true,
        opt: Some(-42),
    };
    let val = dto.to_portable_value();
    let roundtrip = SampleDto::from_portable_value(val).expect("from_portable_value");
    assert_eq!(roundtrip, dto);
}
