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
//! 2. this module — [`LivePolicy`], the runtime-switchable engine the
//!    shipped stack publishes, and `PermissionPlugin`: the Cordis wiring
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

use std::sync::{Arc, RwLock};

use cordis_core::{Context, Plugin};
use prax_contract::service::PermissionPolicy as PermissionPolicyName;

use crate::policy::Policy;

/// The gate vocabulary for a decision: the executor seam is
/// verdict-shaped; the policy reasons in decisions. One copy, shared by
/// the fixed service and the live policy, so the two cannot drift.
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

/// A fixed policy service (the shape rigs and tests construct): every
/// verdict answers from the one sealed [`Policy`] it was built with.
/// The shipped stack publishes the swappable [`LivePolicy`] instead —
/// this type remains for fixtures that need a policy that cannot
/// change under them.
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
        verdict_for(self.policy.decide(tool))
    }
}

/// The same policy through the self-gated tools' contract seam: a tool
/// that carries its own guard chain decides, seals, and rechecks through
/// `VerdictPolicy` and never names this crate. The argument-aware
/// `decide_call` keeps its trait default — a fixed policy has no
/// argument-level overrides.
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
        verdict_for(self.policy.ceiling(&parent, &child))
    }
}

/// The live permission policy: the sealed [`Policy`] the shipped stack
/// publishes, replaceable at runtime ([`LivePolicy::swap`] — the mode
/// switch the boot wires to `POST /v1/mode`) and argument-aware through
/// the command-prefix allowlist ([`VerdictPolicy::decide_call`]).
pub struct LivePolicy {
    /// The current sealed policy. A read takes the lock once to clone
    /// the `Arc` and decides lock-free; a swap publishes a fresh `Arc`.
    policy: RwLock<Arc<Policy>>,
    /// Command prefixes whose calls skip the human ask where the policy
    /// would ask one. Boot-configured (`prax.toml [policy.allow]
    /// command_prefixes`), fixed for the process lifetime.
    command_prefixes: Box<[String]>,
}

impl std::fmt::Debug for LivePolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LivePolicy")
            .field("rules", &self.current().rule_count())
            .field("command_prefixes", &self.command_prefixes.len())
            .finish_non_exhaustive()
    }
}

impl cordis_core::Service for LivePolicy {
    const NAME: &'static str = <PermissionPolicyName as cordis_core::Service>::NAME;
}

impl LivePolicy {
    /// Publish `policy` as the live one, with no allowlisted prefixes.
    #[must_use]
    pub fn new(policy: Policy) -> Self {
        Self::with_command_prefixes(policy, Vec::new())
    }

    /// The same, with the command-prefix allowlist: a call whose
    /// argument summary starts with one of `command_prefixes` (verbatim
    /// `starts_with`, config order) is allowed outright where the
    /// policy would ask. A deny is never widened; prefixes are meant
    /// for command lines, so a trailing space is part of the match
    /// (`"git "` covers `git status`, not `gitignore …`).
    #[must_use]
    pub fn with_command_prefixes(policy: Policy, command_prefixes: Vec<String>) -> Self {
        Self {
            policy: RwLock::new(Arc::new(policy)),
            command_prefixes: command_prefixes.into_boxed_slice(),
        }
    }

    /// Replace the live policy (the runtime mode switch). Seals made
    /// against the previous policy stop being current from the swap on
    /// — the revision changes — so the dispatch-time revalidation
    /// refuses anything checked before it. One honest boundary: the
    /// check and the seal inside one call's guard chain are two
    /// lock-free reads, so a swap landing exactly between them lets
    /// that one already-made decision seal under the new revision;
    /// any later swap is caught normally.
    ///
    /// # Panics
    ///
    /// Panics if the live-policy lock is poisoned.
    pub fn swap(&self, policy: Policy) {
        *self.policy.write().expect("live-policy lock poisoned") = Arc::new(policy);
    }

    /// The current sealed policy (an `Arc` clone — the lock is held for
    /// the clone only, so reads stay cheap under concurrent swaps).
    ///
    /// # Panics
    ///
    /// Panics if the live-policy lock is poisoned.
    #[must_use]
    pub fn current(&self) -> Arc<Policy> {
        self.policy
            .read()
            .expect("live-policy lock poisoned")
            .clone()
    }

    /// Whether the argument summary starts with an allowlisted prefix
    /// (first match in config order).
    #[must_use]
    fn command_allowlisted(&self, args_summary: &str) -> bool {
        self.command_prefixes
            .iter()
            .any(|prefix| args_summary.starts_with(prefix.as_str()))
    }
}

