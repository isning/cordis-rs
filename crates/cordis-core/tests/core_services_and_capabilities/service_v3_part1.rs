use super::*;

cordis_test! {
    async fn exact_publication_set_preserves_target_remove_commits_drift_and_drop_is_inert() {
        let root = Context::new();
        let publication = root.provide(Arc::new(Counter(1))).unwrap();
        let applied = Arc::new(AtomicU32::new(0));
        let dependent = root
            .spawn(prepared(WantsCounter {
                applied: applied.clone(),
            }))
            .await
            .unwrap();
        assert_eq!(dependent.ready().await.unwrap(), FiberState::Active);
        assert_eq!(applied.load(Ordering::SeqCst), 1);

        publication.set(Arc::new(Counter(2))).unwrap();
        assert_eq!(root.try_service::<Counter>().unwrap().0, 2);
        assert_eq!(dependent.ready().await.unwrap(), FiberState::Active);
        assert_eq!(
            applied.load(Ordering::SeqCst),
            1,
            "same-occurrence payload set must not create dependency-target drift"
        );

        publication.remove().unwrap();
        assert_eq!(dependent.ready().await.unwrap(), FiberState::Pending);
        assert_eq!(
            root.try_service::<Counter>().unwrap_err(),
            ServiceLookupError::Unavailable {
                service: Counter::NAME
            }
        );

        let replacement = root.provide(Arc::new(Counter(3))).unwrap();
        assert_eq!(dependent.ready().await.unwrap(), FiberState::Active);
        assert_eq!(applied.load(Ordering::SeqCst), 2);
        drop(replacement);
        assert_eq!(
            root.try_service::<Counter>().unwrap().0,
            3,
            "dropping ServicePublication is inert"
        );
    }
}

struct CapturingProvider {
    publication: Arc<parking_lot::Mutex<Option<ServicePublication<Counter>>>>,
    block_cleanup: bool,
    cleanup_started: Arc<tokio::sync::Notify>,
    release_cleanup: Arc<tokio::sync::Notify>,
}

impl Plugin for CapturingProvider {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    fn apply(
        &self,
        ctx: Context,
        _prepared: &(),
    ) -> impl Future<Output = Result<(), Infallible>> + Send {
        let publication = self.publication.clone();
        let block_cleanup = self.block_cleanup;
        let cleanup_started = self.cleanup_started.clone();
        let release_cleanup = self.release_cleanup.clone();
        async move {
            let current = ctx.provide(Arc::new(Counter(10))).unwrap();
            *publication.lock() = Some(current);
            if block_cleanup {
                let _parking = ctx
                    .effect(move || async move {
                        cleanup_started.notify_one();
                        release_cleanup.notified().await;
                    })
                    .unwrap();
            }
            Ok(())
        }
    }
}

cordis_test! {
    async fn committed_dispose_closes_exact_service_mutation_while_its_publication_remains() {
        let root = Context::new();
        let publication = Arc::new(parking_lot::Mutex::new(None));
        let cleanup_started = Arc::new(tokio::sync::Notify::new());
        let release_cleanup = Arc::new(tokio::sync::Notify::new());
        let provider = root
            .spawn(prepared(CapturingProvider {
                publication: publication.clone(),
                block_cleanup: true,
                cleanup_started: cleanup_started.clone(),
                release_cleanup: release_cleanup.clone(),
            }))
            .await
            .unwrap();
        assert_eq!(provider.state(), FiberState::Active);

        // The first poll commits the terminal claim and drives the owner inline
        // until it parks in the LIFO cleanup registered after the publication.
        // The exact occurrence is still present (a withdrawn slot would report
        // StalePublication) but refuses mutation. The claim-to-Unloading ordering
        // itself is covered by the crate-internal terminal-claim unit test.
        let dispose = provider.dispose();
        tokio::pin!(dispose);
        assert!(futures::poll!(&mut dispose).is_pending());
        cleanup_started.notified().await;

        let occurrence = publication.lock().take().unwrap();
        assert_eq!(
            occurrence.set(Arc::new(Counter(11))),
            Err(ServiceControlError::MutationClosed {
                service: Counter::NAME,
            })
        );
        assert_eq!(
            occurrence.remove(),
            Err(ServiceControlError::MutationClosed {
                service: Counter::NAME,
            })
        );
        release_cleanup.notify_one();
        dispose.await.unwrap();
        assert_eq!(provider.state(), FiberState::Disposed);
    }
}

