use cordis_package::Sha256Digest;

pub(super) fn digest() -> Sha256Digest {
    Sha256Digest::of(
        &[
            b"world.wit\0".as_slice(),
            include_bytes!("../../wit/world.wit"),
            b"\0event-registration.wit\0",
            include_bytes!("../../wit/event-registration.wit"),
        ]
        .concat(),
    )
}
