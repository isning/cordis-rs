use super::*;
use crate::test_harness as harness;
use cordis_core::{Context, FiberState, Plugin, PreparedPlugin};
use cordis_foreign::ForeignPlugin;
use serde_json::json;
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

crate::test_harness::cordis_test! {
    async fn pinned_unmodified_dsh_commands_host_plugin_runs() {
        let Ok(checkout_raw) = std::env::var("CORDIS_DSH_COMMANDS_ROOT") else {
            return;
        };
        let checkout = PathBuf::from(checkout_raw);
        let root = checkout.join("packages/interaction/commands");
        let manifest = fs::read(root.join("package.json")).unwrap();
        let source = fs::read(root.join("lib/index.js")).unwrap();
        let root_url = ModuleSpecifier::from_directory_path(&root).unwrap();
        let cordis_host_module = BTreeMap::from([(
            "@deepseek-ai/cordis".to_owned(),
            ModuleSpecifier::parse("cordis:host").unwrap(),
        )]);

        let domain = V8CompatibilityDomainId::new("fixture/dsh-dsh-commands").unwrap();
        let executor = Arc::new(
            V8ActorExecutor::start_compatibility_domain(
                domain.clone(),
                V8CompatibilityDomainOptions::default()
                    .with_environment(V8EnvironmentProfile::WebCompat)
                    .with_host_modules(cordis_host_module.clone()),
            )
            .unwrap(),
        );
        let plugin = ForeignPlugin::new("fixture/dsh-dsh-commands", executor.clone());
        let prepared = Plugin::prepare(
            &plugin,
            V8GuestConfig::package_module_plugin(
                domain,
                V8PackageModulePlugin::from_filesystem_package(root_url.to_string()),
            ),
        )
        .unwrap();
        let root = Context::new();
        let fiber = root
            .spawn(PreparedPlugin::from_input(plugin, prepared))
            .await
            .unwrap();
        assert_eq!(fiber.state(), FiberState::Active);
        let initial_trace = executor.snapshot().last_trace().unwrap().clone();
        assert_eq!(initial_trace["package"], "@deepseek-ai/dsh-commands");
        assert_eq!(initial_trace["moduleEvaluated"], true);
        assert_eq!(initial_trace["applied"], true);
        let service_published = root.runtime_snapshot().services().iter().any(|service| {
            service.service() == "commands" && service.provider() == &fiber.id() && service.visible()
        });
        assert!(service_published);
        let traces_before_restart = executor.snapshot().completed_traces().len();
        fiber.restart().await.unwrap();
        assert_eq!(fiber.state(), FiberState::Active);
        let restarted = executor.snapshot();
        assert!(restarted.completed_traces().len() > traces_before_restart);
        assert_eq!(
            restarted.last_trace().unwrap()["package"],
            "@deepseek-ai/dsh-commands"
        );
        assert_eq!(restarted.last_trace().unwrap()["applied"], true);
        fiber.dispose().await.unwrap();
        let fiber_disposed = fiber.state() == FiberState::Disposed;
        let service_withdrawn = !root
            .runtime_snapshot()
            .services()
            .iter()
            .any(|service| service.service() == "commands" && service.provider() == &fiber.id());
        let disposal_trace = executor.snapshot().last_trace().unwrap().clone();
        assert!(fiber_disposed);
        assert!(service_withdrawn);
        assert_eq!(disposal_trace["packageModuleClosed"], true);
        executor.shutdown().await.unwrap();
        let normal = executor.snapshot();
        assert_eq!(normal.terminal(), V8ActorTerminal::Closed);
        assert_eq!(normal.live_instances(), 0);
        assert_eq!(normal.live_isolate_handles(), 0);
        assert_eq!(normal.unjoined_actor_threads(), 0);

        let interrupted_domain =
            V8CompatibilityDomainId::new("fixture/dsh-dsh-commands-interrupt").unwrap();
        let interrupted = Arc::new(
            V8ActorExecutor::start_compatibility_domain(
                interrupted_domain.clone(),
                V8CompatibilityDomainOptions::default()
                    .with_environment(V8EnvironmentProfile::WebCompat)
                    .with_host_modules(cordis_host_module),
            )
            .unwrap(),
        );
        let gate = interrupted.block_next_activation();
        let spawning = tokio::spawn({
            let interrupted = interrupted.clone();
            let root_url = root_url.clone();
            async move {
                let plugin = ForeignPlugin::new("fixture/dsh-dsh-commands-interrupt", interrupted);
                let prepared = Plugin::prepare(
                    &plugin,
                    V8GuestConfig::package_module_plugin(
                        interrupted_domain,
                        V8PackageModulePlugin::from_filesystem_package(root_url.to_string()),
                    ),
                )
                .unwrap();
                Context::new()
                    .spawn(PreparedPlugin::from_input(plugin, prepared))
                    .await
            }
        });
        gate.wait_entered().await;
        let interrupting = tokio::spawn({
            let executor = interrupted.clone();
            async move { executor.interrupt().await }
        });
        interrupted.wait_interrupt_claimed_for_test().await;
        gate.release();
        interrupting.await.unwrap().unwrap();
        let error = spawning.await.unwrap().unwrap_err().to_string();
        assert!(error.contains("interrupted"), "{error}");
        interrupted.shutdown().await.unwrap();
        let hard_interrupt = interrupted.snapshot();
        assert_eq!(hard_interrupt.terminal(), V8ActorTerminal::Interrupted);
        assert_eq!(hard_interrupt.live_instances(), 0);
        assert_eq!(hard_interrupt.live_isolate_handles(), 0);
        assert_eq!(hard_interrupt.unjoined_actor_threads(), 0);

        let receipt = json!({
            "dsh_commit": "fcc0ad462172522aaf5c93a7b2e01f6b9f0b0159",
            "evidence_sha256": cordis_package::sha256_of(include_bytes!("../../fixtures/dsh/t059-verification.json")).to_hex(),
            "hard_interrupt": {
                "live_instances": hard_interrupt.live_instances(),
                "live_isolate_handles": hard_interrupt.live_isolate_handles(),
                "module_evaluated_before_interrupt": true,
                "terminal": "interrupted",
                "unjoined_actor_threads": hard_interrupt.unjoined_actor_threads(),
            },
            "host_plugin": "@deepseek-ai/dsh-commands",
            "host_plugin_manifest_sha256": cordis_package::sha256_of(&manifest).to_hex(),
            "host_plugin_source_sha256": cordis_package::sha256_of(&source).to_hex(),
            "normal_lifecycle": {
                "applied": initial_trace["applied"],
                "disposed": fiber_disposed && service_withdrawn,
                "evaluated": initial_trace["moduleEvaluated"],
                "live_instances": normal.live_instances(),
                "live_isolate_handles": normal.live_isolate_handles(),
                "prepared": true,
                "restarted": true,
                "service_published": service_published,
                "service_withdrawn": service_withdrawn,
                "terminal": "closed",
                "unjoined_actor_threads": normal.unjoined_actor_threads(),
            },
            "profile": "WebCompat",
            "result": "pass",
        });
        let receipt_path =
            PathBuf::from(std::env::var("CORDIS_DSH_COMMANDS_RECEIPT").expect("DSH commands receipt output path"));
        fs::write(
            receipt_path,
            format!("{}\n", serde_json::to_string_pretty(&receipt).unwrap()),
        )
        .unwrap();
    }
}