cordis_test! {
    async fn restart_commit_closes_old_publication_mutation_synchronously() {
        let root = Context::new();
        let publication = Arc::new(parking_lot::Mutex::new(None));
        let cleanup_started = Arc::new(tokio::sync::Notify::new());
        let release_cleanup = Arc::new(tokio::sync::Notify::new());
        let provider = root
            .spawn(prepared(CapturingProvider {
                publication: publication.clone(),
                block_cleanup: true,
                cleanup_started: cleanup_started.clone(),
                release_cleanup: release_cleanup.clone(),
            }))
            .await
            .unwrap();
        let old = publication.lock().take().unwrap();

        // The first poll commits synchronously. Park the completion-runtime owner
        // in the old generation's cleanup so it cannot finish before the poll
        // observes Pending; the old occurrence remains present but mutation-closed.
        let restart = provider.restart();
        tokio::pin!(restart);
        assert!(futures::poll!(&mut restart).is_pending());
        assert_eq!(
            old.set(Arc::new(Counter(11))),
            Err(ServiceControlError::MutationClosed {
                service: Counter::NAME,
            })
        );
        cleanup_started.notified().await;
        release_cleanup.notify_one();
        restart.await.unwrap();

        // The replacement generation registers the same blocking cleanup; its
        // final disposal needs a second, distinct release.
        let disposing_provider = provider.clone();
        let disposing = tokio::spawn(async move { disposing_provider.dispose().await.unwrap() });
        cleanup_started.notified().await;
        release_cleanup.notify_one();
        disposing.await.unwrap();
    }
}

cordis_test! {
    async fn manual_remove_wins_exact_cleanup_claim_and_old_generation_cannot_touch_replacement() {
        let root = Context::new();
        let publication = Arc::new(parking_lot::Mutex::new(None));
        let provider = root
            .spawn(prepared(CapturingProvider {
                publication: publication.clone(),
                block_cleanup: false,
                cleanup_started: Arc::new(tokio::sync::Notify::new()),
                release_cleanup: Arc::new(tokio::sync::Notify::new()),
            }))
            .await
            .unwrap();

        publication
            .lock()
            .take()
            .expect("provider handed out its exact publication capability")
            .remove()
            .unwrap();
        let _replacement = root.provide(Arc::new(Counter(20))).unwrap();

        provider.dispose().await.unwrap();
        assert_eq!(
            root.try_service::<Counter>().unwrap().0,
            20,
            "manual remove disarms the generation-owned exact cleanup claim"
        );
    }
}

cordis_test! {
    async fn generation_close_wins_consuming_remove_before_publication_cleanup_runs() {
        let root = Context::new();
        let publication = Arc::new(parking_lot::Mutex::new(None));
        let cleanup_started = Arc::new(tokio::sync::Notify::new());
        let release_cleanup = Arc::new(tokio::sync::Notify::new());
        let provider = root
            .spawn(prepared(CapturingProvider {
                publication: publication.clone(),
                block_cleanup: true,
                cleanup_started: cleanup_started.clone(),
                release_cleanup: release_cleanup.clone(),
            }))
            .await
            .unwrap();

        let disposing = tokio::spawn(async move {
            provider.dispose().await.unwrap();
        });
        cleanup_started.notified().await;

        let current = publication.lock().take().unwrap();
        assert_eq!(
            current.remove().unwrap_err(),
            ServiceControlError::MutationClosed {
                service: Counter::NAME
            },
            "generation close wins before the exact publication cleanup is claimed"
        );

        release_cleanup.notify_one();
        disposing.await.unwrap();
        let _replacement = root
            .provide(Arc::new(Counter(30)))
            .expect("generation cleanup still owns and removes the closed occurrence");
        assert_eq!(root.try_service::<Counter>().unwrap().0, 30);
    }
}

struct RestartingProvider {
    publications: Arc<parking_lot::Mutex<Vec<ServicePublication<Counter>>>>,
    next: Arc<AtomicU32>,
}

impl Plugin for RestartingProvider {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    fn apply(
        &self,
        ctx: Context,
        _prepared: &(),
    ) -> impl Future<Output = Result<(), Infallible>> + Send {
        let publications = self.publications.clone();
        let value = self.next.fetch_add(1, Ordering::SeqCst) + 1;
        async move {
            publications
                .lock()
                .push(ctx.provide(Arc::new(Counter(value))).unwrap());
            Ok(())
        }
    }
}

