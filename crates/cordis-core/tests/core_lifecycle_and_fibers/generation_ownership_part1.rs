use super::*;

cordis_test! {
    async fn cross_fiber_use_does_not_transfer_owner_restart_replaces_and_spawn_is_not_parenthood() {
        let root = Context::new();
        let (owner, owner_ctx) = scoped_context(&root).await;
        let (user, user_ctx) = scoped_context(&root).await;

        let effect_cleaned = Arc::new(AtomicUsize::new(0));
        let event_hits = Arc::new(AtomicUsize::new(0));
        let exporter = Arc::new(CountingExporter::default());
        let owner_task_started = Arc::new(tokio::sync::Notify::new());
        let owner_task_finished = Arc::new(AtomicUsize::new(0));
        let cross_use_done = Arc::new(tokio::sync::Notify::new());

        // The code below executes as a task owned by `user`, but every retained
        // registration is made through `owner_ctx`. Execution attribution must not
        // rewrite the cleanup owner selected by that Context.
        user_ctx
            .run({
                let owner_ctx = owner_ctx.clone();
                let effect_cleaned = effect_cleaned.clone();
                let event_hits = event_hits.clone();
                let exporter = exporter.clone();
                let owner_task_started = owner_task_started.clone();
                let owner_task_finished = owner_task_finished.clone();
                let cross_use_done = cross_use_done.clone();
                async move {
                    owner_ctx
                        .effect_sync(move || {
                            effect_cleaned.fetch_add(1, Ordering::SeqCst);
                        })
                        .unwrap();
                    let _publication = owner_ctx.provide(Arc::new(CrossService)).unwrap();
                    owner_ctx
                        .on::<OwnershipEvent, _>(observer_sync(move |_, _| {
                            event_hits.fetch_add(1, Ordering::SeqCst);
                            Ok::<(), Infallible>(())
                        }))
                        .unwrap();
                    owner_ctx.add_exporter(exporter).unwrap();

                    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
                    let release_tx = Arc::new(Mutex::new(Some(release_tx)));
                    owner_ctx
                        .run({
                            let owner_task_started = owner_task_started.clone();
                            let owner_task_finished = owner_task_finished.clone();
                            async move {
                                owner_task_started.notify_one();
                                let _ = release_rx.await;
                                owner_task_finished.fetch_add(1, Ordering::SeqCst);
                            }
                        })
                        .unwrap();
                    owner_ctx
                        .effect_sync(move || {
                            if let Some(tx) = release_tx.lock().take() {
                                let _ = tx.send(());
                            }
                        })
                        .unwrap();
                    cross_use_done.notify_one();
                }
            })
            .unwrap();

        cross_use_done.notified().await;
        owner_task_started.notified().await;
        user.dispose().await.unwrap();

        assert_eq!(effect_cleaned.load(Ordering::SeqCst), 0);
        assert_eq!(owner_task_finished.load(Ordering::SeqCst), 0);
        assert!(root.try_service::<CrossService>().is_ok());
        root.emit::<OwnershipEvent>(Routing::Unscoped, ())
            .await
            .unwrap();
        assert_eq!(event_hits.load(Ordering::SeqCst), 1);
        root.logger().info("resource used after using Fiber closed");
        let exporter_before_restart = exporter.hits();
        assert!(exporter_before_restart > 0);

        owner.restart().await.unwrap();
        assert_eq!(effect_cleaned.load(Ordering::SeqCst), 1);
        assert_eq!(owner_task_finished.load(Ordering::SeqCst), 1);
        assert!(matches!(
            root.try_service::<CrossService>(),
            Err(ServiceLookupError::Unavailable { .. })
        ));
        root.emit::<OwnershipEvent>(Routing::Unscoped, ())
            .await
            .unwrap();
        assert_eq!(event_hits.load(Ordering::SeqCst), 1);
        root.logger()
            .info("old generation exporter is gone after restart");
        assert_eq!(exporter.hits(), exporter_before_restart);

        // The replacement generation is open and can own fresh resources.
        let replacement_effect = Arc::new(AtomicUsize::new(0));
        owner_ctx
            .effect_sync({
                let replacement_effect = replacement_effect.clone();
                move || {
                    replacement_effect.fetch_add(1, Ordering::SeqCst);
                }
            })
            .unwrap();

        // A child spawned from the owner Context is resident independently. Parent
        // disposal is not a cleanup edge and must not touch the child's generation.
        let child_cleaned = Arc::new(AtomicUsize::new(0));
        let child = owner_ctx
            .spawn(prepared(ChildOwnsResource {
                cleaned: child_cleaned.clone(),
            }))
            .await
            .unwrap();
        assert!(root.try_service::<ChildService>().is_ok());

        owner.dispose().await.unwrap();
        assert_eq!(replacement_effect.load(Ordering::SeqCst), 1);
        assert_eq!(child_cleaned.load(Ordering::SeqCst), 0);
        assert!(
            root.try_service::<ChildService>().is_ok(),
            "ordinary spawn creates no parent cleanup ownership"
        );

        child.dispose().await.unwrap();
        assert_eq!(child_cleaned.load(Ordering::SeqCst), 1);
        assert!(matches!(
            root.try_service::<ChildService>(),
            Err(ServiceLookupError::Unavailable { .. })
        ));
    }
}
