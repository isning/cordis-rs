use super::*;
use crate::test_harness as harness;
use cordis_core::service::{
    PortableContract, PortableServiceError, PortableValueNode, ServiceName, ValuePacket,
};
use cordis_core::{Context, Plugin, PreparedPlugin};
use cordis_foreign::{
    NativePortableCodecError, NativePortableContextExt, NativePortableService,
    NativePortableServiceRef,
};
use std::convert::Infallible;

fn codec_error(code: &str, message: &str) -> NativePortableCodecError {
    NativePortableCodecError {
        code: code.into(),
        message: message.into(),
    }
}

include!("../../fixtures/portable/generated_echo.rs");

struct Consumer {
    reference: Arc<Mutex<Option<NativePortableServiceRef<GeneratedEcho>>>>,
}

impl Plugin for Consumer {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = PortableServiceError;

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    async fn apply(&self, context: Context, (): &()) -> Result<(), PortableServiceError> {
        *self.reference.lock() = Some(context.try_native::<GeneratedEcho>()?);
        Ok(())
    }
}

#[cfg(feature = "test-support")]
crate::test_harness::cordis_test! {
    async fn cancelled_provider_never_enters_guest() {
        let executor = Arc::new(V8ActorExecutor::start().unwrap());
        let root = Context::new();
        let plugin = cordis_foreign::ForeignPlugin::new(
            "fixture/portable-v8-provider-pre-cancel",
            Arc::clone(&executor),
        );
        let (config, checkpoint) = V8GuestConfig::portable_service_provider_checkpoint(
            executor.client.domain.clone(),
            "pending-provider",
        );
        let definition = Plugin::prepare(&plugin, config).unwrap();
        let provider = root
            .spawn(PreparedPlugin::from_input(plugin, definition))
            .await
            .unwrap();
        let instance = executor.client.next_instance.load(Ordering::Relaxed);
        let (invocation, completion) = executor.client.portable_invocations.begin();
        completion.cancelled.send_replace(true);
        executor
            .client
            .commands
            .send(ActorCommand::InvokePortable {
                invocation,
                instance,
                provider: 1,
                request: GeneratedEcho::encode_request(GeneratedEchoRequest {
                    text: "must not enter".into(),
                    suffix: vec![],
                })
                .unwrap(),
            })
            .unwrap();

        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            crate::v8_host::V8PortableInvocation { completion },
        )
        .await
        .unwrap();
        assert_eq!(result.unwrap_err().code, "portable/js-provider-cancelled");
        assert!(
            !checkpoint.inner.state.lock().entered,
            "cancelled invocation entered JS"
        );
        assert_eq!(executor.snapshot().live_portable_invocations(), 0);
        provider.dispose().await.unwrap();
        executor.shutdown().await.unwrap();
    }
}

crate::test_harness::cordis_test! {
    async fn actor_panic_completes_a_real_core_portable_invocation() {
        let executor = Arc::new(V8ActorExecutor::start().unwrap());
        let root = Context::new();
        let plugin = cordis_foreign::ForeignPlugin::new(
            "fixture/portable-v8-provider-crash",
            Arc::clone(&executor),
        );
        let definition = Plugin::prepare(
            &plugin,
            V8GuestConfig::portable_service_provider(executor.client.domain.clone(), "crash"),
        )
        .unwrap();
        let provider = root
            .spawn(PreparedPlugin::from_input(plugin, definition))
            .await
            .unwrap();
        assert_eq!(executor.snapshot().live_portable_providers(), 1);

        let retained = Arc::new(Mutex::new(None));
        let consumer = root
            .spawn(PreparedPlugin::from_input(
                Consumer {
                    reference: Arc::clone(&retained),
                },
                (),
            ))
            .await
            .unwrap();
        let reference = retained.lock().take().unwrap();
        let barrier = V8ActorBarrier::new();

        executor
            .client
            .commands
            .send(ActorCommand::CrashForTest {
                barrier: barrier.clone(),
            })
            .unwrap();
        barrier.wait_entered().await;
        let invocation = tokio::spawn(async move {
            reference
                .invoke(GeneratedEchoRequest {
                    text: "crash".into(),
                    suffix: vec![],
                })
                .await
        });
        let admitted = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while executor.snapshot().live_portable_invocations() == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await;
        barrier.release();
        admitted.expect("Core must admit the invocation before the actor crashes");
        let result = invocation.await.unwrap();
        assert_eq!(
            result,
            Err(cordis_foreign::NativePortableCallError::Core(
                PortableServiceError::Provider(PortableServiceFailure {
                    code: "portable/js-actor-crash".into(),
                    message: "V8 provider actor crashed".into(),
                    receipt: None,
                    status: None,
                })
            ))
        );

        provider.dispose().await.unwrap();
        consumer.dispose().await.unwrap();
        assert!(root.runtime_snapshot().services().is_empty());
        let terminal = executor.snapshot();
        assert_eq!(terminal.terminal(), V8ActorTerminal::Crashed);
        assert_eq!(terminal.live_portable_invocations(), 0);
        assert_eq!(terminal.live_portable_providers(), 0);
        assert_eq!(terminal.live_instances(), 0);
        assert_eq!(terminal.live_isolate_handles(), 0);
        assert_eq!(terminal.unjoined_actor_threads(), 0);
    }
}
