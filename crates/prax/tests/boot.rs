//! Boot-contract regression tests for the composition root: the
//! refused gateway+permissive pairing, the full readiness-probe set
//! (green on the real stack), and the gateway bind error path — plus
//! the builder override points: a caller-supplied model seam, a
//! single-plugin swap, and the wrapper's equivalence to the defaults.

use std::collections::VecDeque;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use prax::BootStackBuilder;
use prax::BootedStack;
use prax::StackConfig;
use prax::contract::auth::{PrincipalId, WorkspaceId};
use prax::contract::error::Error;
use prax::contract::llm::{
    AssembledAttempt, ContentBlock, FinishReason, LlmFailure, LlmRequest, ModelClient,
    ModelClientService,
};
use prax::contract::prompt::{PromptRequest, SystemPromptSlot};
use prax::contract::session::{AgentId, SessionEventData, SessionId};
use prax::contract::tool::{Generation, ToolOutcome, ToolSnapshot};
use prax_agent_registry::registry::AgentRegistryService;
use prax_durable_react_agent_loop::ReactDriverService;
use prax_permission_policy::PermissionPlugin;
use prax_permission_policy::policy::{Effect, Policy, Rule};
use prax_sessions::core::{SessionCore, now_millis};
use prax_system_prompt::SystemPromptPlugin;

fn boot_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("prax-boot-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir boot dir");
    dir
}

/// The two bootable postures. The refused third pairing (gateway +
/// permissive) is written out literally in its own test.
#[derive(Clone, Copy)]
enum Posture {
    /// No listener; everything the stack ships is allowed.
    Headless,
    /// Listener + ask-decider; the human approves `builtin/run`.
    Serve,
}

fn config(dir: &Path, posture: Posture, port: u16) -> StackConfig {
    let (gateway, permissive) = match posture {
        Posture::Headless => (false, true),
        Posture::Serve => (true, false),
    };
    StackConfig {
        gateway,
        permissive,
        selector: false,
        workspace: dir.to_path_buf(),
        data_dir: dir.join("data"),
        port,
    }
}

#[tokio::test]
async fn gateway_permissive_pairing_is_refused() {
    // Regression: this posture used to boot green — a reachable
    // listener that auto-approves every `builtin/run`.
    let dir = boot_dir("pairing");
    let config = StackConfig {
        gateway: true,
        permissive: true,
        selector: false,
        workspace: dir.clone(),
        data_dir: dir.join("data"),
        port: 0,
    };
    let Err(error) = prax::boot_stack(&config).await else {
        panic!("gateway + permissive must refuse to boot");
    };
    assert!(error.contains("permissive"), "names the refusal: {error}");
}

#[tokio::test]
async fn headless_stack_boots_green_under_the_full_probe_set() {
    // Guards the expanded readiness probes: every probe must pass
    // against the REAL plugin set, or headless boots break.
    let dir = boot_dir("headless");
    let stack = prax::boot_stack(&config(&dir, Posture::Headless, 0))
        .await
        .expect("headless boot");
    stack.host.shutdown().await.expect("clean teardown");
}

#[tokio::test]
async fn booted_registry_advertises_the_delegation_tools() {
    // The orchestration plugin applies through the lifecycle inside the
    // fail-closed boot transaction: after a real boot, the registry
    // snapshot must advertise both delegation tools.
    let dir = boot_dir("delegation");
    let stack = prax::boot_stack(&config(&dir, Posture::Headless, 0))
        .await
        .expect("headless boot");
    let slot = stack
        .ctx
        .try_service::<prax::contract::tool::ToolRegistrySlot>()
        .expect("registry slot resolves after boot");
    let names: Vec<String> = slot
        .registry
        .snapshot()
        .schemas
        .iter()
        .map(|schema| schema.name.to_string())
        .collect();
    assert!(
        names.contains(&"tool-subagent/task".to_owned()),
        "booted registry advertises `task`: {names:?}"
    );
    assert!(
        names.contains(&"tool-workflow/workflow".to_owned()),
        "booted registry advertises `workflow`: {names:?}"
    );
    stack.host.shutdown().await.expect("clean teardown");
}

