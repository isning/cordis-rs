//! Layer-3 conformance suite: 4-codec (`Rkyv`, `Cbor`, `Json`, `Postcard`)
//! roundtrip + trailing-byte rejection, in-place `set()` `ServiceOccurrenceId`
//! stability, and 16-byte `HostOwnedAbiBytes` zero-copy pointer identity.

use super::conformance_driver::{FullCodecConformance, ZeroCopyAlignmentConformance};

pub async fn run_full_codecs_suite<D: FullCodecConformance>(driver: &D) {
    driver
        .verify_four_codec_roundtrip_and_trailing_bytes_rejection()
        .await;
    driver
        .verify_in_place_publication_set_preserves_occurrence_id()
        .await;
}

pub async fn run_zero_copy_alignment_suite<D: ZeroCopyAlignmentConformance>(driver: &D) {
    driver
        .verify_host_owned_abi_bytes_16b_alignment_and_pointer_identity()
        .await;
}
