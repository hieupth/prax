//! The shipped permission modes: one posture per mode name, plus the
//! mode-name vocabulary and the "which policy for this mode" mapping —
//! the content side of `prax.toml [policy] mode`, `PRAX_MODE`, and the
//! gateway's `POST /v1/mode` route.

use crate::policy::{Effect, Policy, Rule};

/// The serve posture: reads, delegation, and shipped workflows allowed;
/// the persistent mutations — `builtin/run` commands and
/// `builtin/write`/`builtin/edit` file effects — ask the human behind
/// the gateway; everything else denied. Serve means a human is
/// watching, and what they watch is exactly what mutates the world.
#[must_use]
pub fn serve_policy() -> Policy {
    Policy::from_rules(
        vec![
            Rule::exact("builtin/read", Effect::Allow),
            Rule::exact("builtin/view", Effect::Allow),
            Rule::exact("builtin/find", Effect::Allow),
            Rule::exact("builtin/search", Effect::Allow),
            // A background task the human approved to start (`builtin/
            // run` with `run_in_background`) stays pollable and killable
            // — the task door is part of that approval, not a new
            // effect.
            Rule::exact("builtin/task_output", Effect::Allow),
            Rule::exact("skill/*", Effect::Allow),
            Rule::exact("tool-subagent/*", Effect::Allow),
            Rule::exact("tool-workflow/*", Effect::Allow),
            // Bookkeeping with no external effect: the list lives in the
            // session log only.
            Rule::exact("builtin/todo", Effect::Allow),
            // A rewind restores workspace files, so it asks like the
            // write/edit it undoes.
            Rule::exact("builtin/rewind", Effect::Ask),
            Rule::exact("builtin/run", Effect::Ask),
            Rule::exact("builtin/write", Effect::Ask),
            Rule::exact("builtin/edit", Effect::Ask),
        ],
        Effect::Deny,
    )
}