/// The delegation and control tools must be advertised by the frozen
/// registry snapshot of a REAL boot — mounted through the same
/// composition root the CLI and the TUI use, not only in tests.
#[tokio::test]
async fn mounted_tools_appear_in_the_registry_snapshot_after_boot() {
    let dir = boot_dir("mounts");
    let stack = prax::boot_stack(&config(&dir, Posture::Headless, 0))
        .await
        .expect("headless boot");
    let registry = stack
        .ctx
        .try_service::<prax::contract::tool::ToolRegistrySlot>()
        .expect("the tool registry is probed at boot");
    let snapshot = registry.registry.snapshot();
    let names: Vec<String> = snapshot
        .schemas
        .iter()
        .map(|schema| schema.name.to_string())
        .collect();
    assert!(
        names.contains(&"tool-subagent/task".to_owned()),
        "delegation is mounted: {names:?}"
    );
    assert!(
        names.contains(&"tool-subagent/list".to_owned()),
        "`subagent.list` is mounted: {names:?}"
    );
    assert!(
        names.contains(&"tool-subagent/interrupt".to_owned()),
        "`subagent.interrupt` is mounted: {names:?}"
    );
    stack.host.shutdown().await.expect("clean teardown");
}

#[tokio::test]
async fn serve_stack_boots_green_and_binds_the_gateway() {
    let dir = boot_dir("serve");
    let stack = prax::boot_stack(&config(&dir, Posture::Serve, 0))
        .await
        .expect("serve boot");
    assert!(stack.addr.is_some(), "bound address reported");
    assert!(stack.listener.is_some() && stack.app.is_some());
    stack.host.shutdown().await.expect("clean teardown");
}

#[tokio::test]
async fn a_blocked_gateway_bind_fails_with_a_clear_error() {
    let squatter = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("squatter");
    let port = squatter.local_addr().expect("addr").port();
    let dir = boot_dir("blocked");
    let Err(error) = prax::boot_stack(&config(&dir, Posture::Serve, port)).await else {
        panic!("a blocked bind must fail the boot");
    };
    assert!(
        error.contains("cannot bind"),
        "the error names the bind failure: {error}"
    );
    drop(squatter);
}

/// A scripted model: replies in PUSH ORDER; when the script runs dry it
/// answers "done" (a miscounted script fails the flow loudly, not by
/// hanging). This is exactly what booting a test used to require
/// forking boot internals for.
struct ScriptedModel {
    /// The queued replies in play order.
    replies: Mutex<VecDeque<String>>,
}

impl ScriptedModel {
    fn with_replies(replies: &[&str]) -> Self {
        Self {
            replies: Mutex::new(replies.iter().map(|reply| (*reply).to_owned()).collect()),
        }
    }
}

impl ModelClient for ScriptedModel {
    fn complete<'a>(
        &'a self,
        _request: &'a LlmRequest,
    ) -> Pin<Box<dyn Future<Output = Result<AssembledAttempt, LlmFailure>> + Send + 'a>> {
        Box::pin(async move {
            let reply = self
                .replies
                .lock()
                .expect("script lock")
                .pop_front()
                .unwrap_or_else(|| "done".to_owned());
            Ok(AssembledAttempt {
                content: vec![ContentBlock::Text { text: reply }],
                finish: FinishReason::Stop,
                usage: None,
                chunks: Vec::new(),
            })
        })
    }
}

#[tokio::test]
async fn builder_with_custom_model_client_boots_and_serves_a_turn() {
    // The red-team rig need: script the model through the REAL boot —
    // full plugin set, readiness probes, fail-closed transaction — and
    // serve one turn off the scripted seam. This used to require
    // forking ~120 lines of boot internals; now it is one override.
    let dir = boot_dir("scripted");
    let stack = BootStackBuilder::new(config(&dir, Posture::Headless, 0))
        .model_client(Arc::new(ScriptedModel::with_replies(&["scripted reply"])))
        .build()
        .await
        .expect("scripted boot");
    let agents = stack
        .ctx
        .try_service::<AgentRegistryService>()
        .expect("agent registry resolves after boot");
    let driver = stack
        .ctx
        .try_service::<ReactDriverService>()
        .expect("driver resolves after boot");
    let agent = agents
        .create(PrincipalId("operator".to_owned()), now_millis())
        .expect("agent creation");
    let report = driver
        .driver
        .run_turn(agent.id, &agent.session, "ping")
        .await
        .expect("one scripted turn");
    assert_eq!(
        report.final_text, "scripted reply",
        "the turn rode the scripted seam, not the OpenAI provider"
    );
    stack.host.shutdown().await.expect("clean teardown");
}

