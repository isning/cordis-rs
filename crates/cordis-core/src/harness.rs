//! Core-owned terminal transaction for one consumer-delivered Fiber roster.

use std::collections::HashSet;
use std::panic::AssertUnwindSafe;

use futures::FutureExt;

use crate::effect::EffectFailureKind;
use crate::fiber::GenerationId;
use crate::{FiberHandle, FiberId, FiberState, RuntimeDomainIdentity, RuntimeDomainShutdown};

/// One exact member of a consumer roster frozen for shutdown.
#[doc(hidden)]
pub struct HarnessMember {
    key: usize,
    fiber: FiberHandle,
}

impl HarnessMember {
    #[doc(hidden)]
    pub fn new(key: usize, fiber: FiberHandle) -> Self {
        Self { key, fiber }
    }
}

impl FiberHandle {
    /// Return the authority shared by this Fiber's executor domain.
    #[doc(hidden)]
    pub fn executor_domain(&self) -> Option<RuntimeDomainShutdown> {
        self.fiber.runtime_domain_shutdown()
    }

    /// Capture the exact generation and executor domain before Harness shutdown.
    #[doc(hidden)]
    pub fn harness_identity(&self) -> (HarnessGenerationIdentity, Option<RuntimeDomainIdentity>) {
        let generation = {
            let _gate = self.fiber.service_mutation_gate.lock();
            HarnessGenerationIdentity(self.fiber.generation_while_gated())
        };
        let domain = self
            .fiber
            .runtime_domain_shutdown()
            .map(|domain| domain.identity());
        (generation, domain)
    }
}

impl crate::context::ForeignContextCapability {
    /// Correlate this exact admitted generation with a Harness shutdown receipt.
    #[doc(hidden)]
    pub fn harness_generation(
        &self,
    ) -> Result<HarnessGenerationIdentity, crate::context::StaleForeignGeneration> {
        let (_, generation) = self.generation_parts()?;
        Ok(HarnessGenerationIdentity(generation))
    }
}

/// Move-only Core transaction over one frozen multi-Fiber roster.
#[doc(hidden)]
pub struct HarnessShutdown {
    members: Vec<HarnessMember>,
    domains: Vec<RuntimeDomainShutdown>,
}

impl HarnessShutdown {
    #[doc(hidden)]
    pub fn new(members: Vec<HarnessMember>, domains: Vec<RuntimeDomainShutdown>) -> Self {
        Self { members, domains }
    }

    /// Commit framework-owned reverse-order teardown and await its receipt.
    #[doc(hidden)]
    pub async fn run(self) -> HarnessShutdownReceipt {
        let (sender, receiver) = tokio::sync::oneshot::channel();
        crate::effect::spawn_completion(async move {
            let receipt = self.run_owned().await;
            let _ = sender.send(receipt);
        });
        receiver
            .await
            .expect("Harness shutdown completion retains its receipt sender")
    }

