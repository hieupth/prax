//! prax-permission-policy — allow / ask / deny for exact tool calls.
//!
//! # What this crate is
//!
//! The permission plugin: every tool call is checked against an ordered
//! rule list before dispatch, and again at dispatch time (the decision
//! carries a fingerprint, so a policy change between "checked" and
//! "dispatched" is caught instead of silently waved through). The default
//! is **deny**: an unknown tool, a malformed call, or no matching rule
//! never becomes an implicit allow.
//!
//! Two properties the tests pin down:
//!
//! - **first match wins** — rules are evaluated in order, like a firewall
//!   list; put specific exceptions before broad grants;
//! - **children never get more than their parent** — delegating an agent
//!   intersects the child's policy with the parent's effective decision
//!   ([`Policy::ceiling`]), so a subagent cannot unlock what its parent
//!   was denied.
//!
//! # Reading order
//!
//! 1. `policy` — `Decision`, `Rule`, `Policy::decide`, `Policy::ceiling`
//! 2. this module — `PermissionPlugin`: Cordis wiring publishing the
//!    policy as the `prax/permission-policy` service
//!
//! # Quick tour
//!
//! ```
//! use prax_contract::tool::NamespacedName;
//! use prax_permission_policy::policy::{Decision, Effect, Policy, Rule};
//!
//! let policy = Policy::from_rules(
//!     vec![
//!         Rule::exact("builtin/read", Effect::Allow),
//!         Rule::exact("builtin/run", Effect::Ask),
//!     ],
//!     Effect::Deny,
//! );
//!
//! let read = policy.decide(&NamespacedName { namespace: "builtin".into(), name: "read".into() });
//! assert!(matches!(read, Decision::Allow));
//! let run = policy.decide(&NamespacedName { namespace: "builtin".into(), name: "run".into() });
//! assert!(matches!(run, Decision::Ask { .. }));
//! let unknown = policy.decide(&NamespacedName { namespace: "mcp".into(), name: "anything".into() });
//! assert!(matches!(unknown, Decision::Deny { .. }), "default is deny");
//! ```
//!
//! # How to check this crate
//!
//! ```text
//! cargo test -p prax-permission-policy
//! cargo clippy -p prax-permission-policy --all-targets -- -D warnings
//! ```

pub mod policy;

use std::sync::Arc;

use cordis_core::{Context, Plugin};
use prax_contract::service::PermissionPolicy as PermissionPolicyName;

use crate::policy::Policy;

/// The published policy value (`prax/permission-policy`). Consumers ask
/// it to [`decide`](Policy::decide) each call and re-check the
/// fingerprint at dispatch.
pub struct PermissionPolicyService {
    /// The sealed policy.
    pub policy: Arc<Policy>,
}

impl std::fmt::Debug for PermissionPolicyService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PermissionPolicyService")
            .field("rules", &self.policy.rule_count())
            .finish_non_exhaustive()
    }
}

impl cordis_core::Service for PermissionPolicyService {
    const NAME: &'static str = <PermissionPolicyName as cordis_core::Service>::NAME;
}

/// The same policy seen through the executor's contract seam: every
/// dispatched call passes this gate BEFORE its tool runs, so a tool
/// without its own guard chain is still policy-bounded.
impl prax_contract::tool::PolicyGate for PermissionPolicyService {
    fn gate(&self, tool: &prax_contract::tool::NamespacedName) -> prax_contract::tool::GateVerdict {
        Self::verdict_for(self.policy.decide(tool))
    }
}

/// The same policy through the self-gated tools' contract seam: a tool
/// that carries its own guard chain decides, seals, and rechecks through
/// `VerdictPolicy` and never names this crate.
impl prax_contract::tool::VerdictPolicy for PermissionPolicyService {
    fn decide(&self, tool: &prax_contract::tool::NamespacedName) -> crate::policy::Decision {
        self.policy.decide(tool)
    }

    fn seal(&self, decision: crate::policy::Decision) -> crate::policy::SealedDecision {
        self.policy.seal(decision)
    }

    fn still_current(&self, sealed: &crate::policy::SealedDecision) -> bool {
        self.policy.still_current(sealed)
    }
}

impl PermissionPolicyService {
    /// The gate vocabulary for a decision: the executor seam is
    /// verdict-shaped; the policy reasons in decisions.
    fn verdict_for(decision: crate::policy::Decision) -> prax_contract::tool::GateVerdict {
        use prax_contract::tool::GateVerdict;
        match decision {
            crate::policy::Decision::Allow => GateVerdict::Allow,
            crate::policy::Decision::Ask { .. } => GateVerdict::Ask,
            crate::policy::Decision::Deny { reason } => GateVerdict::Deny { reason },
            // The decision vocabulary is contract-owned and open; a kind
            // this gate does not know refuses closed — the policy's
            // whole posture.
            _ => GateVerdict::Deny {
                reason: "policy verdict of an unknown kind".to_owned(),
            },
        }
    }
}