/// The live policy through the executor's contract seam: the same gate
/// vocabulary as the fixed service, answered from whatever policy is
/// live at the moment of the call.
impl prax_contract::tool::PolicyGate for LivePolicy {
    fn gate(&self, tool: &prax_contract::tool::NamespacedName) -> prax_contract::tool::GateVerdict {
        verdict_for(self.current().decide(tool))
    }
}

/// The live policy through the self-gated tools' contract seam, plus
/// the argument-aware leg: where the policy would ask and the call's
/// argument summary starts with an allowlisted command prefix, the call
/// is allowed outright. A deny is never widened and an outright allow
/// stays one — the allowlist only ever skips an ask.
impl prax_contract::tool::VerdictPolicy for LivePolicy {
    fn decide(&self, tool: &prax_contract::tool::NamespacedName) -> crate::policy::Decision {
        self.current().decide(tool)
    }

    fn decide_call(
        &self,
        tool: &prax_contract::tool::NamespacedName,
        args_summary: &str,
    ) -> crate::policy::Decision {
        let decision = self.current().decide(tool);
        if matches!(decision, crate::policy::Decision::Ask { .. })
            && self.command_allowlisted(args_summary)
        {
            return crate::policy::Decision::Allow;
        }
        decision
    }

    fn seal(&self, decision: crate::policy::Decision) -> crate::policy::SealedDecision {
        self.current().seal(decision)
    }

    fn still_current(&self, sealed: &crate::policy::SealedDecision) -> bool {
        self.current().still_current(sealed)
    }
}

/// The delegation ceiling over the live policy. Mixing two reads (a
/// swap mid-ceiling) can only land on the MORE restrictive of the two
/// snapshots — the ceiling takes the more restrictive decision, so the
/// invariant "a child never gets more than its parent" holds in the
/// safe direction under any interleaving.
impl prax_contract::tool::ChildCeiling for LivePolicy {
    fn ceiling(
        &self,
        tool: &prax_contract::tool::NamespacedName,
    ) -> prax_contract::tool::GateVerdict {
        let parent = self.current().decide(tool);
        let child = self.current().decide(tool);
        verdict_for(self.current().ceiling(&parent, &child))
    }
}

/// Failure while publishing the service.
#[derive(Debug, thiserror::Error)]
#[error("permission plugin failed: {0}")]
pub struct PermissionPluginError(pub String);

/// Cordis plugin publishing the live policy (composed by the host from
/// the trusted profile and the operator's `prax.toml [policy]` rows;
/// runtime MODE switching is the one sanctioned mutation — the host
/// swaps through [`LivePolicy::swap`] — rule editing stays absent).
#[derive(Debug, Clone)]
pub struct PermissionPlugin {
    policy: Arc<LivePolicy>,
}

/// Prepared input: the live policy every seam will share.
#[derive(Debug)]
pub struct PermissionInput {
    policy: Arc<LivePolicy>,
}

impl PermissionPlugin {
    /// Publish `policy` as the live policy, no allowlisted commands.
    #[must_use]
    pub fn new(policy: Policy) -> Self {
        Self::new_with_command_prefixes(policy, Vec::new())
    }

    /// The same, with the boot's command-prefix allowlist (see
    /// [`LivePolicy::with_command_prefixes`]).
    #[must_use]
    pub fn new_with_command_prefixes(policy: Policy, command_prefixes: Vec<String>) -> Self {
        Self {
            policy: Arc::new(LivePolicy::with_command_prefixes(policy, command_prefixes)),
        }
    }

    /// The live policy handle. The host clones this BEFORE boot to wire
    /// the gateway's mode switch: swapping it switches every seam the
    /// plugin publishes, because they all share this one instance.
    #[must_use]
    pub fn live_policy(&self) -> Arc<LivePolicy> {
        Arc::clone(&self.policy)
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
        // ONE live instance behind every seam: the concrete service
        // slot, the executor's gate, the self-gated tools' verdict
        // policy, and the delegation ceiling — a runtime mode swap
        // reaches all of them through this single `Arc`.
        let live = Arc::clone(&input.policy);
        let _publication = ctx
            .provide(Arc::clone(&live))
            .map_err(|error| PermissionPluginError(error.to_string()))?;
        // The executor-facing seam: the tool executor resolves THIS slot
        // (optional) so every dispatched call passes the policy boundary
        // without the executor depending on this crate.
        let gate_dyn = Arc::clone(&live);
        let gate_dyn: Arc<dyn prax_contract::tool::PolicyGate> = gate_dyn;
        let gate = prax_contract::tool::PolicyGateService { gate: gate_dyn };
        let _gate_publication = ctx
            .provide(Arc::new(gate))
            .map_err(|error| PermissionPluginError(error.to_string()))?;
        // The self-gated tools' seam (`prax/verdict-policy`) sits beside
        // the concrete service exactly like the gate: the built-in
        // command tool resolves `VerdictPolicySlot` and sees only the
        // trait. Move-and-coerce: `Arc::clone` would infer T before the
        // unsizing coercion and fail to typecheck.
        let verdicts = Arc::clone(&live);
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
        let ceilings = Arc::clone(&live);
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
    use crate::policy::{Decision, Effect, Rule};
    use prax_contract::service::ChildCeilingBridge;
    use prax_contract::tool::{GateVerdict, NamespacedName};

    fn tool(namespace: &str, name: &str) -> NamespacedName {
        NamespacedName {
            namespace: namespace.to_owned(),
            name: name.to_owned(),
        }
    }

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
        let delegation = tool("tool-subagent", "task");
        assert!(
            matches!(slot.ceiling.ceiling(&delegation), GateVerdict::Deny { .. }),
            "deny-by-default refuses delegation through the seam"
        );
    }

