//! The composition and trust logic over the shipped mode postures: the
//! operator's file rules, the trust gate, and the boot's gateway
//! posture, composed into every runtime seam. The postures themselves —
//! what each permission mode allows — live in the permission plugin's
//! `modes` module, re-exported here so existing paths keep working.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use cordis_core::Context;
use prax_permission_policy::LivePolicy;
use prax_permission_policy::policy::{Policy, Rule};

pub(crate) use prax_permission_policy::modes::{
    KNOWN_MODES, initial_policy, mode_policy, restricted_policy,
};

/// Whether the booting workspace is trusted for full-posture effects —
/// the two-variant enum (not a bool) so the boot call site reads by
/// name. Computed by the composition root from
/// [`crate::config::workspace_trusted`] (the operator-level trust
/// store, or `PRAX_TRUST=1` for CI).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum WorkspaceTrust {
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
pub fn boot_policy(trust: WorkspaceTrust, mode: &str, file_rules: &[Rule]) -> Policy {
    match trust {
        WorkspaceTrust::Untrusted => restricted_policy(),
        WorkspaceTrust::Trusted => initial_policy(mode, file_rules),
    }
}

/// Why an untrusted session refuses a mode switch: the ceiling must
/// survive switching, and an honest refusal beats a silent swap that
/// stays restricted while the label claims otherwise.
const UNTRUSTED_SWITCH_REFUSAL: &str = "untrusted workspace: confirm it with /trust before switching modes \
     (or set PRAX_TRUST=1 where no dialog is possible)";

/// Why a serve boot refuses the `permissive` switch at ANY point in
/// the session (fx1-serve-permissive): `permissive` auto-approves
/// `builtin/run`, and behind a reachable listener that is exactly the
/// posture the boot itself refuses (`refused_posture` — one token-less
/// request must not convert the human gate into auto-approve).
const SERVE_PERMISSIVE_REFUSAL: &str = "refused: \"permissive\" behind a gateway listens on the \
     network while auto-approving every `builtin/run` — serve mode keeps the human \
     gate (switch to default, plan, or accept-edits)";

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
    /// trusted or the operator ran `/trust` in this session. Arc'd so
    /// the composition can hand readers a live handle (the driver's
    /// prompt-input gate) instead of a copied snapshot — the
    /// composition stays the single source of the fact.
    trusted: std::sync::Arc<AtomicBool>,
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
            trusted: std::sync::Arc::new(AtomicBool::new(trusted)),
        }
    }

    /// Whether the workspace is trusted in this session.
    #[must_use]
    pub fn is_trusted(&self) -> bool {
        self.trusted.load(Ordering::SeqCst)
    }

    /// A live handle on the trust fact — the same cell [`ModeComposition::is_trusted`]
    /// reads, so a holder sees every later `/trust` lift. The
    /// composition root hands this to the agent loop's prompt-input
    /// gate: file-derived prompt content (workspace instructions, the
    /// skill catalogue) may only reach the model once the workspace is
    /// trusted, and it must appear from the FIRST step after the lift.
    #[must_use]
    pub fn trust_source(&self) -> std::sync::Arc<AtomicBool> {
        std::sync::Arc::clone(&self.trusted)
    }

    /// The composed policy a switch to `mode` installs: an unknown mode
    /// refuses with the honest reason; `permissive` behind this boot's
    /// gateway refuses with the serve-posture reason (the live
    /// counterpart of the boot's own refusal); an untrusted workspace
    /// refuses with the trust reason (the ceiling survives switching);
    /// a trusted one composes the file rules FIRST, then the mode's
    /// own rules — never a bare mode posture.
    ///
    /// # Errors
    ///
    /// The refused switches — an unknown mode, a serve-boot
    /// `permissive`, or an untrusted workspace — as human-readable
    /// reasons.
    pub fn policy_for(&self, mode: &str) -> Result<Policy, String> {
        if !KNOWN_MODES.contains(&mode) {
            return Err(format!(
                "unknown mode \"{mode}\" (known: {})",
                KNOWN_MODES.join(", ")
            ));
        }
        if self.gateway && mode == "permissive" {
            return Err(SERVE_PERMISSIVE_REFUSAL.to_owned());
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
    /// CALLER has already persisted the trust record (see
    /// [`trust_session`], which writes BEFORE calling this — the
    /// fail-closed order, so a failed write never lifts).
    pub fn trust(&self, live: &LivePolicy) -> &'static str {
        let (name, policy) = self.trust_posture();
        self.trusted.store(true, Ordering::SeqCst);
        live.swap(policy);
        name
    }
}

/// The `/trust` flow for a live session (the TUI seam): persist the
/// operator-level trust record FIRST, then lift the live policy
/// through the boot's composition. The order is the fail-closed one
/// (fx1-trust-order): a failed write returns `Err` and the session
/// stays fully restricted, where a lift-first order would leave the
/// session permissive behind an error and an "untrusted" label. Returns the
/// posture name the live policy now carries (`default` behind a
/// gateway, `permissive` in a gateway-less boot) so callers can label
/// honestly.
///
/// # Errors
///
/// No live policy or no [`ModeComposition`] behind `ctx` (nothing
/// happened), or the trust-store write refused (the session stays
/// restricted) — human-readable.
pub fn trust_session(
    ctx: &Context,
    trust_store: &Path,
    launch_dir: &Path,
) -> Result<String, String> {
    let live = ctx
        .try_service::<LivePolicy>()
        .map_err(|error| format!("no live policy in this stack: {error}"))?;
    let composition = ctx
        .try_service::<ModeComposition>()
        .map_err(|error| format!("no mode composition in this stack: {error}"))?;
    crate::config::write_trust(trust_store, launch_dir)
        .map_err(|error| format!("could not write the trust record: {error}"))?;
    let posture = composition.trust(&live);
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