#[tokio::test]
async fn builder_plugin_override_swaps_one_plugin() {
    // Swap ONE registered plugin (the default system-prompt assembler
    // for one with a different identity) and prove the swap is in force
    // after a real boot — same registry key, same spawn order, only the
    // published service differs.
    let dir = boot_dir("override");
    let stack = BootStackBuilder::new(config(&dir, Posture::Headless, 0))
        .plugin_override("system-prompt", SystemPromptPlugin::new("OverridePrompt"))
        .build()
        .await
        .expect("overridden boot");
    let slot = stack
        .ctx
        .try_service::<SystemPromptSlot>()
        .expect("the prompt slot resolves after boot");
    let snapshot = ToolSnapshot {
        generation: Generation(1),
        version: 1,
        schemas: Vec::new(),
    };
    let request = PromptRequest {
        principal: PrincipalId("operator".to_owned()),
        workspace: WorkspaceId("workspace".to_owned()),
        agent: AgentId(agent_id_for_test()),
        extra_instructions: Vec::new(),
    };
    let prompt = slot.prompt.assemble(&request, &snapshot);
    assert!(
        prompt.text.contains("You are OverridePrompt"),
        "the override assembler is in force: {}",
        prompt.text
    );
    assert!(
        !prompt.text.contains("You are Prax"),
        "the default assembler is gone: {}",
        prompt.text
    );
    stack.host.shutdown().await.expect("clean teardown");
}

#[tokio::test]
async fn boot_stack_wrapper_behaves_identically() {
    // `boot_stack` is a thin wrapper over the builder's defaults: the
    // same plugins in the same spawn order, the same seam resolvable.
    // (The wrapper-path tests above stay unchanged and green.)
    let stack_dir = boot_dir("wrapper-stack");
    let built_dir = boot_dir("wrapper-builder");
    let stack = prax::boot_stack(&config(&stack_dir, Posture::Headless, 0))
        .await
        .expect("wrapper boot");
    let built = BootStackBuilder::new(config(&built_dir, Posture::Headless, 0))
        .build()
        .await
        .expect("builder boot");
    let wrapper_keys: Vec<&str> = stack
        .host
        .roster()
        .iter()
        .map(|(key, _)| key.as_str())
        .collect();
    let builder_keys: Vec<&str> = built
        .host
        .roster()
        .iter()
        .map(|(key, _)| key.as_str())
        .collect();
    assert_eq!(wrapper_keys, builder_keys, "identical plugins, same order");
    assert!(
        stack.ctx.try_service::<ModelClientService>().is_ok(),
        "the wrapper path still publishes the model seam"
    );
    assert!(
        built.ctx.try_service::<ModelClientService>().is_ok(),
        "the builder path publishes the model seam too"
    );
    stack.host.shutdown().await.expect("clean teardown");
    built.host.shutdown().await.expect("clean teardown");
}

#[tokio::test]
async fn builder_refuses_the_gateway_permissive_pairing() {
    // The SAME invariant through the builder path: an override (or any
    // override combination) never relaxes the refused posture.
    let dir = boot_dir("builder-pairing");
    let Err(error) = BootStackBuilder::new(StackConfig {
        gateway: true,
        permissive: true,
        selector: false,
        workspace: dir.clone(),
        data_dir: dir.join("data"),
        port: 0,
    })
    .build()
    .await
    else {
        panic!("gateway + permissive must refuse to boot through the builder");
    };
    assert!(error.contains("permissive"), "names the refusal: {error}");
}

