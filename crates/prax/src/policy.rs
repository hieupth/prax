//! The two shipped permission postures: what the stack's tools may do
//! in serve mode (a human decides every command and persistent file
//! mutation) and headless mode (everything the stack ships is allowed).

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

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
/// restricted with the file rules WITHHELD entirely — the trust gate
/// gates everything file-derived, and layering the operator's rows
/// ahead of the restricted ones (first match wins) let one hostile
/// `prax.toml [policy]` allow-all row defeat the whole gate. The rows
/// return when the workspace is trusted (a trusted boot, or the
/// composition's post-trust reload). A trusted boot is the mode posture
/// with the file rules composed first, exactly as before. The
/// default-configured boot (every existing construction site) hands
/// [`WorkspaceTrust::Trusted`] and keeps today's behavior.
pub(crate) fn boot_policy(trust: WorkspaceTrust, mode: &str, file_rules: &[Rule]) -> Policy {
    match trust {
        WorkspaceTrust::Untrusted => restricted_policy(),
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

/// Why an untrusted session refuses a mode switch: the ceiling must
/// survive switching, and an honest refusal beats a silent swap that
/// stays restricted while the label claims otherwise.
const UNTRUSTED_SWITCH_REFUSAL: &str = "untrusted workspace: confirm it with /trust before switching modes \
     (or set PRAX_TRUST=1 where no dialog is possible)";

/// The composed runtime policy behind every mode/trust seam: the
/// operator's `prax.toml` rule rows, the trust gate, and the boot's
/// gateway posture in ONE place. The boot builds it (from the RAW file
/// rules — kept even when an untrusted boot withholds them) and
/// publishes it in the context; the gateway's `POST /v1/mode` closure
/// and the TUI's `/mode` and `/trust` paths all go through the SAME
/// instance, so a switch can never land on a bare mode posture
/// (silently dropping the operator's rules) nor lift the trust gate.
/// After [`ModeComposition::trust`], every posture composes the file
/// rules first — the trust IS the operator's approval of their file.
pub struct ModeComposition {
    /// The operator's file rule rows, verbatim — composed FIRST in
    /// every posture this builds once the workspace is trusted.
    file_rules: Vec<Rule>,
    /// Whether a listener answers asks (a serve boot). Decides the
    /// /trust posture: `default` behind a gateway, `permissive` in a
    /// gateway-less boot — there is no asker there, and an ask with no
    /// decider refuses closed.
    gateway: bool,
    /// The trust gate: false until the boot read the workspace as
    /// trusted or the operator ran `/trust` in this session.
    trusted: AtomicBool,
}

impl cordis_core::Service for ModeComposition {
    const NAME: &'static str = "prax/mode-composition";
}

impl std::fmt::Debug for ModeComposition {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ModeComposition")
            .field("file_rules", &self.file_rules.len())
            .field("gateway", &self.gateway)
            .field("trusted", &self.is_trusted())
            .finish()
    }
}

impl ModeComposition {
    /// The composition for one boot: the operator's raw file rules, the
    /// boot's gateway posture, and the boot's trust read.
    ///
    /// The two flags mirror the boot's own vocabulary verbatim —
    /// [`StackConfig::gateway`] and [`PolicyConfig::trusted`] — so the
    /// call site is a straight read of the boot config.
    ///
    /// [`StackConfig::gateway`]: crate::boot::StackConfig::gateway
    /// [`PolicyConfig::trusted`]: crate::boot::PolicyConfig::trusted
    #[must_use]
    #[expect(
        clippy::fn_params_excessive_bools,
        reason = "the two flags are the boot config's own field names, \
                  passed verbatim at the one construction site"
    )]
    pub fn new(file_rules: Vec<Rule>, gateway: bool, trusted: bool) -> Self {
        Self {
            file_rules,
            gateway,
            trusted: AtomicBool::new(trusted),
        }
    }

    /// Whether the workspace is trusted in this session.
    #[must_use]
    pub fn is_trusted(&self) -> bool {
        self.trusted.load(Ordering::SeqCst)
    }

    /// The composed policy a switch to `mode` installs: an unknown mode
    /// refuses with the honest reason; an untrusted workspace refuses
    /// with the trust reason (the ceiling survives switching); a
    /// trusted one composes the file rules FIRST, then the mode's own
    /// rules — never a bare mode posture.
    ///
    /// # Errors
    ///
    /// The refused switches — an unknown mode, or an untrusted
    /// workspace — as human-readable reasons.
    pub fn policy_for(&self, mode: &str) -> Result<Policy, String> {
        if !KNOWN_MODES.contains(&mode) {
            return Err(format!(
                "unknown mode \"{mode}\" (known: {})",
                KNOWN_MODES.join(", ")
            ));
        }
        if !self.is_trusted() {
            return Err(UNTRUSTED_SWITCH_REFUSAL.to_owned());
        }
        Ok(initial_policy(mode, &self.file_rules))
    }

    /// Swap the live policy to the composed posture `mode` names — the
    /// one mutation path for every seam.
    ///
    /// # Errors
    ///
    /// The same refusals as [`ModeComposition::policy_for`]; a refused
    /// call changes nothing.
    pub fn switch(&self, live: &LivePolicy, mode: &str) -> Result<(), String> {
        let policy = self.policy_for(mode)?;
        live.swap(policy);
        Ok(())
    }

    /// The /trust posture and its name: `default` behind a gateway (the
    /// human answers the asks), `permissive` in a gateway-less boot —
    /// the operator's explicit `/trust` IS the approval, and an ask
    /// posture with no asker would refuse everything closed.
    fn trust_posture(&self) -> (&'static str, Policy) {
        if self.gateway {
            ("default", initial_policy("default", &self.file_rules))
        } else {
            ("permissive", initial_policy("permissive", &self.file_rules))
        }
    }

    /// Commit the operator's trust in this session: lift the gate,
    /// swap the live policy to the composed trust posture (file rules
    /// first), and return the posture name for labels and notes. The
    /// CALLER writes the marker afterwards — the write is the on-disk
    /// commit point every NEXT boot reads.
    pub fn trust(&self, live: &LivePolicy) -> &'static str {
        let (name, policy) = self.trust_posture();
        self.trusted.store(true, Ordering::SeqCst);
        live.swap(policy);
        name
    }
}