/// The headless posture: everything the stack ships is allowed — used
/// by `--turn`, the TUI, and the scenario harness (no human present).
#[must_use]
pub fn permissive_policy() -> Policy {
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

/// The shipped permission MODES — the vocabulary `prax.toml
/// [policy] mode`, `PRAX_MODE`, and the gateway's `POST /v1/mode`
/// route all speak.
pub const KNOWN_MODES: [&str; 4] = ["default", "permissive", "plan", "accept-edits"];

/// Why plan mode refuses the effectful built-ins.
const PLAN_MODE_DENY_REASON: &str = "plan mode: read-only until the plan is approved";

/// The plan posture: reads, searches, and skills allowed; delegation
/// and workflows refused with everything else that can act — a
/// delegated agent can mutate, and the plan holds until it is
/// approved — so `builtin/write`, `builtin/edit`, `builtin/run`,
/// `tool-subagent/*`, and `tool-workflow/*` all refuse with the plan's
/// own reason; unmatched tools fall to the default deny.
#[must_use]
pub fn plan_policy() -> Policy {
    Policy::from_rules(
        vec![
            Rule::exact("builtin/read", Effect::Allow),
            Rule::exact("builtin/view", Effect::Allow),
            Rule::exact("builtin/find", Effect::Allow),
            Rule::exact("builtin/search", Effect::Allow),
            Rule::exact("skill/*", Effect::Allow),
            Rule::exact("tool-subagent/*", Effect::Deny).with_reason(PLAN_MODE_DENY_REASON),
            Rule::exact("tool-workflow/*", Effect::Deny).with_reason(PLAN_MODE_DENY_REASON),
            Rule::exact("builtin/write", Effect::Deny).with_reason(PLAN_MODE_DENY_REASON),
            Rule::exact("builtin/edit", Effect::Deny).with_reason(PLAN_MODE_DENY_REASON),
            Rule::exact("builtin/run", Effect::Deny).with_reason(PLAN_MODE_DENY_REASON),
            // The list itself is bookkeeping (no external effect); a
            // rewind restores files, which plan mode refuses like any
            // other mutation.
            Rule::exact("builtin/todo", Effect::Allow),
            // Read-only polling of a task the operator approved to
            // start; its `kill` only ever touches a task plan mode
            // could not have started itself.
            Rule::exact("builtin/task_output", Effect::Allow),
            Rule::exact("builtin/rewind", Effect::Deny).with_reason(PLAN_MODE_DENY_REASON),
        ],
        Effect::Deny,
    )
}

/// The accept-edits posture: like default (serve), but file writes and
/// edits are allowed outright — only command execution asks.
#[must_use]
pub fn accept_edits_policy() -> Policy {
    Policy::workspace_write()
}

/// Why an untrusted workspace refuses everything that can act. Names
/// the way out: the operator confirms with `/trust` (or sets
/// `PRAX_TRUST=1` where no dialog is possible).
const TRUST_DENY_REASON: &str =
    "untrusted workspace: read-only until /trust confirms it (or PRAX_TRUST=1)";

/// The restricted posture for a workspace nobody has trusted yet: the
/// plan shape (reads, searches and the todo bookkeeping allowed) with
/// the trust's own refusal reason instead of the plan's. The skill
/// door refuses too (fx1-prompt-trust): skill bodies are workspace
/// text, and "nothing file-derived applies before trust" must hold for
/// the prompt surface as well as the effects. This is what boots when
/// the launch directory is absent from the operator-level trust store
/// and `PRAX_TRUST` does not say `1`.
#[must_use]
pub fn restricted_policy() -> Policy {
    Policy::from_rules(
        vec![
            Rule::exact("builtin/read", Effect::Allow),
            Rule::exact("builtin/view", Effect::Allow),
            Rule::exact("builtin/find", Effect::Allow),
            Rule::exact("builtin/search", Effect::Allow),
            Rule::exact("tool-subagent/*", Effect::Deny).with_reason(TRUST_DENY_REASON),
            Rule::exact("tool-workflow/*", Effect::Deny).with_reason(TRUST_DENY_REASON),
            Rule::exact("skill/*", Effect::Deny).with_reason(TRUST_DENY_REASON),
            Rule::exact("builtin/write", Effect::Deny).with_reason(TRUST_DENY_REASON),
            Rule::exact("builtin/edit", Effect::Deny).with_reason(TRUST_DENY_REASON),
            Rule::exact("builtin/run", Effect::Deny).with_reason(TRUST_DENY_REASON),
            Rule::exact("builtin/rewind", Effect::Deny).with_reason(TRUST_DENY_REASON),
            // The task door can act (a `kill`), so it refuses with the
            // trust reason like every other effectful door — though
            // nothing can start a task here for it to act on.
            Rule::exact("builtin/task_output", Effect::Deny).with_reason(TRUST_DENY_REASON),
            Rule::exact("builtin/todo", Effect::Allow),
        ],
        Effect::Deny,
    )
}

/// The `Policy` for a mode name; `None` for a name outside
/// [`KNOWN_MODES`].
#[must_use]
pub fn mode_policy(mode: &str) -> Option<Policy> {
    match mode {
        "default" => Some(serve_policy()),
        "permissive" => Some(permissive_policy()),
        "plan" => Some(plan_policy()),
        "accept-edits" => Some(accept_edits_policy()),
        _ => None,
    }
}

/// The boot's initial policy: the operator's file rules FIRST, then the
/// mode's own rules. First match wins, so a file row refines the mode's
/// blanket grants (an operator deny for one noisy tool fires before the
/// mode's allow), and an empty file section is the pure mode default.
/// `mode` must be one of [`KNOWN_MODES`] (the config load validates it);
/// anything else falls back to the serve posture.
#[must_use]
pub fn initial_policy(mode: &str, file_rules: &[Rule]) -> Policy {
    let mode_policy = mode_policy(mode).unwrap_or_else(serve_policy);
    if file_rules.is_empty() {
        return mode_policy;
    }
    let mut rules = file_rules.to_vec();
    rules.extend(mode_policy.rules().iter().cloned());
    Policy::from_rules(rules, mode_policy.default_effect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::Decision;
    use prax_contract::tool::NamespacedName;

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
        // RED (pc2): the todo list is session-log bookkeeping (no
        // external effect), so it never asks; a rewind restores
        // workspace files, so it asks like the write it undoes.
        assert!(
            matches!(policy.decide(&tool("builtin/todo")), Decision::Allow),
            "serve mode lets the todo bookkeeping through"
        );
        assert!(
            matches!(policy.decide(&tool("builtin/rewind")), Decision::Ask { .. }),
            "serve mode routes the file-restore to a human"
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

    /// RED (p0a): file rules did not exist. An operator deny for one
    /// tool must fire BEFORE the mode's own grant (first match wins —
    /// file rules are layered first), while everything the file does
    /// not name keeps the mode's shape.
    #[test]
    fn config_policy_rule_overrides_mode() {
        let policy = initial_policy("default", &[Rule::exact("builtin/view", Effect::Deny)]);
        assert!(
            matches!(policy.decide(&tool("builtin/view")), Decision::Deny { .. }),
            "the operator deny fires before the mode's allow"
        );
        assert!(
            matches!(policy.decide(&tool("builtin/read")), Decision::Allow),
            "a tool the file does not name keeps the mode's allow"
        );
        assert!(
            matches!(policy.decide(&tool("builtin/run")), Decision::Ask { .. }),
            "a tool the file does not name keeps the mode's ask"
        );
    }

    /// RED (pc1-plan-mode): plan mode explored with delegation allowed
    /// while the spec judged delegation a mutation path — a delegated
    /// agent can write, so plan mode must refuse `tool-subagent/*` and
    /// `tool-workflow/*` with the plan's own reason, not wave them
    /// through or deny them wordlessly. Red on the resumed tree: the
    /// factory allowed `tool-subagent/*`.
    #[test]
    fn plan_mode_denies_writes_allows_reads() {
        let plan = plan_policy();
        for target in [
            "builtin/read",
            "builtin/view",
            "builtin/find",
            "builtin/search",
            "skill/docs",
        ] {
            assert!(
                matches!(plan.decide(&tool(target)), Decision::Allow),
                "plan mode allows the read-only {target}"
            );
        }
        for target in [
            "builtin/write",
            "builtin/edit",
            "builtin/run",
            "builtin/rewind",
            "tool-subagent/task",
            "tool-workflow/workflow",
        ] {
            match plan.decide(&tool(target)) {
                Decision::Deny { reason } => assert!(
                    reason.contains("plan mode"),
                    "plan mode refuses {target} with its own reason: {reason}"
                ),
                other => panic!("plan mode must refuse {target}: {other:?}"),
            }
        }
        assert!(
            matches!(plan.decide(&tool("builtin/todo")), Decision::Allow),
            "plan mode lets the todo bookkeeping through"
        );
    }

    /// RED (round 5): `builtin/task_output` had no row in any posture
    /// factory, so it fell to the default Deny — a background task
    /// started WITH human approval (`builtin/run` +
    /// `run_in_background`) could then never be polled or killed.
    /// Polling and killing a task the operator approved to start is
    /// part of that approval: allow in serve, accept-edits, and plan
    /// (read-only polling there; its `kill` only ever touches a task
    /// the operator approved). Permissive allows it through
    /// `builtin/*`; the restricted posture denies — nothing can start a
    /// background task there — with the trust reason like every other
    /// effectful door it names.
    #[test]
    fn task_output_is_reachable_wherever_tasks_can_start() {
        for (name, posture) in [
            ("serve", serve_policy()),
            ("permissive", permissive_policy()),
            ("accept-edits", accept_edits_policy()),
            ("plan", plan_policy()),
        ] {
            assert!(
                matches!(
                    posture.decide(&tool("builtin/task_output")),
                    Decision::Allow
                ),
                "{name} keeps the approved background task reachable: {:?}",
                posture.decide(&tool("builtin/task_output"))
            );
        }
        match restricted_policy().decide(&tool("builtin/task_output")) {
            Decision::Deny { reason } => assert!(
                reason.contains("untrusted workspace"),
                "the restricted posture refuses the task door with the trust reason: {reason}"
            ),
            other => panic!("an untrusted workspace must refuse the task door: {other:?}"),
        }
    }

    /// The four known modes resolve to distinct, honest postures: plan
    /// refuses everything that can act with the plan's own reason;
    /// accept-edits allows the file effects and still asks for
    /// commands; an unknown name resolves to nothing.
    #[test]
    fn mode_factories_cover_the_known_modes() {
        for mode in KNOWN_MODES {
            assert!(
                mode_policy(mode).is_some(),
                "mode `{mode}` resolves to a posture"
            );
        }
        assert!(mode_policy("yolo").is_none(), "an unknown mode is nothing");

        let plan = plan_policy();
        for target in ["builtin/read", "builtin/view", "skill/docs"] {
            assert!(
                matches!(plan.decide(&tool(target)), Decision::Allow),
                "plan mode allows the read-only {target}"
            );
        }
        for target in [
            "builtin/write",
            "builtin/edit",
            "builtin/run",
            "tool-subagent/task",
            "tool-workflow/workflow",
        ] {
            match plan.decide(&tool(target)) {
                Decision::Deny { reason } => assert!(
                    reason.contains("plan mode"),
                    "plan mode refuses {target} with its own reason: {reason}"
                ),
                other => panic!("plan mode must refuse {target}: {other:?}"),
            }
        }

        let accept_edits = accept_edits_policy();
        for target in [
            "builtin/write",
            "builtin/edit",
            "builtin/rewind",
            "builtin/todo",
        ] {
            assert!(
                matches!(accept_edits.decide(&tool(target)), Decision::Allow),
                "accept-edits allows {target} outright"
            );
        }
        assert!(
            matches!(
                accept_edits.decide(&tool("builtin/run")),
                Decision::Ask { .. }
            ),
            "accept-edits still asks for command execution"
        );
    }

    /// RED (pd6-trust): an untrusted workspace had no posture of its
    /// own — it booted the operator's chosen mode even though nobody
    /// ever confirmed the directory. The restricted posture refuses
    /// everything that can act with the trust's own reason (the way
    /// out: `/trust`), keeps the read-only surface, and layers operator
    /// file rules first, exactly like the mode postures do. RED
    /// (fx1-prompt-trust): the skill bodies are workspace text too, so
    /// `skill/*` refuses with the trust reason like every other
    /// file-derived prompt input — an untrusted boot injects nothing
    /// the workspace controls. The boot's trust DISPATCH (untrusted →
    /// restricted with the file rules withheld) is the composition
    /// root's seam and pins in `prax`'s own tests.
    #[test]
    fn the_restricted_posture_refuses_effects_with_the_trust_reason() {
        let restricted = restricted_policy();
        for target in [
            "builtin/read",
            "builtin/view",
            "builtin/find",
            "builtin/todo",
        ] {
            assert!(
                matches!(restricted.decide(&tool(target)), Decision::Allow),
                "the restricted posture keeps the read-only {target}"
            );
        }
        for target in [
            "builtin/write",
            "builtin/edit",
            "builtin/run",
            "builtin/rewind",
            "tool-subagent/task",
            "tool-workflow/workflow",
            "skill/docs",
        ] {
            match restricted.decide(&tool(target)) {
                Decision::Deny { reason } => assert!(
                    reason.contains("untrusted workspace"),
                    "the restricted posture refuses {target} with the trust reason: {reason}"
                ),
                other => panic!("an untrusted workspace must refuse {target}: {other:?}"),
            }
        }
    }
}
