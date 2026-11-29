//! The mode-composition and trust seams hold: `switch_mode` and the
//! boot's [`ModeComposition`] never land on a bare mode posture, the
//! trust ceiling survives switching, `/trust` persists before it
//! lifts, and the boot dispatches on [`WorkspaceTrust`] with the file
//! rules withheld from an untrusted boot. The postures' own rule
//! content pins in the permission plugin (`modes`) and in
//! `shipped_postures_are_stable`.

use std::sync::Arc;

use cordis_core::Context;
use prax::{ModeComposition, WorkspaceTrust, boot_policy, is_trusted, switch_mode, trust_session};
use prax_contract::tool::NamespacedName;
use prax_permission_policy::LivePolicy;
use prax_permission_policy::modes::{restricted_policy, serve_policy};
use prax_permission_policy::policy::{Decision, Effect, Rule};

/// Parse a `"namespace/name"` target into the contract type.
fn tool(target: &str) -> NamespacedName {
    let (namespace, name) = target.split_once('/').expect("namespace/name target");
    NamespacedName {
        namespace: namespace.to_owned(),
        name: name.to_owned(),
    }
}

/// RED (pc1-plan-mode): the mode mapping existed only behind the
/// gateway flag — a stack without a listener (the TUI boot) had no
/// host-side way to move its live policy to another mode. Red on
/// old code: `switch_mode` did not exist.
#[test]
fn switch_mode_swaps_the_live_policy_and_refuses_unknown_names() {
    let ctx = Context::new();
    let live = Arc::new(LivePolicy::new(serve_policy()));
    let _publication = ctx
        .provide(Arc::clone(&live))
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

    let empty = Context::new();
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
/// the trusted-local posture (gateway-less) after recording the
/// directory in the operator store, and every post-trust switch
/// composes the file rules FIRST. Red on the pre-fix code through
/// its boot-level siblings (`the_mode_
/// switch_composes_the_operator_file_rules`,
/// `mode_switch_preserves_trust_in_an_untrusted_workspace`); this
/// unit form pins the composition at its own seam.
#[test]
fn mode_switch_preserves_operator_rules_and_trust() {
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
    let ctx = Context::new();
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
    // records the directory in the operator-level store, and the
    // label name comes back.
    let store = root.join("operator-store").join("trusted.toml");
    let posture = trust_session(&ctx, &store, &workspace).expect("the session trusts");
    assert_eq!(
        posture, "permissive",
        "gateway-less /trust is trusted-local"
    );
    assert!(
        is_trusted(&store, &workspace),
        "the trust store lists the launch directory"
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

/// RED (fx1-serve-permissive, live-probed): `POST /v1/mode
/// {"mode":"permissive"}` on a trusted SERVE boot returned 200 and
/// converted the listener into auto-approve — the exact posture the
/// boot itself refuses (`refused_posture` checked only the INITIAL
/// mode). The composition must refuse `permissive` whenever the
/// boot carries a gateway, mirroring the boot refusal; gateway-less
/// boots (the TUI, headless turns) keep permissive — their
/// operator's explicit /trust or headless posture IS the approval.
#[test]
fn a_gateway_composition_refuses_the_permissive_switch() {
    let serve = ModeComposition::new(Vec::new(), true, true);
    let error = serve
        .policy_for("permissive")
        .expect_err("permissive behind a gateway must refuse");
    assert!(
        error.contains("permissive") && error.contains("gateway"),
        "the refusal names the posture and the listener: {error}"
    );
    // The refusal survives the switch seam, and the live policy is
    // untouched (still the boot's ask posture).
    let live = Arc::new(LivePolicy::new(serve_policy()));
    let error = serve.switch(&live, "permissive").expect_err("refused");
    assert!(error.contains("permissive"), "{error}");
    assert!(
        matches!(
            live.current().decide(&tool("builtin/run")),
            Decision::Ask { .. }
        ),
        "a refused switch leaves the human gate in force"
    );
    // The ask-posture modes still switch behind the gateway.
    for mode in ["default", "plan", "accept-edits"] {
        assert!(
            serve.policy_for(mode).is_ok(),
            "{mode} stays switchable behind the gateway"
        );
    }

    // The gateway-less boots keep permissive: the TUI and headless
    // turns have no asker, and that pairing is the boot's own.
    let headless = ModeComposition::new(Vec::new(), false, true);
    let policy = headless
        .policy_for("permissive")
        .expect("gateway-less permissive is allowed");
    assert!(
        matches!(policy.decide(&tool("builtin/run")), Decision::Allow),
        "the headless permissive posture auto-approves commands"
    );
}

/// RED (fx1-trust-order, live-probed): `/trust` lifted the session
/// BEFORE the on-disk write — a failed write (read-only location)
/// left the operator staring at an error and an "untrusted" label
/// while the live policy was already permissive. The record is
/// persisted FIRST: a failed write returns `Err` and the session
/// stays fully restricted (fail closed).
#[test]
fn trust_persists_before_it_lifts() {
    let root = std::env::temp_dir().join(format!("prax-trust-order-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let workspace = root.join("ws");
    std::fs::create_dir_all(&workspace).expect("workspace dir");
    // An unwritable store: the parent path is a REGULAR FILE, so
    // creating the store's directory chain fails.
    let blocker = root.join("blocker");
    std::fs::write(&blocker, "a file, not a directory").expect("the blocker file");
    let store = blocker.join("prax").join("trusted.toml");

    let composition = Arc::new(ModeComposition::new(Vec::new(), false, false));
    let live = Arc::new(LivePolicy::new(restricted_policy()));
    let ctx = Context::new();
    let _live_seat = ctx
        .provide(Arc::clone(&live))
        .expect("the live policy seats");
    let _composition_seat = ctx
        .provide(Arc::clone(&composition))
        .expect("the composition seats");

    let error = trust_session(&ctx, &store, &workspace)
        .expect_err("an unwritable trust store must refuse the lift");
    assert!(
        error.contains("trust record"),
        "the refusal names the write that failed: {error}"
    );
    assert!(!composition.is_trusted(), "the session's gate did not lift");
    match live.current().decide(&tool("builtin/write")) {
        Decision::Deny { reason } => assert!(
            reason.contains("untrusted workspace"),
            "the failed lift leaves the restricted posture in force: {reason}"
        ),
        other => panic!("a failed trust write must leave the session restricted: {other:?}"),
    }
    let _ = std::fs::remove_dir_all(&root);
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

/// The boot dispatches on trust alone: untrusted → the restricted
/// posture whatever the mode says, with the operator's file rules
/// WITHHELD entirely (layering them ahead of the restricted rules
/// was the bypass); trusted → exactly the mode posture with the
/// file rules composed first. The restricted posture's own rule
/// content pins in the plugin's `modes` tests.
#[test]
fn the_boot_dispatches_on_trust_and_withholds_file_rules_when_untrusted() {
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
            boot_policy(WorkspaceTrust::Trusted, "permissive", &[]).decide(&tool("builtin/write")),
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