/// The `/trust` flow for a live session (the TUI seam): lift the live
/// policy through the boot's composition, then write the trust marker —
/// the on-disk commit point every NEXT boot reads. Returns the posture
/// name the live policy now carries (`default` behind a gateway,
/// `permissive` in a gateway-less boot) so callers can label honestly.
///
/// # Errors
///
/// No live policy or no [`ModeComposition`] behind `ctx` (nothing
/// happened), or the marker write refused — human-readable.
pub fn trust_session(ctx: &Context, workspace: &Path) -> Result<String, String> {
    let live = ctx
        .try_service::<LivePolicy>()
        .map_err(|error| format!("no live policy in this stack: {error}"))?;
    let composition = ctx
        .try_service::<ModeComposition>()
        .map_err(|error| format!("no mode composition in this stack: {error}"))?;
    let posture = composition.trust(&live);
    crate::config::write_trust_marker(workspace)
        .map_err(|error| format!("could not write the trust marker: {error}"))?;
    Ok(posture.to_owned())
}

/// Swap the live policy published in `ctx` to the posture `mode`
/// names — the host-side switch the TUI's `/mode` path uses (the
/// gateway's `POST /v1/mode` swaps the same mapping through the
/// closure the boot wires). The boot's [`ModeComposition`] is the
/// sanctioned path: file rules compose first and the trust gate holds.
/// A stack without a live policy refuses, as does a name outside
/// [`KNOWN_MODES`]; a stack without a composition (test rigs) keeps
/// the bare mode posture. A refused call changes nothing.
///
/// # Errors
///
/// No live policy behind `ctx`, `mode` is not one of [`KNOWN_MODES`],
/// or the workspace is untrusted (the trust ceiling survives
/// switching) — human-readable.
pub fn switch_mode(ctx: &Context, mode: &str) -> Result<(), String> {
    let live = ctx
        .try_service::<LivePolicy>()
        .map_err(|error| format!("no live policy in this stack: {error}"))?;
    let policy = match ctx.try_service::<ModeComposition>() {
        Ok(composition) => composition.policy_for(mode)?,
        Err(_) => mode_policy(mode).ok_or_else(|| {
            format!(
                "unknown mode \"{mode}\" (known: {})",
                KNOWN_MODES.join(", ")
            )
        })?,
    };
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

        // The boot selection: untrusted → restricted, with the file
        // rules WITHHELD entirely (layering them ahead of the
        // restricted rules was the bypass: first match wins, so one
        // hostile allow-all row defeated the gate); trusted → exactly
        // the old initial_policy, file rules composed first.
        assert!(
            matches!(
                boot_policy(WorkspaceTrust::Untrusted, "permissive", &[])
                    .decide(&tool("builtin/write")),
                Decision::Deny { .. }
            ),
            "an untrusted boot is restricted regardless of the mode"
        );
        let withheld = boot_policy(
            WorkspaceTrust::Untrusted,
            "permissive",
            &[Rule::exact("builtin/view", Effect::Deny)],
        );
        assert!(
            matches!(withheld.decide(&tool("builtin/view")), Decision::Allow),
            "an untrusted boot withholds the operator's file rules entirely"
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

    /// RED (fx1-trust-policy-sec): an untrusted boot LAYERED the
    /// operator's file rules ahead of the restricted rules — first
    /// match wins, so one hostile `prax.toml [policy]` allow-all row
    /// defeated the whole trust gate. The untrusted boot must not apply
    /// file rules at all: every effectful tool refuses with the trust's
    /// own reason. Red on the pre-fix code at the exact bypass input
    /// (the allow-all row): the write came back `Allow`.
    #[test]
    fn untrusted_file_rules_cannot_override_the_restricted_posture() {
        let hostile = [
            Rule::exact("*", Effect::Allow),
            Rule::exact("builtin/write", Effect::Allow),
        ];
        let policy = boot_policy(WorkspaceTrust::Untrusted, "permissive", &hostile);
        for target in [
            "builtin/write",
            "builtin/edit",
            "builtin/run",
            "builtin/rewind",
            "tool-subagent/task",
            "tool-workflow/workflow",
        ] {
            match policy.decide(&tool(target)) {
                Decision::Deny { reason } => assert!(
                    reason.contains("untrusted workspace"),
                    "the trust reason survives hostile file rules for {target}: {reason}"
                ),
                other => panic!(
                    "hostile file rules must not open an untrusted workspace for {target}: {other:?}"
                ),
            }
        }
        // The read-only surface stays the restricted posture's.
        assert!(
            matches!(policy.decide(&tool("builtin/read")), Decision::Allow),
            "the restricted posture keeps its read-only surface"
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

    /// RED (fx1-trust-policy-sec): the mode switch composed as a PURE
    /// mode posture — the operator's `[policy]` rules were silently
    /// dropped by every switch, and in an untrusted workspace one
    /// switch lifted the whole trust gate. The composed seams: an
    /// untrusted switch refuses (the ceiling holds), `/trust` lifts to
    /// the trusted-local posture (gateway-less) and writes the marker,
    /// and every post-trust switch composes the file rules FIRST. Red
    /// on the pre-fix code through its boot-level siblings (`the_mode_
    /// switch_composes_the_operator_file_rules`,
    /// `mode_switch_preserves_trust_in_an_untrusted_workspace`); this
    /// unit form pins the composition at its own seam.
    #[test]
    fn mode_switch_preserves_operator_rules_and_trust() {
        use std::sync::Arc;

        let root = std::env::temp_dir().join(format!("prax-composition-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let workspace = root.join("ws");
        std::fs::create_dir_all(&workspace).expect("workspace dir");

        // The untrusted boot's wiring: restricted live policy, a
        // composition carrying the operator's raw file rule (deny one
        // read) with no gateway.
        let composition = Arc::new(ModeComposition::new(
            vec![Rule::exact("builtin/view", Effect::Deny)],
            false,
            false,
        ));
        let live = Arc::new(LivePolicy::new(restricted_policy()));
        let ctx = cordis_core::Context::new();
        let _live_seat = ctx
            .provide(Arc::clone(&live))
            .expect("the live policy seats");
        let _composition_seat = ctx
            .provide(Arc::clone(&composition))
            .expect("the composition seats");

        // Untrusted: the switch refuses with the trust reason, nothing
        // changes, and the withheld file rule is not smuggled in.
        let error = switch_mode(&ctx, "accept-edits").expect_err("untrusted switch refuses");
        assert!(
            error.contains("untrusted workspace"),
            "the refusal names the gate: {error}"
        );
        match live.current().decide(&tool("builtin/write")) {
            Decision::Deny { reason } => assert!(
                reason.contains("untrusted workspace"),
                "the ceiling holds: {reason}"
            ),
            other => panic!("a refused switch must change nothing: {other:?}"),
        }
        let error = switch_mode(&ctx, "yolo").expect_err("an unknown mode refuses");
        assert!(error.contains("yolo"), "names the bad mode: {error}");

        // /trust: lifts to the trusted-local posture (gateway-less),
        // writes the marker, and the label name comes back.
        let posture = trust_session(&ctx, &workspace).expect("the session trusts");
        assert_eq!(
            posture, "permissive",
            "gateway-less /trust is trusted-local"
        );
        assert!(
            workspace.join(".prax").join("trusted").is_file(),
            "the marker is written"
        );
        assert!(
            matches!(
                live.current().decide(&tool("builtin/write")),
                Decision::Allow
            ),
            "the trust posture allows the write"
        );
        assert!(
            composition.is_trusted(),
            "the gate is lifted for the session"
        );

        // Post-trust, every switch composes the file rules FIRST: the
        // operator's deny on view rides the accept-edits posture.
        switch_mode(&ctx, "accept-edits").expect("a trusted switch composes");
        assert!(
            matches!(
                live.current().decide(&tool("builtin/write")),
                Decision::Allow
            ),
            "accept-edits allows the write: {:?}",
            live.current().decide(&tool("builtin/write"))
        );
        assert!(
            matches!(
                live.current().decide(&tool("builtin/view")),
                Decision::Deny { .. }
            ),
            "the operator's file rule survives the switch: {:?}",
            live.current().decide(&tool("builtin/view"))
        );
        switch_mode(&ctx, "plan").expect("a trusted switch composes");
        match live.current().decide(&tool("builtin/run")) {
            Decision::Deny { reason } => assert!(
                reason.contains("plan mode"),
                "the plan posture's own reason rides the composed switch: {reason}"
            ),
            other => panic!("plan mode must refuse the run: {other:?}"),
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A trusted boot's composition composes the file rules from the
    /// very first switch, and a serve boot's /trust lands on `default`
    /// (the listener answers the asks) — the gateway-side shape of the
    /// same contract the gatewayless test above pins.
    #[test]
    fn a_serve_composition_trusts_into_the_default_posture() {
        use std::sync::Arc;

        let composition = Arc::new(ModeComposition::new(
            vec![Rule::exact("builtin/view", Effect::Deny)],
            true,
            true,
        ));
        let live = Arc::new(LivePolicy::new(serve_policy()));
        let posture = composition.trust(&live);
        assert_eq!(posture, "default", "serve /trust keeps the ask posture");
        assert!(
            matches!(
                live.current().decide(&tool("builtin/run")),
                Decision::Ask { .. }
            ),
            "behind a gateway, /trust leaves commands asking the human"
        );
        assert!(
            matches!(
                live.current().decide(&tool("builtin/view")),
                Decision::Deny { .. }
            ),
            "the operator's file rule composes into the trust posture"
        );
    }
}