#[tokio::test]
async fn builder_refuses_an_unknown_plugin_override() {
    // Overrides replace one registered plugin; a key the defaults do
    // not register is a refused boot (fail-closed, before anything
    // spawns) — never a silently ignored override.
    let dir = boot_dir("builder-unknown-override");
    let Err(error) = BootStackBuilder::new(config(&dir, Posture::Headless, 0))
        .plugin_override("no-such-plugin", SystemPromptPlugin::new("X"))
        .build()
        .await
    else {
        panic!("an override naming an unregistered plugin must refuse the boot");
    };
    assert!(
        error.contains("no-such-plugin"),
        "names the unknown key: {error}"
    );
}

/// A throwaway agent id for prompt-assembly fixtures (never booted).
fn agent_id_for_test() -> uuid::Uuid {
    uuid::Uuid::new_v4()
}

// ---------- the executor-level policy gate engages through the boot ----------
//
// The executor plugin used to resolve the policy gate at APPLY time and
// silently publish an ungated executor when it was absent — and the
// permission plugin publishes the gate AFTER the executor applies, so
// the gate never attached in any shipped boot. These tests drive the
// REAL builder in both postures.

/// A scripted model over prebuilt attempts — tool calls included.
/// Plays in push order; when the script runs dry it answers "done"
/// (a miscounted script fails the flow loudly, not by hanging).
struct ScriptedAttempts {
    /// The queued attempts in play order.
    attempts: Mutex<VecDeque<AssembledAttempt>>,
}

impl ScriptedAttempts {
    fn with(attempts: Vec<AssembledAttempt>) -> Self {
        Self {
            attempts: Mutex::new(attempts.into()),
        }
    }
}

impl ModelClient for ScriptedAttempts {
    fn complete<'a>(
        &'a self,
        _request: &'a LlmRequest,
    ) -> Pin<Box<dyn Future<Output = Result<AssembledAttempt, LlmFailure>> + Send + 'a>> {
        Box::pin(async move {
            let next = self.attempts.lock().expect("script lock").pop_front();
            Ok(next.unwrap_or_else(|| AssembledAttempt {
                content: vec![ContentBlock::Text {
                    text: "done".to_owned(),
                }],
                finish: FinishReason::Stop,
                usage: None,
                chunks: Vec::new(),
            }))
        })
    }
}

/// One assistant attempt calling a single tool with raw JSON arguments.
fn tool_call_attempt(name: &str, arguments: &str) -> AssembledAttempt {
    AssembledAttempt {
        content: vec![ContentBlock::ToolCall {
            id: prax::contract::tool::ToolCallId(format!("call-{}", uuid::Uuid::new_v4())),
            name: name.to_owned(),
            arguments: arguments.to_owned(),
        }],
        finish: FinishReason::ToolCalls,
        usage: None,
        chunks: Vec::new(),
    }
}

/// The committed ledger of a booted session, as plain event data.
fn ledger(stack: &BootedStack, session: &SessionId) -> Vec<SessionEventData> {
    let sessions = stack
        .ctx
        .try_service::<SessionCore>()
        .expect("the session core resolves after boot");
    let handle = sessions.open(session).expect("open the session log");
    handle
        .events(None)
        .into_iter()
        .map(|event| event.data)
        .collect()
}