cordis_test! {
    async fn same_fiber_new_generation_replacement_makes_old_publication_handle_stale() {
        let root = Context::new();
        let publications = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let fiber_handle = root
            .spawn(prepared(RestartingProvider {
                publications: publications.clone(),
                next: Arc::new(AtomicU32::new(0)),
            }))
            .await
            .unwrap();
        let old = publications
            .lock()
            .pop()
            .expect("first generation handed out its publication capability");
        assert_eq!(root.try_service::<Counter>().unwrap().0, 1);

        fiber_handle.restart().await.unwrap();
        assert_eq!(root.try_service::<Counter>().unwrap().0, 2);
        assert_eq!(
            old.set(Arc::new(Counter(99))).unwrap_err(),
            ServiceControlError::StalePublication {
                service: Counter::NAME
            },
            "same Fiber identity does not preserve publication occurrence authority across generations"
        );
        assert_eq!(
            old.remove().unwrap_err(),
            ServiceControlError::StalePublication {
                service: Counter::NAME
            }
        );
        assert_eq!(root.try_service::<Counter>().unwrap().0, 2);
    }
}

cordis_test! {
    async fn closed_current_reports_mutation_closed_but_replacement_makes_old_handle_stale_first() {
        let root = Context::new();
        let publication = Arc::new(parking_lot::Mutex::new(None));
        let cleanup_started = Arc::new(tokio::sync::Notify::new());
        let release_cleanup = Arc::new(tokio::sync::Notify::new());
        let provider = root
            .spawn(prepared(CapturingProvider {
                publication: publication.clone(),
                block_cleanup: true,
                cleanup_started: cleanup_started.clone(),
                release_cleanup: release_cleanup.clone(),
            }))
            .await
            .unwrap();

        let disposing = tokio::spawn(async move {
            provider.dispose().await.unwrap();
        });
        cleanup_started.notified().await;

        assert_eq!(
            publication
                .lock()
                .as_ref()
                .unwrap()
                .set(Arc::new(Counter(11)))
                .unwrap_err(),
            ServiceControlError::MutationClosed {
                service: Counter::NAME
            },
            "a still-current occurrence is checked for closure after exact identity"
        );

        let _replacement = root.provide(Arc::new(Counter(20))).unwrap();
        let old = publication.lock().take().unwrap();
        assert_eq!(
            old.set(Arc::new(Counter(12))).unwrap_err(),
            ServiceControlError::StalePublication {
                service: Counter::NAME
            },
            "stale identity must win over the old generation's closed state"
        );
        assert_eq!(
            old.remove().unwrap_err(),
            ServiceControlError::StalePublication {
                service: Counter::NAME
            },
            "consuming remove uses the same stale-before-closed priority"
        );

        release_cleanup.notify_one();
        disposing.await.unwrap();
        assert_eq!(
            root.try_service::<Counter>().unwrap().0,
            20,
            "stale generation cleanup cannot affect the replacement"
        );
    }
}

struct ReentrantValue {
    ctx: Context,
    drops: Arc<AtomicU32>,
}
impl Service for ReentrantValue {
    const NAME: &'static str = "t25-reentrant-value";
}
impl Drop for ReentrantValue {
    fn drop(&mut self) {
        self.drops.fetch_add(1, Ordering::SeqCst);
        let _ = self.ctx.try_service::<ReentrantValue>();
    }
}

#[test]
fn successful_set_and_remove_destroy_outgoing_values_outside_service_synchronization() {
    let root = Context::new();
    let drops = Arc::new(AtomicU32::new(0));
    let publication = root
        .provide(Arc::new(ReentrantValue {
            ctx: root.clone(),
            drops: drops.clone(),
        }))
        .unwrap();

    let root_for_set = root.clone();
    let drops_for_set = drops.clone();
    let publication = common::deadlock_watchdog(
        "ServicePublication::set deadlocked while dropping the outgoing value",
        move || {
            publication
                .set(Arc::new(ReentrantValue {
                    ctx: root_for_set,
                    drops: drops_for_set,
                }))
                .unwrap();
            publication
        },
    );
    assert_eq!(drops.load(Ordering::SeqCst), 1);

    common::deadlock_watchdog(
        "ServicePublication::remove deadlocked while dropping the withdrawn value",
        move || publication.remove().unwrap(),
    );
    assert_eq!(drops.load(Ordering::SeqCst), 2);
}

struct ReentrantCapturingProvider {
    publication: Arc<parking_lot::Mutex<Option<ServicePublication<ReentrantValue>>>>,
    cleanup_started: Arc<tokio::sync::Notify>,
    release_cleanup: Arc<tokio::sync::Notify>,
    drops: Arc<AtomicU32>,
}

