use crate::test_harness as harness;
crate::test_harness::cordis_test! {
    async fn cleanup_batch_reuses_interleaved_commands_already_in_the_queue() {
        let executor = super::V8ActorExecutor::start().unwrap();
        let first = std::sync::Arc::new(super::EffectDispatchBatch::default());
        let second = std::sync::Arc::new(super::EffectDispatchBatch::default());
        for batch in [&first, &second] {
            batch.register();
            batch.register();
        }

        let mut responses = Vec::new();
        for (instance, token, batch) in [
            (1, 1, &first),
            (2, 2, &second),
            (2, 3, &second),
            (1, 4, &first),
        ] {
            let (reply, response) = tokio::sync::oneshot::channel();
            executor
                .client
                .commands
                .send(super::ActorCommand::RunEffect {
                    instance,
                    token,
                    dispatch_batch: batch.clone(),
                    barrier: None,
                    reply,
                })
                .unwrap();
            batch.mark_dispatched();
            responses.push(response);
        }

        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            for response in responses {
                assert!(matches!(
                    response.await.unwrap(),
                    Err(super::V8ActorError::Unavailable)
                ));
            }
            executor.shutdown().await.unwrap();
        })
        .await
        .expect("interleaved Effect cleanup batches must drain");
    }
}

use super::*;

crate::test_harness::cordis_local_v8_test! {
    async fn root_disposal_releases_timer_owner_across_await() {
        let (mut worker, _) = crate::v8_host::compatibility_node_worker(Default::default()).unwrap();
        let runtime = &mut worker.js_runtime;
        crate::v8_host::install_node_environment(runtime)
            .await
            .unwrap();
        let module = runtime
            .load_side_es_module_from_code(
                &deno_core::ModuleSpecifier::parse("file:///timer-owner.mjs").unwrap(),
                r#"import { Context } from 'cordis';
                   const ctx = new Context();
                   globalThis.disposeTimerRoot = () => ctx.fiber.dispose();
                   ctx.effect(async () => {
                     await Promise.resolve();
                     setInterval(() => {}, 60_000);
                     setTimeout(() => {}, 60_000);
                   });
                   await Promise.resolve();"#,
            )
            .await
            .unwrap();
        let evaluated = runtime.mod_evaluate(module);
        runtime
            .with_event_loop_promise(evaluated, Default::default())
            .await
            .unwrap();
        let live = crate::v8_host::observe_domain_ledger(runtime, true);
        assert_eq!(live["environmentTimerOwners"], 1);
        assert_eq!(live["environmentTimers"], 2);
        let disposed = runtime
            .execute_script("cordis:dispose-timer-root", "disposeTimerRoot()")
            .unwrap();
        let disposed = runtime.resolve(disposed);
        runtime
            .with_event_loop_promise(disposed, Default::default())
            .await
            .unwrap();
        let terminal = crate::v8_host::observe_domain_ledger(runtime, true);
        assert_eq!(terminal["environmentTimerOwners"], 0);
        assert_eq!(terminal["environmentTimers"], 0);
    }
}

