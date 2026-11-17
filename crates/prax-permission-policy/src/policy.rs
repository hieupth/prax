//! The permission engine: ordered rules, deny-by-default, child ceilings,
//! and dispatch-time revalidation fingerprints.

use prax_contract::tool::NamespacedName;

/// What the policy says about one call.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Decision {
    /// Dispatch without asking anyone.
    Allow,
    /// A human must approve this exact call first; the reason is shown to
    /// the approver.
    Ask {
        /// Why approval is required.
        reason: String,
    },
    /// Never dispatch this.
    Deny {
        /// Why the call is denied.
        reason: String,
    },
}

impl Decision {
    /// How restrictive the decision is (higher = tighter). Used for child
    /// ceilings: a child's effective decision is the *more* restrictive of
    /// the two.
    #[must_use]
    pub fn restrictiveness(&self) -> u8 {
        match self {
            Self::Allow => 0,
            Self::Ask { .. } => 1,
            Self::Deny { .. } => 2,
        }
    }
}

/// What a matching rule does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Effect {
    /// See [`Decision::Allow`].
    Allow,
    /// See [`Decision::Ask`].
    Ask,
    /// See [`Decision::Deny`].
    Deny,
}

/// One rule: a tool target and an effect. Targets are `"namespace/name"`
/// exactly, `"namespace/*"` for a whole namespace, or `"*"` for everything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule {
    /// Which tool this rule matches.
    pub target: String,
    /// What happens when it matches.
    pub effect: Effect,
}

impl Rule {
    /// A rule matching exactly one tool, written `"namespace/name"`.
    #[must_use]
    pub fn exact(tool: &str, effect: Effect) -> Self {
        Self {
            target: tool.to_owned(),
            effect,
        }
    }

    fn matches(&self, tool: &NamespacedName) -> bool {
        if self.target == "*" {
            return true;
        }
        if let Some(namespace) = self.target.strip_suffix("/*") {
            return namespace == tool.namespace;
        }
        self.target == format!("{tool}")
    }
}

/// A sealed, ordered rule list with a default effect (deny unless the
/// operator explicitly opens the floodgates).
#[derive(Debug, Clone)]
pub struct Policy {
    rules: Vec<Rule>,
    default_effect: Effect,
    /// Bumped on every construction; decisions fingerprint it so
    /// checked-then-dispatched pairs can detect a policy swap.
    revision: u64,
}

impl Policy {
    /// A policy from ordered rules and a default effect for unmatched
    /// calls.
    #[must_use]
    pub fn from_rules(rules: Vec<Rule>, default_effect: Effect) -> Self {
        static NEXT_REVISION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        Self {
            rules,
            default_effect,
            revision: NEXT_REVISION.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        }
    }

    /// The classic read-only preset: file reads and searches allowed,
    /// everything else denied.
    #[must_use]
    pub fn read_only() -> Self {
        Self::from_rules(
            vec![
                Rule::exact("tool-files/read", Effect::Allow),
                Rule::exact("tool-files/search", Effect::Allow),
            ],
            Effect::Deny,
        )
    }

    /// The working preset: reads and writes inside the workspace allowed,
    /// shell execution asks, everything else denied.
    #[must_use]
    pub fn workspace_write() -> Self {
        Self::from_rules(
            vec![
                Rule::exact("tool-files/read", Effect::Allow),
                Rule::exact("tool-files/search", Effect::Allow),
                Rule::exact("tool-files/write", Effect::Allow),
                Rule::exact("tool-files/edit", Effect::Allow),
                Rule::exact("tool-shell/bash", Effect::Ask),
            ],
            Effect::Deny,
        )
    }

    /// The operator-explicit dangerous preset. Only for trusted local
    /// development; a profile that mounts it must say so loudly.
    #[must_use]
    pub fn danger_full_access() -> Self {
        Self::from_rules(vec![Rule::exact("*", Effect::Allow)], Effect::Deny)
    }

    /// How many rules are installed (for status display).
    #[must_use]
    pub fn rule_count(&self) -> usize {
        self.rules.len()
    }