/// The child ceiling through the CONTRACT seam: the child's effective
/// decision is its own and its parent's intersected
/// ([`Policy::ceiling`]) — a child never gets more than its parent.
/// The child policy is the same sealed policy today, so the
/// intersection lands as the parent's own decision; the call stays
/// because the invariant must hold by construction, not by the
/// accident of one shared `Arc`.
impl prax_contract::tool::ChildCeiling for PermissionPolicyService {
    fn ceiling(
        &self,
        tool: &prax_contract::tool::NamespacedName,
    ) -> prax_contract::tool::GateVerdict {
        let parent = self.policy.decide(tool);
        let child = self.policy.decide(tool);
        Self::verdict_for(self.policy.ceiling(&parent, &child))
    }
}

/// Failure while publishing the service.
#[derive(Debug, thiserror::Error)]
#[error("permission plugin failed: {0}")]
pub struct PermissionPluginError(pub String);

/// Cordis plugin publishing a fixed policy (composed by the host from the
/// trusted profile; runtime policy editing is deliberately absent).
#[derive(Debug, Clone)]
pub struct PermissionPlugin {
    policy: Arc<Policy>,
}

/// Prepared input: the sealed policy.
pub struct PermissionInput {
    policy: Arc<Policy>,
}

impl std::fmt::Debug for PermissionInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PermissionInput").finish_non_exhaustive()
    }
}

impl PermissionPlugin {
    /// Publish `policy`.
    #[must_use]
    pub fn new(policy: Policy) -> Self {
        Self {
            policy: Arc::new(policy),
        }
    }
}

impl Plugin for PermissionPlugin {
    type Config = ();
    type Input = PermissionInput;
    type PrepareError = std::convert::Infallible;
    type ApplyError = PermissionPluginError;

    fn prepare(&self, (): ()) -> Result<PermissionInput, std::convert::Infallible> {
        Ok(PermissionInput {
            policy: Arc::clone(&self.policy),
        })
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "Cordis `Plugin::apply` is async; publication is synchronous"
    )]
    async fn apply(&self, ctx: Context, input: &PermissionInput) -> Result<(), Self::ApplyError> {
        let service = PermissionPolicyService {
            policy: Arc::clone(&input.policy),
        };
        let _publication = ctx
            .provide(Arc::new(service))
            .map_err(|error| PermissionPluginError(error.to_string()))?;
        // The executor-facing seam: the tool executor resolves THIS slot
        // (optional) so every dispatched call passes the policy boundary
        // without the executor depending on this crate.
        let gate = prax_contract::tool::PolicyGateService {
            gate: Arc::new(PermissionPolicyService {
                policy: Arc::clone(&input.policy),
            }),
        };
        let _gate_publication = ctx
            .provide(Arc::new(gate))
            .map_err(|error| PermissionPluginError(error.to_string()))?;
        // The self-gated tools' seam (`prax/verdict-policy`) sits beside
        // the concrete service exactly like the gate: the built-in
        // command tool resolves `VerdictPolicySlot` and sees only the
        // trait. Move-and-coerce: `Arc::clone` would infer T before the
        // unsizing coercion and fail to typecheck.
        let verdicts = Arc::new(PermissionPolicyService {
            policy: Arc::clone(&input.policy),
        });
        let verdicts: Arc<dyn prax_contract::tool::VerdictPolicy> = verdicts;
        let _verdict_publication = ctx
            .provide(Arc::new(prax_contract::tool::VerdictPolicySlot {
                policy: verdicts,
            }))
            .map_err(|error| PermissionPluginError(error.to_string()))?;
        // The delegation seam (`prax/child-ceiling`) sits beside the
        // concrete service exactly like the gate and the verdict slot:
        // the composition root resolves `ChildCeilingSlot` and wires the
        // orchestration ceiling, so a replacement policy engine
        // implementing the contract traits boots through
        // `plugin_override`. Move-and-coerce, as above.
        let ceilings = Arc::new(PermissionPolicyService {
            policy: Arc::clone(&input.policy),
        });
        let ceilings: Arc<dyn prax_contract::tool::ChildCeiling> = ceilings;
        let _ceiling_publication = ctx
            .provide(Arc::new(prax_contract::tool::ChildCeilingSlot {
                ceiling: ceilings,
            }))
            .map_err(|error| PermissionPluginError(error.to_string()))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::Effect;
    use prax_contract::service::ChildCeilingBridge;
    use prax_contract::tool::{GateVerdict, NamespacedName};

    #[test]
    fn the_shipped_policy_answers_the_child_ceiling_seam() {
        // The seam the composition root wires (`prax/child-ceiling`):
        // the shipped policy satisfies it through the slot, and a
        // deny-by-default policy refuses delegation through it.
        let slot = prax_contract::tool::ChildCeilingSlot {
            ceiling: Arc::new(PermissionPolicyService {
                policy: Arc::new(Policy::from_rules(Vec::new(), Effect::Deny)),
            }),
        };
        assert_eq!(
            <prax_contract::tool::ChildCeilingSlot as cordis_core::Service>::NAME,
            <ChildCeilingBridge as cordis_core::Service>::NAME,
            "the slot publishes under the catalogue's rendezvous name"
        );
        let delegation = NamespacedName {
            namespace: "tool-subagent".to_owned(),
            name: "task".to_owned(),
        };
        assert!(
            matches!(slot.ceiling.ceiling(&delegation), GateVerdict::Deny { .. }),
            "deny-by-default refuses delegation through the seam"
        );
    }
}
