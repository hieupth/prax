//! The two shipped permission postures: what the stack's tools may do
//! in serve mode (a human decides every command and persistent file
//! mutation) and headless mode (everything the stack ships is allowed).

use cordis_core::Context;
use prax_permission_policy::LivePolicy;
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

/// The shipped permission MODES — the vocabulary `prax.toml
/// [policy] mode`, `PRAX_MODE`, and the gateway's `POST /v1/mode`
/// route all speak.
pub(crate) const KNOWN_MODES: [&str; 4] = ["default", "permissive", "plan", "accept-edits"];

/// Why plan mode refuses the effectful built-ins.
const PLAN_MODE_DENY_REASON: &str = "plan mode: read-only until the plan is approved";

/// The plan posture: reads, searches, and skills allowed; delegation
/// and workflows refused with everything else that can act — a
/// delegated agent can mutate, and the plan holds until it is
/// approved — so `builtin/write`, `builtin/edit`, `builtin/run`,
/// `tool-subagent/*`, and `tool-workflow/*` all refuse with the plan's
/// own reason; unmatched tools fall to the default deny.
pub(crate) fn plan_policy() -> Policy {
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
            Rule::exact("builtin/rewind", Effect::Deny).with_reason(PLAN_MODE_DENY_REASON),
        ],
        Effect::Deny,
    )
}

/// The accept-edits posture: like default (serve), but file writes and
/// edits are allowed outright — only command execution asks.
pub(crate) fn accept_edits_policy() -> Policy {
    Policy::workspace_write()
}

/// Why an untrusted workspace refuses everything that can act. Names
/// the way out: the operator confirms with `/trust` (or sets
/// `PRAX_TRUST=1` where no dialog is possible).
const TRUST_DENY_REASON: &str =
    "untrusted workspace: read-only until /trust confirms it (or PRAX_TRUST=1)";

/// The restricted posture for a workspace nobody has trusted yet: the
/// plan shape (reads, searches, skills and the todo bookkeeping
/// allowed) with the trust's own refusal reason instead of the plan's.
/// This is what boots when `<workspace>/.prax/trusted` is absent and
/// `PRAX_TRUST` does not say `1`.
pub(crate) fn restricted_policy() -> Policy {
    Policy::from_rules(
        vec![
            Rule::exact("builtin/read", Effect::Allow),
            Rule::exact("builtin/view", Effect::Allow),
            Rule::exact("builtin/find", Effect::Allow),
            Rule::exact("builtin/search", Effect::Allow),
            Rule::exact("skill/*", Effect::Allow),
            Rule::exact("tool-subagent/*", Effect::Deny).with_reason(TRUST_DENY_REASON),
            Rule::exact("tool-workflow/*", Effect::Deny).with_reason(TRUST_DENY_REASON),
            Rule::exact("builtin/write", Effect::Deny).with_reason(TRUST_DENY_REASON),
            Rule::exact("builtin/edit", Effect::Deny).with_reason(TRUST_DENY_REASON),
            Rule::exact("builtin/run", Effect::Deny).with_reason(TRUST_DENY_REASON),
            Rule::exact("builtin/rewind", Effect::Deny).with_reason(TRUST_DENY_REASON),
            Rule::exact("builtin/todo", Effect::Allow),
        ],
        Effect::Deny,
    )
}

/// Whether the booting workspace is trusted for full-posture effects —
/// the two-variant enum (not a bool) so the boot call site reads by
/// name. Computed by the composition root from
/// [`crate::config::workspace_trusted`] (the marker file, or
/// `PRAX_TRUST=1` for CI).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WorkspaceTrust {
    /// Full posture: the resolved initial mode decides the door.
    Trusted,
    /// The RESTRICTED posture, whatever the initial mode says.
    Untrusted,
}

/// The boot's initial policy, trust-aware: an UNTRUSTED workspace boots
/// restricted (the operator's file rules still layer first, the
/// `initial_policy` way); a trusted one boots the mode posture exactly
/// as before. The default-configured boot (every existing construction
/// site) hands [`WorkspaceTrust::Trusted`] and keeps today's behavior.
pub(crate) fn boot_policy(trust: WorkspaceTrust, mode: &str, file_rules: &[Rule]) -> Policy {
    match trust {
        WorkspaceTrust::Untrusted => {
            let restricted = restricted_policy();
            if file_rules.is_empty() {
                return restricted;
            }
            let mut rules = file_rules.to_vec();
            rules.extend(restricted.rules().iter().cloned());
            Policy::from_rules(rules, restricted.default_effect())
        }
        WorkspaceTrust::Trusted => initial_policy(mode, file_rules),
    }
}