crate::test_harness::cordis_local_v8_test! {
    async fn iterator_and_disposer_web_timers_keep_the_effect_owner() {
        let (mut worker, _) = crate::v8_host::compatibility_node_worker(Default::default()).unwrap();
        let runtime = &mut worker.js_runtime;
        crate::v8_host::install_node_environment(runtime)
            .await
            .unwrap();
        let module = runtime
            .load_side_es_module_from_code(
                &deno_core::ModuleSpecifier::parse("file:///iterator-timer-owner.mjs").unwrap(),
                r#"import { Context } from 'cordis';
                   const ctx = new Context();
                   const hold = () => setInterval(() => {}, 60_000);
                   hold();
                   const sync = ctx.extend().effect(function* () {
                     try {
                       hold();
                       return () => { hold(); };
                     } finally {
                       hold();
                     }
                   });
                   let entered, resume;
                   const ready = new Promise(resolve => { entered = resolve; });
                   const barrier = new Promise(resolve => { resume = resolve; });
                   const async = ctx.effect(async function* () {
                     try {
                       await Promise.resolve();
                       hold();
                       entered();
                       await barrier;
                       yield async () => { await Promise.resolve(); hold(); };
                     } finally {
                       await Promise.resolve();
                       hold();
                     }
                   });
                   globalThis.disposeIteratorEffects = async () => {
                     const disposing = async();
                     resume();
                     await disposing;
                     await sync();
                   };
                   globalThis.disposeIteratorRoot = () => ctx.fiber.dispose();
                   await ready;"#,
            )
            .await
            .unwrap();
        let evaluated = runtime.mod_evaluate(module);
        runtime
            .with_event_loop_promise(evaluated, Default::default())
            .await
            .unwrap();
        let live = crate::v8_host::observe_domain_ledger(runtime, true);
        assert_eq!(live["environmentTimerOwners"], 2);
        assert_eq!(live["environmentTimers"], 4);
        for (command, expected_timers, expected_owners) in [
            ("disposeIteratorEffects()", 7, 2),
            ("disposeIteratorRoot()", 1, 1),
        ] {
            let result = runtime
                .execute_script("cordis:iterator-timer-owner", command)
                .unwrap();
            let result = runtime.resolve(result);
            runtime
                .with_event_loop_promise(result, Default::default())
                .await
                .unwrap();
            let ledger = crate::v8_host::observe_domain_ledger(runtime, true);
            assert_eq!(ledger["environmentTimers"], expected_timers, "{command}");
            assert_eq!(
                ledger["environmentTimerOwners"], expected_owners,
                "{command}"
            );
        }
        crate::v8_host::retire_node_environment(runtime)
            .await
            .unwrap();
        let terminal = crate::v8_host::observe_domain_ledger(runtime, true);
        assert_eq!(terminal["environmentTimers"], 0);
        assert_eq!(terminal["environmentTimerOwners"], 0);
    }
}

crate::test_harness::cordis_local_v8_test! {
    async fn terminal_shutdown_cancels_node_timers_outside_web_ownership() {
        let (mut worker, _) = crate::v8_host::compatibility_node_worker(Default::default()).unwrap();
        let runtime = &mut worker.js_runtime;
        crate::v8_host::install_node_environment(runtime)
            .await
            .unwrap();
        let module = runtime
            .load_side_es_module_from_code(
                &deno_core::ModuleSpecifier::parse("file:///terminal-node-timers.mjs").unwrap(),
                r#"import { setInterval as nodeInterval } from 'node:timers';
                   import { setTimeout as delay } from 'node:timers/promises';
                   nodeInterval(() => {}, 60_000);
                   void delay(60_000, undefined, { ref: false });
                   setTimeout(() => {}, 60_000);"#,
            )
            .await
            .unwrap();
        let evaluated = runtime.mod_evaluate(module);
        runtime
            .with_event_loop_promise(evaluated, Default::default())
            .await
            .unwrap();
        let live = crate::v8_host::observe_domain_ledger(runtime, true);
        assert_eq!(live["environmentTimers"], 3);
        assert_eq!(live["environmentTimerOwners"], 1);

        crate::v8_host::retire_node_environment(runtime)
            .await
            .unwrap();
        let terminal = crate::v8_host::observe_domain_ledger(runtime, true);
        assert_eq!(terminal["environmentTimers"], 0);
        assert_eq!(terminal["environmentTimerOwners"], 0);
    }
}

