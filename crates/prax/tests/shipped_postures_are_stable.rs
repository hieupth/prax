//! The shipped permission postures are stable: every posture the stack
//! can boot or switch to — each known mode trusted and untrusted, the
//! operator's file rules composed and withheld, the two engine presets,
//! and the `/trust` postures — serialises to the exact text of
//! [`EXPECTED`], the committed golden. A changed row (target, effect,
//! order, reason, or default) fails here, so mode content can move
//! between crates without its rules silently drifting.

use prax::{ModeComposition, WorkspaceTrust, boot_policy};
use prax_permission_policy::LivePolicy;
use prax_permission_policy::policy::{Effect, Policy, Rule};

/// The shipped mode vocabulary (`prax.toml [policy] mode`, `PRAX_MODE`,
/// and the gateway's `POST /v1/mode` names), pinned here independently
/// of the code that owns it.
const MODES: [&str; 4] = ["default", "permissive", "plan", "accept-edits"];

/// The operator file rules the composed rows carry: one deny and one
/// allow, in evaluation order, to pin the file-rules-first layering.
fn sample_file_rules() -> Vec<Rule> {
    vec![
        Rule::exact("builtin/view", Effect::Deny),
        Rule::exact("mcp/*", Effect::Allow),
    ]
}

/// The word one effect renders as.
fn effect_word(effect: Effect) -> &'static str {
    match effect {
        Effect::Allow => "allow",
        Effect::Ask => "ask",
        Effect::Deny => "deny",
        // `Effect` is `#[non_exhaustive]`; a new kind must extend this
        // net deliberately instead of rendering as an unknown word.
        _ => unreachable!("a new Effect kind must extend the stability net"),
    }
}

/// Render one policy: the default effect, then every rule in
/// evaluation order with its target, effect, and reason override.
fn render(policy: &Policy) -> String {
    let mut text = String::from("default ");
    text.push_str(effect_word(policy.default_effect()));
    text.push('\n');
    for rule in policy.rules() {
        text.push_str(&rule.target);
        text.push(' ');
        text.push_str(effect_word(rule.effect));
        if let Some(reason) = &rule.reason {
            text.push_str(" reason=");
            text.push_str(reason);
        }
        text.push('\n');
    }
    text
}

/// Every shipped posture, as `== name ==` headers over rendered rules.
fn posture_table() -> String {
    let mut entries: Vec<(String, String)> = Vec::new();
    for mode in MODES {
        entries.push((
            format!("boot {mode} trusted"),
            render(&boot_policy(WorkspaceTrust::Trusted, mode, &[])),
        ));
        entries.push((
            format!("boot {mode} untrusted"),
            render(&boot_policy(WorkspaceTrust::Untrusted, mode, &[])),
        ));
    }
    entries.push((
        "boot default trusted, operator file rules composed first".to_owned(),
        render(&boot_policy(
            WorkspaceTrust::Trusted,
            "default",
            &sample_file_rules(),
        )),
    ));
    entries.push((
        "boot permissive untrusted, operator file rules withheld".to_owned(),
        render(&boot_policy(
            WorkspaceTrust::Untrusted,
            "permissive",
            &sample_file_rules(),
        )),
    ));
    entries.push((
        "preset workspace-write".to_owned(),
        render(&Policy::workspace_write()),
    ));
    entries.push((
        "preset danger-full-access".to_owned(),
        render(&Policy::danger_full_access()),
    ));
    for (gateway, name) in [(true, "behind a gateway"), (false, "gateway-less")] {
        let composition = ModeComposition::new(sample_file_rules(), gateway, true);
        let live = LivePolicy::new(Policy::danger_full_access());
        let posture = composition.trust(&live);
        entries.push((
            format!("/trust {name} -> {posture}"),
            render(&live.current()),
        ));
    }
    let mut table = String::new();
    for (name, body) in &entries {
        table.push_str("== ");
        table.push_str(name);
        table.push_str(" ==\n");
        table.push_str(body);
    }
    table
}