/// The `Policy` for a mode name; `None` for a name outside
/// [`KNOWN_MODES`].
pub(crate) fn mode_policy(mode: &str) -> Option<Policy> {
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
pub(crate) fn initial_policy(mode: &str, file_rules: &[Rule]) -> Policy {
    let mode_policy = mode_policy(mode).unwrap_or_else(serve_policy);
    if file_rules.is_empty() {
        return mode_policy;
    }
    let mut rules = file_rules.to_vec();
    rules.extend(mode_policy.rules().iter().cloned());
    Policy::from_rules(rules, mode_policy.default_effect())
}

/// Swap the live policy published in `ctx` to the posture `mode`
/// names — the host-side switch the TUI's `/mode` path uses (the
/// gateway's `POST /v1/mode` swaps the same mapping through the
/// closure the boot wires). A stack without a live policy refuses, as
/// does a name outside [`KNOWN_MODES`]; a refused call changes
/// nothing.
///
/// # Errors
///
/// No live policy behind `ctx`, or `mode` is not one of
/// [`KNOWN_MODES`] — human-readable.
pub fn switch_mode(ctx: &Context, mode: &str) -> Result<(), String> {
    let policy = mode_policy(mode).ok_or_else(|| {
        format!(
            "unknown mode \"{mode}\" (known: {})",
            KNOWN_MODES.join(", ")
        )
    })?;
    let live = ctx
        .try_service::<LivePolicy>()
        .map_err(|error| format!("no live policy in this stack: {error}"))?;
    live.swap(policy);
    Ok(())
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
    /// file rules first, exactly like the mode postures do.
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
        ] {
            match restricted.decide(&tool(target)) {
                Decision::Deny { reason } => assert!(
                    reason.contains("untrusted workspace"),
                    "the restricted posture refuses {target} with the trust reason: {reason}"
                ),
                other => panic!("an untrusted workspace must refuse {target}: {other:?}"),
            }
        }

        // The boot selection: untrusted → restricted (file rules still
        // layered first); trusted → exactly the old initial_policy.
        assert!(
            matches!(
                boot_policy(WorkspaceTrust::Untrusted, "permissive", &[])
                    .decide(&tool("builtin/write")),
                Decision::Deny { .. }
            ),
            "an untrusted boot is restricted regardless of the mode"
        );
        let layered = boot_policy(
            WorkspaceTrust::Untrusted,
            "permissive",
            &[Rule::exact("builtin/view", Effect::Deny)],
        );
        assert!(
            matches!(layered.decide(&tool("builtin/view")), Decision::Deny { .. }),
            "the operator's file rule fires before the restricted allow"
        );
        assert!(
            matches!(
                boot_policy(WorkspaceTrust::Trusted, "permissive", &[])
                    .decide(&tool("builtin/write")),
                Decision::Allow
            ),
            "a trusted boot keeps today's posture (permissive allows)"
        );
        assert!(
            matches!(
                boot_policy(WorkspaceTrust::Trusted, "plan", &[]).decide(&tool("builtin/write")),
                Decision::Deny { .. }
            ),
            "a trusted plan boot is still plan"
        );
    }

    /// RED (pc1-plan-mode): the mode mapping existed only behind the
    /// gateway flag — a stack without a listener (the TUI boot) had no
    /// host-side way to move its live policy to another mode. Red on
    /// old code: `switch_mode` did not exist.
    #[test]
    fn switch_mode_swaps_the_live_policy_and_refuses_unknown_names() {
        use prax_permission_policy::LivePolicy;

        let ctx = cordis_core::Context::new();
        let live = std::sync::Arc::new(LivePolicy::new(serve_policy()));
        let _publication = ctx
            .provide(std::sync::Arc::clone(&live))
            .expect("the live policy seats into an empty context");

        switch_mode(&ctx, "plan").expect("plan is a known mode");
        match live.current().decide(&tool("builtin/write")) {
            Decision::Deny { reason } => assert!(
                reason.contains("plan mode"),
                "the live policy carries the plan posture's own reason: {reason}"
            ),
            other => panic!("plan mode must refuse the write: {other:?}"),
        }

        switch_mode(&ctx, "accept-edits").expect("accept-edits is a known mode");
        assert!(
            matches!(
                live.current().decide(&tool("builtin/write")),
                Decision::Allow
            ),
            "accept-edits lets the write pass"
        );
        assert!(
            matches!(
                live.current().decide(&tool("builtin/run")),
                Decision::Ask { .. }
            ),
            "accept-edits still asks for commands"
        );

        let error = switch_mode(&ctx, "yolo").expect_err("an unknown mode is refused");
        assert!(
            error.contains("yolo"),
            "the refusal names the bad mode: {error}"
        );
        assert!(
            error.contains("accept-edits"),
            "the refusal lists the known modes: {error}"
        );
        assert!(
            matches!(
                live.current().decide(&tool("builtin/write")),
                Decision::Allow
            ),
            "a refused switch leaves the live policy untouched"
        );

        let empty = cordis_core::Context::new();
        let error = switch_mode(&empty, "plan").expect_err("no live policy: refuse");
        assert!(
            error.contains("live policy"),
            "the refusal says what is missing: {error}"
        );
    }
}