crate::test_harness::cordis_local_v8_test! {
    async fn terminal_shutdown_drains_system_timers_after_destroy_hook_errors() {
        let (mut worker, _) = crate::v8_host::compatibility_node_worker(Default::default()).unwrap();
        let runtime = &mut worker.js_runtime;
        crate::v8_host::install_node_environment(runtime)
            .await
            .unwrap();
        let module = runtime
            .load_side_es_module_from_code(
                &deno_core::ModuleSpecifier::parse("file:///terminal-node-timer-hooks.mjs").unwrap(),
                r#"import { createHook } from 'node:async_hooks';
                   import { Socket } from 'node:net';
                   import { setInterval as nodeInterval, setTimeout as nodeTimeout } from 'node:timers';
                   import { setTimeout as delay } from 'node:timers/promises';
                   const handles = [];
                   let fired = false;
                   let lateAttempts = 0;
                   const hook = createHook({
                     init(_id, type, _trigger, handle) {
                       if (type === 'Timeout') handles.push(handle);
                     },
                     destroy(id) {
                       if (!handles.some(handle => handle._asyncId === id)) return;
                       lateAttempts++;
                       try {
                         nodeTimeout(() => { fired = true }, 60_000);
                       } catch (error) {
                         if (!error.message.includes('timer owner has been disposed')) throw error;
                       }
                       throw new Error('destroy hook failure');
                     },
                   }).enable();
                   globalThis.timerRetirementProbe = () => {
                     hook.disable();
                     return { fired, lateAttempts, destroyed: handles.map(handle => handle._destroyed) };
                   };
                   nodeInterval(() => { fired = true }, 60_000);
                   void delay(60_000, undefined, { ref: false });
                   new Socket().setTimeout(60_000, () => { fired = true });
                   setTimeout(() => { fired = true }, 60_000);"#,
            )
            .await
            .unwrap();
        let evaluated = runtime.mod_evaluate(module);
        runtime
            .with_event_loop_promise(evaluated, Default::default())
            .await
            .unwrap();
        let live = crate::v8_host::observe_domain_ledger(runtime, true);
        assert_eq!(live["environmentTimers"], 4);
        assert_eq!(live["environmentTimerOwners"], 1);

        let error = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            crate::v8_host::retire_node_environment(runtime),
        )
        .await
        .expect("timer retirement must settle")
        .unwrap_err();
        assert!(
            format!("{error:#}").contains("Timer retirement failed for 4 timeout(s)"),
            "{error:#}"
        );
        let probe = runtime
            .execute_script("cordis:timer-retirement-probe", "timerRetirementProbe()")
            .unwrap();
        {
            deno_core::scope!(scope, runtime);
            let probe = deno_core::v8::Local::new(scope, probe);
            let probe: serde_json::Value = deno_core::serde_v8::from_v8(scope, probe).unwrap();
            assert_eq!(
                probe,
                serde_json::json!({"fired": false, "lateAttempts": 4, "destroyed": [true, true, true, true]}),
                "{error:#}"
            );
        }
        let terminal = crate::v8_host::observe_domain_ledger(runtime, true);
        assert_eq!(terminal["environmentTimers"], 0);
        assert_eq!(terminal["environmentTimerOwners"], 0);
    }
}

crate::test_harness::cordis_local_v8_test! {
    async fn effect_cleanup_settles_with_unrelated_referenced_timer() {
        let (mut worker, _) = crate::v8_host::compatibility_node_worker(Default::default()).unwrap();
        let runtime = &mut worker.js_runtime;
        crate::v8_host::install_node_environment(runtime)
            .await
            .unwrap();
        runtime
            .execute_script(
                "cordis:held-timer",
                "globalThis.heldTimer = setInterval(() => {}, 60000);",
            )
            .unwrap();

        assert_eq!(
            crate::v8_host::observe_domain_ledger(runtime, true)["environmentTimers"],
            1
        );

        {
            let loop_drain = runtime.run_event_loop(Default::default());
            let mut loop_drain = std::pin::pin!(loop_drain);
            assert!(futures::poll!(loop_drain.as_mut()).is_pending());
        }
        let cleanup = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            evaluate_effect_cleanup(runtime, 1, &[], Some("promise-effects.mjs")),
        )
        .await;
        runtime
            .execute_script(
                "cordis:release-timer",
                "clearInterval(globalThis.heldTimer);",
            )
            .unwrap();
        assert_eq!(
            crate::v8_host::observe_domain_ledger(runtime, true)["environmentTimers"],
            0
        );
        cleanup
            .expect("Effect cleanup must settle with the unrelated timer still referenced")
            .unwrap();
        assert!(take_effect_outcomes(runtime).unwrap().is_empty());
    }
}