impl Plugin for ReentrantCapturingProvider {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = Infallible;

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    fn apply(
        &self,
        ctx: Context,
        _prepared: &(),
    ) -> impl Future<Output = Result<(), Infallible>> + Send {
        let publication = self.publication.clone();
        let cleanup_started = self.cleanup_started.clone();
        let release_cleanup = self.release_cleanup.clone();
        let drops = self.drops.clone();
        async move {
            let current = ctx
                .provide(Arc::new(ReentrantValue {
                    ctx: ctx.clone(),
                    drops,
                }))
                .unwrap();
            *publication.lock() = Some(current);
            let _parking = ctx
                .effect(move || async move {
                    cleanup_started.notify_one();
                    release_cleanup.notified().await;
                })
                .unwrap();
            Ok(())
        }
    }
}

cordis_test! {
    async fn closed_and_stale_set_refusals_drop_rejected_values_outside_synchronization() {
        let root = Context::new();
        let publication = Arc::new(parking_lot::Mutex::new(None));
        let cleanup_started = Arc::new(tokio::sync::Notify::new());
        let release_cleanup = Arc::new(tokio::sync::Notify::new());
        let drops = Arc::new(AtomicU32::new(0));
        let provider = root
            .spawn(prepared(ReentrantCapturingProvider {
                publication: publication.clone(),
                cleanup_started: cleanup_started.clone(),
                release_cleanup: release_cleanup.clone(),
                drops: drops.clone(),
            }))
            .await
            .unwrap();

        let disposing = tokio::spawn(async move {
            provider.dispose().await.unwrap();
        });
        cleanup_started.notified().await;

        let closed_handle = publication.clone();
        let root_for_closed = root.clone();
        let drops_for_closed = drops.clone();
        common::deadlock_watchdog(
            "MutationClosed set dropped its rejected value under Service synchronization",
            move || {
                assert_eq!(
                    closed_handle
                        .lock()
                        .as_ref()
                        .unwrap()
                        .set(Arc::new(ReentrantValue {
                            ctx: root_for_closed,
                            drops: drops_for_closed,
                        }))
                        .unwrap_err(),
                    ServiceControlError::MutationClosed {
                        service: ReentrantValue::NAME
                    }
                );
            },
        );

        let replacement = root
            .provide(Arc::new(ReentrantValue {
                ctx: root.clone(),
                drops: drops.clone(),
            }))
            .unwrap();
        let stale = publication.lock().take().unwrap();
        let root_for_stale = root.clone();
        let drops_for_stale = drops.clone();
        let stale = common::deadlock_watchdog(
            "StalePublication set dropped its rejected value under Service synchronization",
            move || {
                assert_eq!(
                    stale
                        .set(Arc::new(ReentrantValue {
                            ctx: root_for_stale,
                            drops: drops_for_stale,
                        }))
                        .unwrap_err(),
                    ServiceControlError::StalePublication {
                        service: ReentrantValue::NAME
                    }
                );
                stale
            },
        );
        assert_eq!(
            stale.remove().unwrap_err(),
            ServiceControlError::StalePublication {
                service: ReentrantValue::NAME
            }
        );

        release_cleanup.notify_one();
        disposing.await.unwrap();
        drop(replacement);
        assert!(
            drops.load(Ordering::SeqCst) >= 3,
            "original and rejected values all drop without deadlock; the replacement remains slot-owned"
        );
    }
}

#[test]
fn exact_publication_control_is_runtime_independent() {
    let root = Context::new();
    let publication = root.provide(Arc::new(Counter(1))).unwrap();
    std::thread::spawn(move || {
        publication
            .set(Arc::new(Counter(2)))
            .expect("set is synchronous and runtime-independent");
        publication
            .remove()
            .expect("remove is synchronous and runtime-independent");
    })
    .join()
    .unwrap();
    assert_eq!(
        root.try_service::<Counter>().unwrap_err(),
        ServiceLookupError::Unavailable {
            service: Counter::NAME
        }
    );
}

cordis_test! {
    async fn fixed_exact_dependency_edges_survive_restart_and_update() {
        let root = Context::new();
        let isolated = root.with_isolated_service(Counter::NAME);
        let applied = Arc::new(AtomicU32::new(0));
        let dependent = isolated
            .spawn(prepared(WantsCounter {
                applied: applied.clone(),
            }))
            .await
            .unwrap();
        assert_eq!(dependent.state(), FiberState::Pending);
        assert_eq!(dependent.pending_missing(), vec![Counter::NAME.to_owned()]);

        let _global = root.provide(Arc::new(Counter(1))).unwrap();
        dependent.restart().await.unwrap();
        assert_eq!(
            dependent.state(),
            FiberState::Pending,
            "restart must not re-resolve the isolated edge"
        );
        let _ = dependent
            .update(PreparedChange::from_input::<WantsCounter>(()))
            .await
            .unwrap();
        assert_eq!(
            dependent.state(),
            FiberState::Pending,
            "same-Fiber update must preserve the era-local edge"
        );
        assert_eq!(applied.load(Ordering::SeqCst), 0);

        let _private = isolated.provide(Arc::new(Counter(2))).unwrap();
        assert_eq!(dependent.ready().await.unwrap(), FiberState::Active);
        assert_eq!(applied.load(Ordering::SeqCst), 1);
    }
}

