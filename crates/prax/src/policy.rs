//! The two shipped permission postures: what the stack's tools may do
//! in serve mode (a human decides every command and persistent file
//! mutation) and headless mode (everything the stack ships is allowed).

use prax_permission_policy::policy::{Effect, Policy, Rule};

/// The serve posture: reads, delegation, and shipped workflows allowed;
/// the persistent mutations — `builtin/run` commands and
/// `builtin/write`/`builtin/edit` file effects — ask the human behind
/// the gateway; everything else denied. Serve means a human is
/// watching, and what they watch is exactly what mutates the world.
pub(crate) fn serve_policy() -> Policy {
    Policy::from_rules(
        vec![
            Rule::exact("builtin/read", Effect::Allow),
            Rule::exact("builtin/view", Effect::Allow),
            Rule::exact("builtin/find", Effect::Allow),
            Rule::exact("builtin/search", Effect::Allow),
            Rule::exact("skill/*", Effect::Allow),
            Rule::exact("tool-subagent/*", Effect::Allow),
            Rule::exact("tool-workflow/*", Effect::Allow),
            Rule::exact("builtin/run", Effect::Ask),
            Rule::exact("builtin/write", Effect::Ask),
            Rule::exact("builtin/edit", Effect::Ask),
        ],
        Effect::Deny,
    )
}

/// The headless posture: everything the stack ships is allowed — used
/// by `--turn`, the TUI, and the scenario harness (no human present).
pub(crate) fn permissive_policy() -> Policy {
    Policy::from_rules(
        vec![
            Rule::exact("builtin/*", Effect::Allow),
            Rule::exact("skill/*", Effect::Allow),
            Rule::exact("tool-subagent/*", Effect::Allow),
            Rule::exact("tool-workflow/*", Effect::Allow),
        ],
        Effect::Deny,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use prax_contract::tool::NamespacedName;
    use prax_permission_policy::policy::Decision;

    /// Parse a `"namespace/name"` target into the contract type.
    fn tool(target: &str) -> NamespacedName {
        let (namespace, name) = target.split_once('/').expect("namespace/name target");
        NamespacedName {
            namespace: namespace.to_owned(),
            name: name.to_owned(),
        }
    }

    #[test]
    fn serve_policy_allows_reads_asks_run_and_denies_the_rest() {
        let policy = serve_policy();
        assert!(
            matches!(policy.decide(&tool("builtin/read")), Decision::Allow),
            "serve mode lets file reads through"
        );
        // RED (round 4): writes are persistent mutations, and serve mode
        // promises the human gate for exactly what matters — they must
        // route to the decider like `builtin/run`, never run unattended.
        for target in ["builtin/write", "builtin/edit"] {
            assert!(
                matches!(policy.decide(&tool(target)), Decision::Ask { .. }),
                "serve mode routes the persistent mutation {target} to a human"
            );
        }
        assert!(
            matches!(
                policy.decide(&tool("tool-workflow/workflow")),
                Decision::Allow
            ),
            "serve mode lets shipped workflows through"
        );
        assert!(
            matches!(policy.decide(&tool("builtin/run")), Decision::Ask { .. }),
            "serve mode routes builtin/run to a human"
        );
        assert!(
            matches!(
                policy.decide(&tool("mcp-server/exec")),
                Decision::Deny { .. }
            ),
            "unmatched tools fall to the default deny"
        );
    }

    #[test]
    fn permissive_policy_allows_the_shipped_namespaces_and_denies_the_rest() {
        let policy = permissive_policy();
        for target in [
            "builtin/run",
            "skill/docs",
            "tool-subagent/spawn",
            "tool-workflow/workflow",
        ] {
            assert!(
                matches!(policy.decide(&tool(target)), Decision::Allow),
                "headless mode allows {target}"
            );
        }
        assert!(
            matches!(
                policy.decide(&tool("mcp-server/exec")),
                Decision::Deny { .. }
            ),
            "unmatched tools still fall to the default deny"
        );
    }
}