    async fn run_owned(self) -> HarnessShutdownReceipt {
        // Freeze every exact generation gate before publishing any claim. An
        // admission observer therefore sees either the old open roster or the
        // complete closed roster, never a drain-started prefix.
        let root = self
            .members
            .first()
            .and_then(|member| member.fiber.fiber.runtime_root());
        debug_assert!(self.members.iter().all(|member| {
            match (&root, member.fiber.fiber.runtime_root()) {
                (Some(expected), Some(actual)) => std::sync::Arc::ptr_eq(expected, &actual),
                (None, None) => true,
                _ => false,
            }
        }));
        let roster_gate = root.as_ref().map(|root| root.harness_terminal_gate.lock());
        let mut gate_order: Vec<_> = self.members.iter().map(|member| &member.fiber).collect();
        gate_order.sort_by_key(|fiber| std::sync::Arc::as_ptr(&fiber.fiber) as usize);
        let gates: Vec<_> = gate_order
            .iter()
            .map(|fiber| fiber.fiber.service_mutation_gate.lock())
            .collect();
        let claims: Vec<_> = self
            .members
            .iter()
            .map(|member| {
                let generation =
                    HarnessGenerationIdentity(member.fiber.fiber.generation_while_gated());
                let joined = member.fiber.fiber.claim_terminal_while_gated();
                (member.key, member.fiber.clone(), generation, !joined)
            })
            .collect();
        drop(gates);
        drop(roster_gate);

        let mut receipt = HarnessShutdownReceipt::default();
        for (key, fiber, generation, owner) in claims.into_iter().rev() {
            fiber.fiber.complete_harness_terminal(owner).await;
            receipt.members.push(HarnessMemberReceipt {
                key,
                fiber: fiber.id(),
                generation,
                claim: if owner {
                    HarnessTerminalClaim::Won
                } else {
                    HarnessTerminalClaim::Joined
                },
                final_state: fiber.state(),
                cleanup: fiber
                    .fiber
                    .terminal_cleanup_failures()
                    .into_iter()
                    .map(|failure| HarnessCleanupFailure {
                        kind: failure.kind,
                        diagnostic: failure.diagnostic,
                    })
                    .collect(),
            });
        }

        let mut seen = HashSet::new();
        for domain in self.domains.into_iter().rev() {
            if !seen.insert(domain.identity()) {
                continue;
            }
            let outcome = match AssertUnwindSafe(domain.shutdown()).catch_unwind().await {
                Ok(crate::plugin::RuntimeDomainRetirement::Shutdown) => {
                    HarnessDomainOutcome::Shutdown
                }
                Ok(crate::plugin::RuntimeDomainRetirement::Retained { members }) => {
                    HarnessDomainOutcome::Retained { members }
                }
                Ok(crate::plugin::RuntimeDomainRetirement::Failed { diagnostic }) => {
                    HarnessDomainOutcome::Failed { diagnostic }
                }
                Ok(crate::plugin::RuntimeDomainRetirement::Panicked { diagnostic }) => {
                    HarnessDomainOutcome::Panicked { diagnostic }
                }
                Err(payload) => HarnessDomainOutcome::Panicked {
                    diagnostic: panic_diagnostic(payload),
                },
            };
            receipt.domains.push(HarnessDomainReceipt {
                identity: domain.identity(),
                outcome,
            });
        }
        receipt
    }
}

fn panic_diagnostic(payload: Box<dyn std::any::Any + Send>) -> String {
    match payload.downcast::<String>() {
        Ok(message) => *message,
        Err(payload) => match payload.downcast::<&'static str>() {
            Ok(message) => (*message).to_owned(),
            Err(_) => "non-string panic payload".to_owned(),
        },
    }
}

/// Structured completion of a Core-owned Harness transaction.
#[doc(hidden)]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct HarnessShutdownReceipt {
    pub members: Vec<HarnessMemberReceipt>,
    pub domains: Vec<HarnessDomainReceipt>,
}

#[doc(hidden)]
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct HarnessMemberReceipt {
    pub key: usize,
    pub fiber: FiberId,
    pub generation: HarnessGenerationIdentity,
    pub claim: HarnessTerminalClaim,
    pub final_state: FiberState,
    pub cleanup: Vec<HarnessCleanupFailure>,
}

/// Opaque exact generation capability reserved by the Harness transaction.
#[doc(hidden)]
#[derive(Clone, PartialEq, Eq)]
pub struct HarnessGenerationIdentity(GenerationId);

impl std::fmt::Debug for HarnessGenerationIdentity {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("HarnessGenerationIdentity(..)")
    }
}

#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HarnessTerminalClaim {
    Won,
    Joined,
}

#[doc(hidden)]
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct HarnessCleanupFailure {
    pub kind: EffectFailureKind,
    pub diagnostic: String,
}

#[doc(hidden)]
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct HarnessDomainReceipt {
    pub identity: RuntimeDomainIdentity,
    pub outcome: HarnessDomainOutcome,
}

#[doc(hidden)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HarnessDomainOutcome {
    Shutdown,
    Retained { members: usize },
    Failed { diagnostic: String },
    Panicked { diagnostic: String },
}