    /// RED (p0a): the published policy was Arc-immutable — a runtime
    /// mode switch could not exist. The live policy must flip verdicts
    /// on a swap, carry the new posture's own reasons, follow the swap
    /// through the executor gate seam, invalidate seals made before it,
    /// and flip back.
    #[test]
    fn mode_switch_changes_verdicts_at_runtime() {
        use prax_contract::tool::{PolicyGate, VerdictPolicy};
        let live = LivePolicy::new(Policy::from_rules(
            vec![Rule::exact("builtin/write", Effect::Ask)],
            Effect::Deny,
        ));
        let write = tool("builtin", "write");
        assert!(
            matches!(live.decide(&write), Decision::Ask { .. }),
            "the shipped posture asks for the write"
        );
        let stale = live.current().seal(live.decide(&write));

        live.swap(Policy::from_rules(
            vec![
                Rule::exact("builtin/write", Effect::Deny)
                    .with_reason("plan mode: read-only until the plan is approved"),
            ],
            Effect::Deny,
        ));
        match live.decide(&write) {
            Decision::Deny { reason } => assert!(
                reason.contains("plan mode"),
                "the plan posture refuses with its own reason: {reason}"
            ),
            other => panic!("plan mode must refuse the write: {other:?}"),
        }
        assert!(
            matches!(PolicyGate::gate(&live, &write), GateVerdict::Deny { .. }),
            "the executor gate seam follows the swap"
        );
        assert!(
            !VerdictPolicy::still_current(&live, &stale),
            "a seal made before the swap is no longer current"
        );

        live.swap(Policy::from_rules(
            vec![Rule::exact("builtin/write", Effect::Ask)],
            Effect::Deny,
        ));
        assert!(
            matches!(live.decide(&write), Decision::Ask { .. }),
            "swapping back restores the original verdict"
        );
    }

    /// RED (p0a): `decide_call` did not exist. The allowlist widens an
    /// Ask into an Allow for allowlisted command prefixes — and never
    /// widens a Deny, and never fires without a configured list.
    #[test]
    fn the_command_prefix_allowlist_skips_only_the_ask() {
        use prax_contract::tool::VerdictPolicy;
        let run = tool("builtin", "run");
        let live = LivePolicy::with_command_prefixes(
            Policy::from_rules(vec![Rule::exact("builtin/run", Effect::Ask)], Effect::Deny),
            vec!["echo ".to_owned(), "cargo ".to_owned()],
        );
        assert!(
            matches!(live.decide_call(&run, "echo hi"), Decision::Allow),
            "an allowlisted prefix runs ask-free"
        );
        assert!(
            matches!(live.decide_call(&run, "rm -rf /"), Decision::Ask { .. }),
            "a command outside the allowlist still asks"
        );

        let plan = LivePolicy::with_command_prefixes(
            Policy::from_rules(
                vec![
                    Rule::exact("builtin/run", Effect::Deny)
                        .with_reason("plan mode: read-only until the plan is approved"),
                ],
                Effect::Deny,
            ),
            vec!["echo ".to_owned()],
        );
        assert!(
            matches!(plan.decide_call(&run, "echo hi"), Decision::Deny { .. }),
            "an allowlist never widens a deny"
        );

        let unallowlisted = LivePolicy::new(Policy::from_rules(
            vec![Rule::exact("builtin/run", Effect::Ask)],
            Effect::Deny,
        ));
        assert!(
            matches!(
                unallowlisted.decide_call(&run, "echo hi"),
                Decision::Ask { .. }
            ),
            "no allowlist configured: the ask stands"
        );
    }
}
