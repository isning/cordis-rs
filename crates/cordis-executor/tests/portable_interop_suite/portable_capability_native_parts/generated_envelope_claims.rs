use std::sync::Arc;

use cordis_core::{Context, Plugin, PreparedPlugin};
use cordis_executor::{
    ForeignPlugin, NativePortableCapabilityContextExt, NativePortableCapabilityError,
};

use super::{Captures, Counter, Executor, packet};
use crate::harness::{self, cordis_test};

cordis_test! {
    async fn generated_envelope_carries_multiple_move_only_claims_outside_the_value_graph() {
        let root = Context::new();
        let captures = Arc::new(Captures::default());
        let plugin = ForeignPlugin::new("provider", Arc::new(Executor(captures.clone())));
        let input = Plugin::prepare(&plugin, ()).unwrap();
        let provider = root
            .spawn(PreparedPlugin::from_input(plugin, input))
            .await
            .unwrap();
        let context = captures.0.lock()[0].clone();
        let first = context
            .issue_native_capability::<Counter, _, _>(|value| async move { Ok(value) })
            .unwrap();
        let second = context
            .issue_native_capability::<Counter, _, _>(|value| async move { Ok(value) })
            .unwrap();
        let first_id = first.occurrence();
        let second_id = second.occurrence();
        let envelope = first
            .into_envelope(packet(7))
            .unwrap()
            .attach(second)
            .unwrap();
        let (value, claims) = envelope.take_all(2).unwrap();
        assert_eq!(value, packet(7));
        assert_eq!(claims.len(), 2);
        assert_eq!(claims[0].occurrence(), first_id);
        assert_eq!(claims[1].occurrence(), second_id);
        for claim in claims {
            claim.release().await.unwrap();
        }
        assert_eq!(
            context.portable_capability_snapshot().unwrap(),
            Default::default()
        );
        provider.dispose().await.unwrap();
    }

    async fn generated_envelope_count_failure_returns_every_claim_for_exact_release() {
        let root = Context::new();
        let captures = Arc::new(Captures::default());
        let plugin = ForeignPlugin::new("provider", Arc::new(Executor(captures.clone())));
        let input = Plugin::prepare(&plugin, ()).unwrap();
        let provider = root
            .spawn(PreparedPlugin::from_input(plugin, input))
            .await
            .unwrap();
        let context = captures.0.lock()[0].clone();
        let first = context
            .issue_native_capability::<Counter, _, _>(|value| async move { Ok(value) })
            .unwrap();
        let second = context
            .issue_native_capability::<Counter, _, _>(|value| async move { Ok(value) })
            .unwrap();
        let ids = [first.occurrence(), second.occurrence()];
        let envelope = first
            .into_envelope(packet(8))
            .unwrap()
            .attach(second)
            .unwrap();
        let failure = match envelope.take_all(1) {
            Ok(_) => panic!("generated count mismatch must be refused"),
            Err(failure) => failure,
        };
        assert!(matches!(
            failure.error(),
            NativePortableCapabilityError::Core(
                cordis_core::__internal::PortableCapabilityError::MissingOwnedClaim
            )
        ));
        let (_, envelope) = failure.into_parts();
        let (value, claims) = envelope.take_all(2).unwrap();
        assert_eq!(value, packet(8));
        assert_eq!(
            claims
                .iter()
                .map(|claim| claim.occurrence())
                .collect::<Vec<_>>(),
            ids
        );
        for claim in claims {
            claim.release().await.unwrap();
        }
        assert_eq!(
            context.portable_capability_snapshot().unwrap(),
            Default::default()
        );
        provider.dispose().await.unwrap();
    }
}