/// The gate must EXECUTE a deny rule through the real serve boot: a
/// scripted model calls `tool-workflow/workflow` under an explicit
/// deny rule (a single-plugin override of the permission plugin — the
/// shipped serve posture's deny-by-default for unlisted namespaces,
/// pinned literally so the test targets the gate mechanics), and the
/// call must settle as `SecurityDenied` IN the ledger with the workflow
/// engine never started. Red on the pre-fix code: the executor plugin
/// resolved the gate at apply time — before the permission plugin
/// published it — so the shipped executor ran ungated and the call
/// dispatched.
#[tokio::test]
async fn serve_boot_executes_a_deny_rule_as_security_denied() {
    let dir = boot_dir("serve-deny-gate");
    let deny_workflow = Policy::from_rules(
        vec![Rule::exact("tool-workflow/workflow", Effect::Deny)],
        Effect::Deny,
    );
    let stack = BootStackBuilder::new(config(&dir, Posture::Serve, 0))
        .model_client(Arc::new(ScriptedAttempts::with(vec![tool_call_attempt(
            "tool-workflow/workflow",
            "{}",
        )])))
        .plugin_override("permission-policy", PermissionPlugin::new(deny_workflow))
        .build()
        .await
        .expect("serve boot");
    let agents = stack
        .ctx
        .try_service::<AgentRegistryService>()
        .expect("agent registry resolves after boot");
    let driver = stack
        .ctx
        .try_service::<ReactDriverService>()
        .expect("driver resolves after boot");
    let agent = agents
        .create(PrincipalId("operator".to_owned()), now_millis())
        .expect("agent creation");
    let report = driver
        .driver
        .run_turn(agent.id, &agent.session, "run the workflow")
        .await
        .expect("one scripted turn");
    assert_eq!(report.steps, 2, "the tool step plus the final answer");
    let events = ledger(&stack, &agent.session);
    let outcomes: Vec<&ToolOutcome> = events
        .iter()
        .filter_map(|event| match event {
            SessionEventData::ToolResult { outcome, .. } => Some(outcome),
            _ => None,
        })
        .collect();
    assert_eq!(
        outcomes.len(),
        1,
        "exactly one settled call in the ledger: {outcomes:?}"
    );
    assert!(
        matches!(
            outcomes[0],
            ToolOutcome::Failed {
                error: Error::SecurityDenied { .. },
                ..
            }
        ),
        "the deny rule executed as SecurityDenied: {:?}",
        outcomes[0]
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, SessionEventData::Workflow(_))),
        "the workflow engine never started: {events:?}"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, SessionEventData::Operation(_))),
        "no external effect was ledgered: {events:?}"
    );
    stack.host.shutdown().await.expect("clean teardown");
}

/// Guard the fail-closed fix against over-blocking: the shipped
/// headless boot mounts its policy and the executor resolves it at
/// execute time, so a builtin read the policy ALLOWS still runs
/// end-to-end — its real output lands in the ledger, refused by
/// nothing.
#[tokio::test]
async fn permissive_boot_still_allows_builtin_tools() {
    let dir = boot_dir("permissive-allows");
    std::fs::write(dir.join("note.txt"), "battery histogram").expect("workspace file");
    let stack = BootStackBuilder::new(config(&dir, Posture::Headless, 0))
        .model_client(Arc::new(ScriptedAttempts::with(vec![tool_call_attempt(
            "builtin/view",
            r#"{"path":"note.txt"}"#,
        )])))
        .build()
        .await
        .expect("headless boot");
    let agents = stack
        .ctx
        .try_service::<AgentRegistryService>()
        .expect("agent registry resolves after boot");
    let driver = stack
        .ctx
        .try_service::<ReactDriverService>()
        .expect("driver resolves after boot");
    let agent = agents
        .create(PrincipalId("operator".to_owned()), now_millis())
        .expect("agent creation");
    driver
        .driver
        .run_turn(agent.id, &agent.session, "view the note")
        .await
        .expect("one scripted turn");
    let events = ledger(&stack, &agent.session);
    let outcomes: Vec<&ToolOutcome> = events
        .iter()
        .filter_map(|event| match event {
            SessionEventData::ToolResult { outcome, .. } => Some(outcome),
            _ => None,
        })
        .collect();
    assert_eq!(
        outcomes.len(),
        1,
        "exactly one settled call in the ledger: {outcomes:?}"
    );
    let ToolOutcome::Succeeded { content, .. } = outcomes[0] else {
        panic!("the allowed builtin tool ran to success: {:?}", outcomes[0]);
    };
    assert!(
        content.iter().any(|block| match block {
            ContentBlock::Text { text } => text.contains("battery histogram"),
            _ => false,
        }),
        "the tool read the real workspace file: {content:?}"
    );
    assert!(
        !events.iter().any(|event| matches!(
            event,
            SessionEventData::ToolResult {
                outcome: ToolOutcome::Failed {
                    error: Error::SecurityDenied { .. },
                    ..
                },
                ..
            }
        )),
        "nothing was refused in the permissive posture: {events:?}"
    );
    stack.host.shutdown().await.expect("clean teardown");
}