cordis_test! {
    async fn pending_missing_is_the_normalized_missing_projection() {
        struct DuplicateRequirement;
        impl Plugin for DuplicateRequirement {
            type Config = ();
            type Input = ();
            type PrepareError = Infallible;
            type ApplyError = Infallible;
            fn inject(&self) -> InjectSpec {
                InjectSpec::none()
                    .require(Counter::NAME)
                    .require(Counter::NAME)
            }
            fn prepare(&self, (): ()) -> Result<(), Infallible> {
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

        let root = Context::new();
        let isolated = root.with_isolated_service(Counter::NAME);
        let _global = root.provide(Arc::new(Counter(1))).unwrap();
        let dependent = isolated
            .spawn(PreparedPlugin::from_input(DuplicateRequirement, ()))
            .await
            .unwrap();
        assert_eq!(dependent.state(), FiberState::Pending);
        assert_eq!(dependent.pending_missing(), vec![Counter::NAME.to_owned()]);

        let _private = isolated.provide(Arc::new(Counter(2))).unwrap();
        assert_eq!(dependent.ready().await.unwrap(), FiberState::Active);
        assert!(
            dependent.pending_missing().is_empty(),
            "Active has no pending diagnostic"
        );
        dependent.dispose().await.unwrap();
        assert!(
            dependent.pending_missing().is_empty(),
            "Disposed has no pending diagnostic"
        );
    }
}

cordis_test! {
    async fn failed_target_parking_uses_exact_publication_and_explicit_restart_bypasses_it() {
        struct FailsAfterFirst {
            applies: Arc<AtomicU32>,
        }
        impl Plugin for FailsAfterFirst {
            type Config = ();
            type Input = ();
            type PrepareError = Infallible;
            type ApplyError = std::io::Error;
            fn inject(&self) -> InjectSpec {
                InjectSpec::none().require(Counter::NAME)
            }
            fn prepare(&self, (): ()) -> Result<(), Infallible> {
                Ok(())
            }
            fn apply(
                &self,
                _ctx: Context,
                _prepared: &(),
            ) -> impl Future<Output = Result<(), std::io::Error>> + Send {
                let turn = self.applies.fetch_add(1, Ordering::SeqCst) + 1;
                std::future::ready(if turn == 1 {
                    Ok(())
                } else {
                    Err(std::io::Error::other("parked failure"))
                })
            }
        }

        let root = Context::new();
        let first = root.provide(Arc::new(Counter(1))).unwrap();
        let applies = Arc::new(AtomicU32::new(0));
        let dependent = root
            .spawn(PreparedPlugin::from_input(
                FailsAfterFirst {
                    applies: applies.clone(),
                },
                (),
            ))
            .await
            .unwrap();
        assert_eq!(applies.load(Ordering::SeqCst), 1);

        first.remove().unwrap();
        assert_eq!(dependent.ready().await.unwrap(), FiberState::Pending);
        let second = root.provide(Arc::new(Counter(2))).unwrap();
        assert!(dependent.ready().await.is_err());
        assert_eq!(dependent.state(), FiberState::Failed);
        assert_eq!(applies.load(Ordering::SeqCst), 2);

        second.set(Arc::new(Counter(3))).unwrap();
        assert!(dependent.ready().await.is_err());
        assert_eq!(
            applies.load(Ordering::SeqCst),
            2,
            "same occurrence set is the same failed SemanticTarget"
        );

        assert!(dependent.restart().await.is_err());
        assert_eq!(
            applies.load(Ordering::SeqCst),
            3,
            "explicit restart may retry the same failed target"
        );

        second.remove().unwrap();
        assert_eq!(dependent.ready().await.unwrap(), FiberState::Pending);
        let _third = root.provide(Arc::new(Counter(4))).unwrap();
        assert!(dependent.ready().await.is_err());
        assert_eq!(
            applies.load(Ordering::SeqCst),
            4,
            "remove/re-provide creates a new exact-publication assignment"
        );
    }
}
