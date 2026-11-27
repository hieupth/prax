//! The permission engine: ordered rules, deny-by-default, child ceilings,
//! and dispatch-time revalidation fingerprints.

use prax_contract::tool::NamespacedName;

/// The decision vocabulary is contract-owned (the verdict-policy seam
/// carries it); re-exported so existing paths keep working.
pub use prax_contract::tool::{Decision, SealedDecision};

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
/// exactly, `"namespace/*"` for a namespace AND every sub-namespace
/// under it (so `mcp/*` reaches every `mcp/<server>/<tool>` the MCP
/// manager registers), or `"*"` for everything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule {
    /// Which tool this rule matches.
    pub target: String,
    /// What happens when it matches.
    pub effect: Effect,
    /// Overrides the policy's default wording for this rule's Ask and
    /// Deny decisions (`None` = the policy's own wording). A `config`
    /// rule's `ask_reason` lands here.
    pub reason: Option<String>,
}

impl Rule {
    /// A rule for one target string: `"namespace/name"` matches exactly
    /// that tool, `"namespace/*"` the namespace and every sub-namespace
    /// under it (`mcp/*` covers the MCP manager's two-part
    /// `mcp/<server>` namespaces), and `"*"` everything. The target is
    /// stored verbatim — this is the constructor for all three shapes.
    #[must_use]
    pub fn exact(tool: &str, effect: Effect) -> Self {
        Self {
            target: tool.to_owned(),
            effect,
            reason: None,
        }
    }

    /// The same rule with a decision-wording override: the Ask and Deny
    /// verdicts this rule produces carry it instead of the policy's
    /// default wording.
    #[must_use]
    pub fn with_reason(mut self, reason: impl Into<String>) -> Self {
        self.reason = Some(reason.into());
        self
    }

