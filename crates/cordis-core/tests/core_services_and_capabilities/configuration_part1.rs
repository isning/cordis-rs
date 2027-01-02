use super::*;

cordis_test! {
    async fn era_swap_moves_behavior_onto_the_consumed_candidate() {
        let ctx = Context::new();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let old = ctx
            .spawn(PreparedPlugin::from_input(
                ConfigRecorder { seen: seen.clone() },
                "v1".to_owned(),
            ))
            .await
            .unwrap();
        old.ready().await.unwrap();

        let successor = old
            .era_swap(cordis_core::PreparedChange::from_input::<ConfigRecorder>(
                "v2".to_owned(),
            ))
            .await
            .unwrap();

        assert_eq!(successor.state(), FiberState::Active);
        assert_eq!(
            *seen.lock(),
            ["v1".to_owned(), "v2".to_owned()],
            "the successor applies the consumed candidate, not the old era's value"
        );
    }
}

cordis_test! {
    async fn era_swap_refuses_a_foreign_contract_candidate_before_any_effect() {
        let ctx = Context::new();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let old = ctx
            .spawn(PreparedPlugin::from_input(
                ConfigRecorder { seen: seen.clone() },
                "v1".to_owned(),
            ))
            .await
            .unwrap();
        old.ready().await.unwrap();

        let error = old
            .era_swap(cordis_core::PreparedChange::from_input::<ForeignPlugin>(()))
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            cordis_core::lifecycle::EraSwapError::PluginContractMismatch
        ));
        assert_eq!(
            old.state(),
            FiberState::Active,
            "a precommit refusal leaves the old era intact"
        );
        assert_eq!(*seen.lock(), ["v1".to_owned()]);
    }
}

#[test]
fn declaration_panics_unwind_before_lifecycle_admission() {
    struct Panics;
    impl Plugin for Panics {
        type Config = ();
        type Input = ();
        type PrepareError = Infallible;
        type ApplyError = Infallible;

        fn name(&self) -> std::borrow::Cow<'_, str> {
            panic!("name panic")
        }

        fn prepare(&self, _config: ()) -> Result<(), Infallible> {
            Ok(())
        }

        fn apply(
            &self,
            _ctx: Context,
            _prepared: &(),
        ) -> impl Future<Output = Result<(), Infallible>> + Send {
            std::future::ready(Ok(()))
        }
    }

    let ctx = Context::new();
    assert!(std::panic::catch_unwind(|| PreparedPlugin::from_input(Panics, ())).is_err());
    assert_eq!(ordinary_fiber_count(&ctx), 0);

    struct InjectPanics;
    impl Plugin for InjectPanics {
        type Config = ();
        type Input = ();
        type PrepareError = Infallible;
        type ApplyError = Infallible;

        fn name(&self) -> std::borrow::Cow<'_, str> {
            "inject-panics".into()
        }

        fn inject(&self) -> InjectSpec {
            panic!("inject panic")
        }

        fn prepare(&self, _config: ()) -> Result<(), Infallible> {
            Ok(())
        }

        fn apply(
            &self,
            _ctx: Context,
            _prepared: &(),
        ) -> impl Future<Output = Result<(), Infallible>> + Send {
            std::future::ready(Ok(()))
        }
    }

    assert!(std::panic::catch_unwind(|| PreparedPlugin::from_input(InjectPanics, ())).is_err());
    assert_eq!(ordinary_fiber_count(&ctx), 0);
}

cordis_test! {
    async fn root_config_is_publicly_reexported_and_usable() {
        struct NoopRootPlugin;

        impl Plugin for NoopRootPlugin {
            type Config = ();
            type Input = ();
            type PrepareError = Infallible;
            type ApplyError = Infallible;

            fn prepare(&self, _config: Self::Config) -> Result<Self::Input, Self::PrepareError> {
                Ok(())
            }

            async fn apply(&self, _ctx: Context, _input: &Self::Input) -> Result<(), Self::ApplyError> {
                Ok(())
            }
        }

        let handle = tokio::runtime::Handle::current();
        let root = Context::with_config(cordis_core::RootConfig::default().with_runtime(handle));
        let fiber = root
            .spawn(PreparedPlugin::from_input(NoopRootPlugin, ()))
            .await
            .expect("spawn fiber under custom RootConfig");
        assert_eq!(fiber.state(), FiberState::Active);
    }
}