    /// The policy revision; changes whenever a different policy is built.
    #[must_use]
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Decide for one tool call. First matching rule wins; no match falls
    /// to the default effect (deny in every shipped preset).
    #[must_use]
    pub fn decide(&self, tool: &NamespacedName) -> Decision {
        for rule in &self.rules {
            if rule.matches(tool) {
                return Self::decision_for(rule, tool);
            }
        }
        Self::decision_for(
            &Rule {
                target: String::new(),
                effect: self.default_effect,
            },
            tool,
        )
    }

    fn decision_for(rule: &Rule, tool: &NamespacedName) -> Decision {
        match rule.effect {
            Effect::Allow => Decision::Allow,
            Effect::Ask => Decision::Ask {
                reason: format!("`{tool}` requires approval"),
            },
            Effect::Deny => Decision::Deny {
                reason: format!("`{tool}` is denied by policy"),
            },
        }
    }

    /// The child ceiling: a delegated agent's effective decision is the
    /// *more* restrictive of the parent's and the child's own. A child
    /// can never turn a parent's Ask into an Allow, or a Deny into
    /// anything.
    #[must_use]
    pub fn ceiling(&self, parent: &Decision, child: &Decision) -> Decision {
        if parent.restrictiveness() >= child.restrictiveness() {
            parent.clone()
        } else {
            child.clone()
        }
    }

    /// Whether a decision made earlier against *this* policy is still
    /// valid — i.e. the policy object is the same revision. Executors call
    /// this right before dispatch to catch policy swaps between check and
    /// dispatch.
    #[must_use]
    pub fn still_current(&self, decision: &SealedDecision) -> bool {
        decision.policy_revision == self.revision && decision.rule_count == self.rules.len()
    }

    /// Seal a decision for later revalidation.
    #[must_use]
    pub fn seal(&self, decision: Decision) -> SealedDecision {
        SealedDecision {
            decision,
            policy_revision: self.revision,
            rule_count: self.rules.len(),
        }
    }
}

/// A decision plus the fingerprint of the policy that produced it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SealedDecision {
    /// The decision itself.
    pub decision: Decision,
    /// Revision of the policy at decision time.
    pub policy_revision: u64,
    /// Rule count of the policy at decision time.
    pub rule_count: usize,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(namespace: &str, name: &str) -> NamespacedName {
        NamespacedName {
            namespace: namespace.to_owned(),
            name: name.to_owned(),
        }
    }

    #[test]
    fn first_match_wins_and_default_is_deny() {
        let policy = Policy::from_rules(
            vec![
                Rule::exact("tool-shell/bash", Effect::Deny),
                Rule::exact("*", Effect::Allow),
            ],
            Effect::Deny,
        );
        assert!(matches!(
            policy.decide(&tool("tool-shell", "bash")),
            Decision::Deny { .. }
        ));
        assert!(matches!(
            policy.decide(&tool("tool-files", "read")),
            Decision::Allow
        ));
    }

    #[test]
    fn namespace_wildcard_matches_only_that_namespace() {
        let policy = Policy::from_rules(
            vec![Rule {
                target: "tool-files/*".to_owned(),
                effect: Effect::Allow,
            }],
            Effect::Deny,
        );
        assert!(matches!(
            policy.decide(&tool("tool-files", "edit")),
            Decision::Allow
        ));
        assert!(matches!(
            policy.decide(&tool("tool-shell", "bash")),
            Decision::Deny { .. }
        ));
    }

    #[test]
    fn child_ceiling_never_widens() {
        let policy = Policy::workspace_write();
        let parent = policy.decide(&tool("tool-shell", "bash")); // Ask
        let permissive_child = Decision::Allow;
        assert!(
            matches!(
                policy.ceiling(&parent, &permissive_child),
                Decision::Ask { .. }
            ),
            "child cannot unlock a parent Ask"
        );
        let denied = Decision::Deny {
            reason: String::new(),
        };
        assert!(
            matches!(
                policy.ceiling(&denied, &permissive_child),
                Decision::Deny { .. }
            ),
            "child cannot unlock a parent Deny"
        );
    }

    #[test]
    fn sealed_decision_detects_policy_swap() {
        let first = Policy::workspace_write();
        let sealed = first.seal(first.decide(&tool("tool-files", "read")));
        assert!(first.still_current(&sealed));
        let second = Policy::danger_full_access();
        assert!(
            !second.still_current(&sealed),
            "a different policy must invalidate earlier decisions"
        );
    }
}
