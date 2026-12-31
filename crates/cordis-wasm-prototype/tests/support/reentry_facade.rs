use cordis_core::Context;
use cordis_core::service::{PortableContract, PortableValueNode, ServiceName, ValuePacket};
use cordis_executor::{NativePortableCodecError, NativePortableContextExt, NativePortableService};

fn codec_error(code: &str, message: &str) -> NativePortableCodecError {
    NativePortableCodecError {
        code: code.into(),
        message: message.into(),
    }
}

include!("../../../cordis-js-exact-prototype/fixtures/portable/generated_echo.rs");

pub(crate) async fn assert_echo(root: &Context) {
    let reference = root.try_native::<GeneratedEcho>().unwrap();
    assert_eq!(
        reference
            .invoke(GeneratedEchoRequest {
                text: "combined".into(),
                suffix: vec![1, 2, 3],
            })
            .await
            .unwrap(),
        GeneratedEchoResponse {
            text: "combined:local-1".into(),
            bytes: vec![3, 2, 1]
        },
    );
    let _ = GeneratedEcho::service_name();
}