/// The committed golden: every shipped posture's rules, verbatim,
/// captured from the pre-move code paths. Regress this text only
/// through a deliberate, reviewed change to a posture.
const EXPECTED: &str = r"== boot default trusted ==
default deny
builtin/read allow
builtin/view allow
builtin/find allow
builtin/search allow
builtin/task_output allow
skill/* allow
tool-subagent/* allow
tool-workflow/* allow
builtin/todo allow
builtin/rewind ask
builtin/run ask
builtin/write ask
builtin/edit ask
== boot default untrusted ==
default deny
builtin/read allow
builtin/view allow
builtin/find allow
builtin/search allow
tool-subagent/* deny reason=untrusted workspace: read-only until /trust confirms it (or PRAX_TRUST=1)
tool-workflow/* deny reason=untrusted workspace: read-only until /trust confirms it (or PRAX_TRUST=1)
skill/* deny reason=untrusted workspace: read-only until /trust confirms it (or PRAX_TRUST=1)
builtin/write deny reason=untrusted workspace: read-only until /trust confirms it (or PRAX_TRUST=1)
builtin/edit deny reason=untrusted workspace: read-only until /trust confirms it (or PRAX_TRUST=1)
builtin/run deny reason=untrusted workspace: read-only until /trust confirms it (or PRAX_TRUST=1)
builtin/rewind deny reason=untrusted workspace: read-only until /trust confirms it (or PRAX_TRUST=1)
builtin/task_output deny reason=untrusted workspace: read-only until /trust confirms it (or PRAX_TRUST=1)
builtin/todo allow
== boot permissive trusted ==
default deny
builtin/* allow
skill/* allow
tool-subagent/* allow
tool-workflow/* allow
== boot permissive untrusted ==
default deny
builtin/read allow
builtin/view allow
builtin/find allow
builtin/search allow
tool-subagent/* deny reason=untrusted workspace: read-only until /trust confirms it (or PRAX_TRUST=1)
tool-workflow/* deny reason=untrusted workspace: read-only until /trust confirms it (or PRAX_TRUST=1)
skill/* deny reason=untrusted workspace: read-only until /trust confirms it (or PRAX_TRUST=1)
builtin/write deny reason=untrusted workspace: read-only until /trust confirms it (or PRAX_TRUST=1)
builtin/edit deny reason=untrusted workspace: read-only until /trust confirms it (or PRAX_TRUST=1)
builtin/run deny reason=untrusted workspace: read-only until /trust confirms it (or PRAX_TRUST=1)
builtin/rewind deny reason=untrusted workspace: read-only until /trust confirms it (or PRAX_TRUST=1)
builtin/task_output deny reason=untrusted workspace: read-only until /trust confirms it (or PRAX_TRUST=1)
builtin/todo allow
== boot plan trusted ==
default deny
builtin/read allow
builtin/view allow
builtin/find allow
builtin/search allow
skill/* allow
tool-subagent/* deny reason=plan mode: read-only until the plan is approved
tool-workflow/* deny reason=plan mode: read-only until the plan is approved
builtin/write deny reason=plan mode: read-only until the plan is approved
builtin/edit deny reason=plan mode: read-only until the plan is approved
builtin/run deny reason=plan mode: read-only until the plan is approved
builtin/todo allow
builtin/task_output allow
builtin/rewind deny reason=plan mode: read-only until the plan is approved
== boot plan untrusted ==
default deny
builtin/read allow
builtin/view allow
builtin/find allow
builtin/search allow
tool-subagent/* deny reason=untrusted workspace: read-only until /trust confirms it (or PRAX_TRUST=1)
tool-workflow/* deny reason=untrusted workspace: read-only until /trust confirms it (or PRAX_TRUST=1)
skill/* deny reason=untrusted workspace: read-only until /trust confirms it (or PRAX_TRUST=1)
builtin/write deny reason=untrusted workspace: read-only until /trust confirms it (or PRAX_TRUST=1)
builtin/edit deny reason=untrusted workspace: read-only until /trust confirms it (or PRAX_TRUST=1)
builtin/run deny reason=untrusted workspace: read-only until /trust confirms it (or PRAX_TRUST=1)
builtin/rewind deny reason=untrusted workspace: read-only until /trust confirms it (or PRAX_TRUST=1)
builtin/task_output deny reason=untrusted workspace: read-only until /trust confirms it (or PRAX_TRUST=1)
builtin/todo allow
== boot accept-edits trusted ==
default deny
builtin/read allow
builtin/write allow
builtin/edit allow
builtin/view allow
builtin/find allow
builtin/search allow
skill/* allow
tool-subagent/* allow
tool-workflow/* allow
builtin/todo allow
builtin/rewind allow
builtin/task_output allow
builtin/run ask
== boot accept-edits untrusted ==
default deny
builtin/read allow
builtin/view allow
builtin/find allow
builtin/search allow
tool-subagent/* deny reason=untrusted workspace: read-only until /trust confirms it (or PRAX_TRUST=1)
tool-workflow/* deny reason=untrusted workspace: read-only until /trust confirms it (or PRAX_TRUST=1)
skill/* deny reason=untrusted workspace: read-only until /trust confirms it (or PRAX_TRUST=1)
builtin/write deny reason=untrusted workspace: read-only until /trust confirms it (or PRAX_TRUST=1)
builtin/edit deny reason=untrusted workspace: read-only until /trust confirms it (or PRAX_TRUST=1)
builtin/run deny reason=untrusted workspace: read-only until /trust confirms it (or PRAX_TRUST=1)
builtin/rewind deny reason=untrusted workspace: read-only until /trust confirms it (or PRAX_TRUST=1)
builtin/task_output deny reason=untrusted workspace: read-only until /trust confirms it (or PRAX_TRUST=1)
builtin/todo allow
== boot default trusted, operator file rules composed first ==
default deny
builtin/view deny
mcp/* allow
builtin/read allow
builtin/view allow
builtin/find allow
builtin/search allow
builtin/task_output allow
skill/* allow
tool-subagent/* allow
tool-workflow/* allow
builtin/todo allow
builtin/rewind ask
builtin/run ask
builtin/write ask
builtin/edit ask
== boot permissive untrusted, operator file rules withheld ==
default deny
builtin/read allow
builtin/view allow
builtin/find allow
builtin/search allow
tool-subagent/* deny reason=untrusted workspace: read-only until /trust confirms it (or PRAX_TRUST=1)
tool-workflow/* deny reason=untrusted workspace: read-only until /trust confirms it (or PRAX_TRUST=1)
skill/* deny reason=untrusted workspace: read-only until /trust confirms it (or PRAX_TRUST=1)
builtin/write deny reason=untrusted workspace: read-only until /trust confirms it (or PRAX_TRUST=1)
builtin/edit deny reason=untrusted workspace: read-only until /trust confirms it (or PRAX_TRUST=1)
builtin/run deny reason=untrusted workspace: read-only until /trust confirms it (or PRAX_TRUST=1)
builtin/rewind deny reason=untrusted workspace: read-only until /trust confirms it (or PRAX_TRUST=1)
builtin/task_output deny reason=untrusted workspace: read-only until /trust confirms it (or PRAX_TRUST=1)
builtin/todo allow
== preset workspace-write ==
default deny
builtin/read allow
builtin/write allow
builtin/edit allow
builtin/view allow
builtin/find allow
builtin/search allow
skill/* allow
tool-subagent/* allow
tool-workflow/* allow
builtin/todo allow
builtin/rewind allow
builtin/task_output allow
builtin/run ask
== preset danger-full-access ==
default deny
* allow
== /trust behind a gateway -> default ==
default deny
builtin/view deny
mcp/* allow
builtin/read allow
builtin/view allow
builtin/find allow
builtin/search allow
builtin/task_output allow
skill/* allow
tool-subagent/* allow
tool-workflow/* allow
builtin/todo allow
builtin/rewind ask
builtin/run ask
builtin/write ask
builtin/edit ask
== /trust gateway-less -> permissive ==
default deny
builtin/view deny
mcp/* allow
builtin/* allow
skill/* allow
tool-subagent/* allow
tool-workflow/* allow
";

/// The shipped postures match the golden byte for byte; a mismatch
/// names the changed posture through `assert_eq`'s diff.
#[test]
fn shipped_postures_are_stable() {
    assert_eq!(
        posture_table(),
        EXPECTED,
        "a shipped posture changed without its golden being re-reviewed"
    );
}