    fn matches(&self, tool: &NamespacedName) -> bool {
        if self.target == "*" {
            return true;
        }
        if let Some(namespace) = self.target.strip_suffix("/*") {
            // The namespace itself, or a sub-namespace under it — split
            // at the `/` boundary only, so `mcp/*` matches the MCP
            // manager's `mcp/<server>` but neither `builtin/…` nor a
            // hypothetical `mcpx/…`.
            return tool.namespace == namespace
                || tool
                    .namespace
                    .strip_prefix(namespace)
                    .is_some_and(|rest| rest.starts_with('/'));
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

    /// The working preset (the serve posture): shipped reads and writes,
    /// skills, delegation, and workflows allowed; `builtin/run` asks the
    /// human behind the gateway; everything else denied.
    #[must_use]
    pub fn workspace_write() -> Self {
        Self::from_rules(
            vec![
                Rule::exact("builtin/read", Effect::Allow),
                Rule::exact("builtin/write", Effect::Allow),
                Rule::exact("builtin/edit", Effect::Allow),
                Rule::exact("builtin/view", Effect::Allow),
                Rule::exact("builtin/find", Effect::Allow),
                Rule::exact("builtin/search", Effect::Allow),
                Rule::exact("skill/*", Effect::Allow),
                Rule::exact("tool-subagent/*", Effect::Allow),
                Rule::exact("tool-workflow/*", Effect::Allow),
                // The accept-edits posture lets file effects through, so
                // the undo of one goes through too; the task list is
                // bookkeeping in the session log only.
                Rule::exact("builtin/todo", Effect::Allow),
                Rule::exact("builtin/rewind", Effect::Allow),
                // The task door: polling/killing a background task the
                // operator already approved to start is part of that
                // approval.
                Rule::exact("builtin/task_output", Effect::Allow),
                Rule::exact("builtin/run", Effect::Ask),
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

    /// The installed rules, in evaluation order (first match wins).
    #[must_use]
    pub fn rules(&self) -> &[Rule] {
        &self.rules
    }

    /// The default effect for a call no rule matches.
    #[must_use]
    pub fn default_effect(&self) -> Effect {
        self.default_effect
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
                reason: None,
            },
            tool,
        )
    }

    fn decision_for(rule: &Rule, tool: &NamespacedName) -> Decision {
        match rule.effect {
            Effect::Allow => Decision::Allow,
            Effect::Ask => Decision::Ask {
                reason: rule
                    .reason
                    .clone()
                    .unwrap_or_else(|| format!("`{tool}` requires approval")),
            },
            Effect::Deny => Decision::Deny {
                reason: rule
                    .reason
                    .clone()
                    .unwrap_or_else(|| format!("`{tool}` is denied by policy")),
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
                Rule::exact("builtin/run", Effect::Deny),
                Rule::exact("*", Effect::Allow),
            ],
            Effect::Deny,
        );
        assert!(matches!(
            policy.decide(&tool("builtin", "run")),
            Decision::Deny { .. }
        ));
        assert!(matches!(
            policy.decide(&tool("builtin", "read")),
            Decision::Allow
        ));
    }

    #[test]
    fn namespace_wildcard_matches_only_that_namespace() {
        let policy = Policy::from_rules(
            vec![Rule {
                target: "builtin/*".to_owned(),
                effect: Effect::Allow,
                reason: None,
            }],
            Effect::Deny,
        );
        assert!(matches!(
            policy.decide(&tool("builtin", "edit")),
            Decision::Allow
        ));
        assert!(matches!(
            policy.decide(&tool("mcp-server", "exec")),
            Decision::Deny { .. }
        ));
    }

    /// RED (fx1-trust-policy-sec): `Rule::exact("mcp/*")` silently
    /// matched NOTHING — MCP tools register under the two-part
    /// namespace `mcp/<server>`, and the glob compared it for equality
    /// against the one-part `mcp`. A namespace-glob rule must match the
    /// namespace AND every sub-namespace under it, so the operator's
    /// `[policy] rules = [{ namespace = "mcp", name = "*" }]` row
    /// (target `mcp/*`) reaches every `mcp/<server>/<tool>` — and a
    /// one-server row (`mcp/<server>/*`) still reaches only that
    /// server, with no prefix-boundary accidents (`mcp/*` must not
    /// catch a hypothetical `mcpx/…`).
    #[test]
    fn a_namespace_glob_rule_matches_sub_namespaces() {
        let all_mcp = Policy::from_rules(vec![Rule::exact("mcp/*", Effect::Allow)], Effect::Deny);
        assert!(
            matches!(all_mcp.decide(&tool("mcp/demo", "echo")), Decision::Allow),
            "mcp/* matches the two-part mcp/<server> namespace: {:?}",
            all_mcp.decide(&tool("mcp/demo", "echo"))
        );
        assert!(
            matches!(all_mcp.decide(&tool("mcp/other", "run")), Decision::Allow),
            "mcp/* matches every mcp server"
        );
        for (namespace, name) in [("builtin", "run"), ("mcpx", "echo"), ("m", "x")] {
            assert!(
                matches!(
                    all_mcp.decide(&tool(namespace, name)),
                    Decision::Deny { .. }
                ),
                "mcp/* must not match {namespace}/{name}"
            );
        }

        let one_server =
            Policy::from_rules(vec![Rule::exact("mcp/demo/*", Effect::Allow)], Effect::Deny);
        assert!(
            matches!(
                one_server.decide(&tool("mcp/demo", "echo")),
                Decision::Allow
            ),
            "a one-server glob still matches that server's tools"
        );
        assert!(
            matches!(
                one_server.decide(&tool("mcp/other", "echo")),
                Decision::Deny { .. }
            ),
            "a one-server glob must not match another server"
        );

        let exact = Policy::from_rules(
            vec![Rule::exact("mcp/demo/echo", Effect::Allow)],
            Effect::Deny,
        );
        assert!(
            matches!(exact.decide(&tool("mcp/demo", "echo")), Decision::Allow),
            "an exact three-part target still matches exactly"
        );
        assert!(
            matches!(
                exact.decide(&tool("mcp/demo", "shout")),
                Decision::Deny { .. }
            ),
            "an exact target never widens"
        );
    }

    #[test]
    fn shipped_presets_target_the_real_namespaces() {
        // Round 3: the presets still targeted `tool-files/*` and
        // `tool-shell/*` — namespaces the stack no longer ships — so
        // every preset silently denied every tool. They must track the
        // shipped namespaces (`builtin/*`, `skill/*`, `tool-subagent/*`,
        // `tool-workflow/*`) exactly like the host's postures do.
        let working = Policy::workspace_write();
        for (namespace, name) in [
            ("builtin", "read"),
            ("builtin", "write"),
            ("builtin", "edit"),
            ("builtin", "view"),
            ("builtin", "find"),
            ("builtin", "search"),
            ("skill", "docs"),
            ("tool-subagent", "spawn"),
            ("tool-workflow", "workflow"),
        ] {
            assert!(
                matches!(working.decide(&tool(namespace, name)), Decision::Allow),
                "the working preset must allow shipped {namespace}/{name}"
            );
        }
        assert!(
            matches!(
                working.decide(&tool("builtin", "run")),
                Decision::Ask { .. }
            ),
            "the working preset routes command execution to a human"
        );
        assert!(
            matches!(
                working.decide(&tool("mcp-server", "exec")),
                Decision::Deny { .. }
            ),
            "the working preset still denies what it does not know"
        );

        let danger = Policy::danger_full_access();
        assert!(
            matches!(danger.decide(&tool("mcp-server", "exec")), Decision::Allow),
            "the dangerous preset allows even unknown namespaces, by design"
        );
    }

    #[test]
    fn child_ceiling_never_widens() {
        let policy = Policy::workspace_write();
        let parent = policy.decide(&tool("builtin", "run")); // Ask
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
        let sealed = first.seal(first.decide(&tool("builtin", "read")));
        assert!(first.still_current(&sealed));
        let second = Policy::danger_full_access();
        assert!(
            !second.still_current(&sealed),
            "a different policy must invalidate earlier decisions"
        );
    }
}