crate::test_harness::cordis_test! {
    async fn later_effect_callbacks_run_after_stale_effect_token() {
        let mut runtime = compatibility_runtime();
        let callback = runtime
            .execute_script("cordis:cleanup-probe", "() => {}")
            .unwrap();
        let callback = {
            deno_core::scope!(scope, &mut runtime);
            let callback = v8::Local::new(scope, callback);
            let callback = v8::Local::<v8::Function>::try_from(callback).unwrap();
            v8::Global::new(scope, callback)
        };
        runtime
            .op_state()
            .borrow_mut()
            .borrow_mut::<crate::v8_host::DomainState>()
            .insert_effect_callback(
                2,
                crate::v8_host::GuestEffectHandle {
                    owner: crate::v8_host::GuestResourceOwner::Foreign(1),
                    callback: Some(callback),
                    children: Vec::new(),
                    compound: false,
                    registration: None,
                    dispatch_batch: Arc::new(EffectDispatchBatch::default()),
                },
            );

        evaluate_effect_cleanup(&mut runtime, 1, &[1, 2], Some("promise-effects.mjs"))
            .await
            .unwrap();
        let outcomes = take_effect_outcomes(&mut runtime).unwrap();
        assert_eq!(outcomes.len(), 2);
        assert!(outcomes[0].failed);
        assert_eq!(outcomes[0].diagnostic, "stale effect token");
        assert!(!outcomes[1].failed);
        assert_eq!(effect_resources(&mut runtime).0, 0);
    }
}

crate::test_harness::cordis_test! {
    async fn releasing_root_runtime_preserves_equal_numbered_foreign_service_owner() {
        use crate::v8_host::{
            GuestResourceOwner, ServiceValueRecord, capture_foreign_context, service_contract,
        };

        let mut runtime = compatibility_runtime();
        let context = cordis_core::Context::new();
        let foreign = capture_foreign_context(&context).unwrap();
        let root_key = foreign
            .bind_executor_local_value(service_contract())
            .unwrap();
        let foreign_key = foreign
            .bind_executor_local_value(service_contract())
            .unwrap();
        let value = runtime
            .execute_script("cordis:service-owner-probe", "42")
            .unwrap();
        let state = runtime.op_state();
        let mut state = state.borrow_mut();
        let domain = state.borrow_mut::<crate::v8_host::DomainState>();
        let handle = domain.insert_handle(1, context, 1).unwrap();
        domain.insert_service_value(
            root_key.clone(),
            ServiceValueRecord {
                owner: GuestResourceOwner::Context(handle),
                value: value.clone(),
            },
        );
        domain.insert_service_value(
            foreign_key.clone(),
            ServiceValueRecord {
                owner: GuestResourceOwner::Foreign(u64::from(handle)),
                value,
            },
        );

        domain.release_runtime(1);
        assert!(!domain.service_values.contains_key(&root_key));
        assert!(domain.service_values.contains_key(&foreign_key));
    }
}

crate::test_harness::cordis_test! {
    async fn withdrawing_root_service_releases_its_replacement_value() {
        let mut runtime = compatibility_runtime();
        let module = runtime
            .load_side_es_module_from_code(
                &ModuleSpecifier::parse("file:///root-service-withdrawal.mjs").unwrap(),
                r#"import { Context } from 'cordis';
                   const ctx = new Context();
                   const withdraw = ctx.provide('probe', { value: 1 });
                   ctx.set('probe', { value: 2 });
                   if (ctx.get('probe')?.value !== 2) throw new Error('replacement is not visible');
                   await withdraw();
                   if (ctx.get('probe') !== undefined) throw new Error('publication is still visible');"#,
            )
            .await
            .unwrap();
        evaluate_loaded_module(&mut runtime, module, "root Service withdrawal")
            .await
            .unwrap();

        let ledger = crate::v8_host::observe_domain_ledger(&mut runtime, true);
        assert_eq!(ledger["contextHandles"], 1);
        assert_eq!(ledger["serviceValues"], 0);
        assert_eq!(ledger["rootServicePublications"], 0);
    }
}
