//! Boot-contract regression tests for the composition root: the
//! refused gateway+permissive pairing, the full readiness-probe set
//! (green on the real stack), and the gateway bind error path — plus
//! the builder override point (a caller-supplied model seam) and the
//! wrapper's equivalence to the defaults.

use std::collections::VecDeque;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use prax::BootStackBuilder;
use prax::BootedStack;
use prax::StackConfig;
use prax::contract::auth::PrincipalId;
use prax::contract::error::Error;
use prax::contract::llm::{
    AssembledAttempt, ContentBlock, FinishReason, LlmFailure, LlmRequest, ModelClient,
    ModelClientService,
};
use prax::contract::session::{AgentId, SessionEventData, SessionId};
use prax::contract::terminal::TerminalExecutorService;
use prax::contract::tool::ToolOutcome;
use prax::contract::turn::TurnDriverSlot;
use prax_contract::session::{AgentRegistrySlot, SessionStoreSlot};
use prax_permission_policy::policy::{Effect, Rule};
use prax_sessions::core::now_millis;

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
        workspace: dir.to_path_buf(),
        data_dir: dir.join("data"),
        port,
        token: None,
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
        workspace: dir.clone(),
        data_dir: dir.join("data"),
        port: 0,
        token: None,
    };
    let Err(error) = prax::boot_stack(&config).await else {
        panic!("gateway + permissive must refuse to boot");
    };
    assert!(error.contains("permissive"), "names the refusal: {error}");
}

#[tokio::test]
async fn headless_stack_boots_green_under_the_full_step_set() {
    // Guards the full step set: every construction step must succeed
    // against the REAL shipped set, or headless boots break.
    let dir = boot_dir("headless");
    let stack = prax::boot_stack(&config(&dir, Posture::Headless, 0))
        .await
        .expect("headless boot");
    stack.teardown.shutdown();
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
    stack.teardown.shutdown();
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
    stack.teardown.shutdown();
}

#[tokio::test]
async fn serve_stack_boots_green_and_binds_the_gateway() {
    let dir = boot_dir("serve");
    let stack = prax::boot_stack(&config(&dir, Posture::Serve, 0))
        .await
        .expect("serve boot");
    assert!(stack.addr.is_some(), "bound address reported");
    assert!(stack.listener.is_some() && stack.app.is_some());
    stack.teardown.shutdown();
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
    // every plugin the shipped constructor builds, fail-closed step
    // order — and serve one turn off the scripted seam. This used to
    // require forking ~120 lines of boot internals; now it is one knob.
    let dir = boot_dir("scripted");
    let stack = BootStackBuilder::new(config(&dir, Posture::Headless, 0))
        .model_client(Arc::new(ScriptedModel::with_replies(&["scripted reply"])))
        .build()
        .await
        .expect("scripted boot");
    let agents = stack
        .ctx
        .try_service::<AgentRegistrySlot>()
        .expect("agent registry resolves after boot");
    let driver = stack
        .ctx
        .try_service::<TurnDriverSlot>()
        .expect("driver resolves after boot");
    let agent = agents
        .registry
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
    stack.teardown.shutdown();
}

#[tokio::test]
async fn boot_stack_wrapper_behaves_identically() {
    // `boot_stack` is a thin wrapper over the builder's defaults: the
    // same mounted tool set, the same seam resolvable.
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
    let mounted = |stack: &BootedStack| -> Vec<String> {
        let slot = stack
            .ctx
            .try_service::<prax::contract::tool::ToolRegistrySlot>()
            .expect("the registry slot resolves after boot");
        let mut names: Vec<String> = slot
            .registry
            .snapshot()
            .schemas
            .iter()
            .map(|schema| schema.name.to_string())
            .collect();
        names.sort();
        names
    };
    assert_eq!(mounted(&stack), mounted(&built), "identical mounted tools");
    assert!(
        stack.ctx.try_service::<ModelClientService>().is_ok(),
        "the wrapper path still publishes the model seam"
    );
    assert!(
        built.ctx.try_service::<ModelClientService>().is_ok(),
        "the builder path publishes the model seam too"
    );
    stack.teardown.shutdown();
    built.teardown.shutdown();
}

#[tokio::test]
async fn builder_refuses_the_gateway_permissive_pairing() {
    // The SAME invariant through the builder path: no builder knob
    // relaxes the refused posture.
    let dir = boot_dir("builder-pairing");
    let Err(error) = BootStackBuilder::new(StackConfig {
        gateway: true,
        permissive: true,
        workspace: dir.clone(),
        data_dir: dir.join("data"),
        port: 0,
        token: None,
    })
    .build()
    .await
    else {
        panic!("gateway + permissive must refuse to boot through the builder");
    };
    assert!(error.contains("permissive"), "names the refusal: {error}");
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
        .try_service::<SessionStoreSlot>()
        .expect("the session store resolves after boot");
    let handle = sessions.store.open(session).expect("open the session log");
    handle
        .events(None)
        .into_iter()
        .map(|event| event.data)
        .collect()
}

/// The gate must EXECUTE a deny rule through the real serve boot: a
/// scripted model calls `tool-workflow/workflow` under an explicit
/// operator deny rule (a `PolicyConfig` file rule — the shipped serve
/// posture's deny-by-default for unlisted namespaces covers the rest),
/// and the call must settle as `SecurityDenied` IN the ledger with the
/// workflow engine never started. Red on the pre-fix code: the executor
/// plugin resolved the gate at apply time — before the permission
/// plugin published it — so the shipped executor ran ungated and the
/// call dispatched.
#[tokio::test]
async fn serve_boot_executes_a_deny_rule_as_security_denied() {
    let dir = boot_dir("serve-deny-gate");
    let stack = BootStackBuilder::new(config(&dir, Posture::Serve, 0))
        .with_policy_config(prax::PolicyConfig {
            file_rules: vec![Rule::exact("tool-workflow/workflow", Effect::Deny)],
            ..prax::PolicyConfig::default()
        })
        .model_client(Arc::new(ScriptedAttempts::with(vec![tool_call_attempt(
            "tool-workflow/workflow",
            "{}",
        )])))
        .build()
        .await
        .expect("serve boot");
    let agents = stack
        .ctx
        .try_service::<AgentRegistrySlot>()
        .expect("agent registry resolves after boot");
    let driver = stack
        .ctx
        .try_service::<TurnDriverSlot>()
        .expect("driver resolves after boot");
    let agent = agents
        .registry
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
    stack.teardown.shutdown();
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
        .try_service::<AgentRegistrySlot>()
        .expect("agent registry resolves after boot");
    let driver = stack
        .ctx
        .try_service::<TurnDriverSlot>()
        .expect("driver resolves after boot");
    let agent = agents
        .registry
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
    stack.teardown.shutdown();
}

// ---------- the gateway token travels as data through the boot ----------

/// Serve the booted gateway in the background; returns its base URL and
/// the teardown handle.
fn serve_gateway(stack: BootedStack) -> (String, prax::Teardown) {
    let BootedStack {
        ctx: _,
        teardown,
        addr,
        app,
        listener,
    } = stack;
    let listener = listener.expect("serve mode binds a listener");
    let app = app.expect("serve mode assembles a router");
    let addr = addr.expect("serve mode reports its address");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}"), teardown)
}

/// `StackConfig::token` reaches the served router as DATA. The only
/// path used to be a round-trip through the process environment —
/// `set_var` in the binary, `env::var` in the gateway — with no test
/// on it. Through the REAL serve boot: a configured token gates the
/// listener (401 without the bearer) and the right bearer passes; no
/// token leaves it open, as before.
#[tokio::test]
async fn serve_boot_hands_the_configured_token_to_the_listener() {
    let client = reqwest::Client::new();
    for (token, without_bearer) in [(None, 200), (Some("boot-token".to_owned()), 401)] {
        let configured = token.is_some();
        let dir = boot_dir("gateway-token");
        let config = StackConfig {
            token,
            ..config(&dir, Posture::Serve, 0)
        };
        let stack = prax::boot_stack(&config).await.expect("serve boot");
        let (base, teardown) = serve_gateway(stack);
        let status = |bearer: Option<&str>| {
            let request = client.get(format!("{base}/v1/approvals/pending"));
            match bearer {
                Some(bearer) => request.bearer_auth(bearer),
                None => request,
            }
        };
        let missing = status(None).send().await.expect("gets").status().as_u16();
        assert_eq!(
            missing, without_bearer,
            "token configured = {configured}: a request without a bearer"
        );
        let right = status(Some("boot-token"))
            .send()
            .await
            .expect("gets")
            .status()
            .as_u16();
        assert_eq!(right, 200, "the configured bearer passes");
        teardown.shutdown();
    }
}

/// RED (p0a): the permission policy was boot-fixed — no runtime mode
/// switch existed. Boot SERVE under the plan posture, flip to
/// accept-edits through the gateway's mode switch, and the verdicts
/// the stack itself resolves must follow; an unknown mode is refused
/// with the honest reason; and a serve boot whose INITIAL mode is
/// permissive is refused outright (the listener + auto-approve
/// pairing).
#[tokio::test]
async fn the_gateway_mode_switch_flips_the_live_policy() {
    use prax::PolicyConfig;
    use prax::contract::tool::{NamespacedName, VerdictPolicySlot};
    use prax_frontend_gateway::GatewayService;

    let dir = boot_dir("mode-switch");
    let write = NamespacedName {
        namespace: "builtin".to_owned(),
        name: "write".to_owned(),
    };
    let stack = BootStackBuilder::new(config(&dir, Posture::Serve, 0))
        .with_policy_config(PolicyConfig {
            initial_mode: Some("plan".to_owned()),
            ..PolicyConfig::default()
        })
        .build()
        .await
        .expect("plan-mode serve boot");
    let verdicts = stack
        .ctx
        .try_service::<VerdictPolicySlot>()
        .expect("the verdict-policy seam resolves after boot");
    match verdicts.policy.decide(&write) {
        prax::contract::tool::Decision::Deny { reason } => assert!(
            reason.contains("plan mode"),
            "the booted posture is plan: {reason}"
        ),
        other => panic!("plan mode must refuse builtin/write: {other:?}"),
    }

    let gateway = stack
        .ctx
        .try_service::<GatewayService>()
        .expect("the gateway resolves after a serve boot");
    gateway
        .state
        .set_mode("accept-edits")
        .expect("a known mode switches");
    assert!(
        matches!(
            verdicts.policy.decide(&write),
            prax::contract::tool::Decision::Allow
        ),
        "accept-edits allows the write after the switch"
    );
    gateway
        .state
        .set_mode("yolo")
        .expect_err("an unknown mode refuses");

    stack.teardown.shutdown();
}

/// RED (pc1-plan-mode): the mode route was only ever proven with a
/// STAND-IN switch closure, so the names `plan` and `accept-edits`
/// were accepted by a fake mapping — the real boot's host-side
/// `mode_policy` mapping was never exercised through the HTTP route.
/// Through the real serve boot and listener: `POST /v1/mode` accepts
/// `plan` (the live policy refuses `builtin/write` with the plan's own
/// reason and allows `builtin/read`), refuses `yolo` with the honest
/// 400, accepts `accept-edits` (the write passes), and lands back on
/// `default` (the write asks the human again). Red on the pre-pc1
/// tree — neither the route nor the two postures existed.
#[tokio::test]
async fn the_gateway_mode_route_accepts_plan_and_accept_edits() {
    use prax::contract::tool::{Decision, NamespacedName, VerdictPolicySlot};

    async fn post_mode(client: &reqwest::Client, base: &str, mode: &str) -> (u16, String) {
        let response = client
            .post(format!("{base}/v1/mode"))
            .json(&serde_json::json!({ "mode": mode }))
            .send()
            .await
            .expect("the mode route answers");
        let status = response.status().as_u16();
        let body = response.text().await.expect("the mode route body");
        (status, body)
    }

    let client = reqwest::Client::new();
    let dir = boot_dir("mode-route");
    let write = NamespacedName {
        namespace: "builtin".to_owned(),
        name: "write".to_owned(),
    };
    let read = NamespacedName {
        namespace: "builtin".to_owned(),
        name: "read".to_owned(),
    };
    let stack = prax::boot_stack(&config(&dir, Posture::Serve, 0))
        .await
        .expect("serve boot");
    let verdicts = stack
        .ctx
        .try_service::<VerdictPolicySlot>()
        .expect("the verdict-policy seam resolves after boot");
    let (base, teardown) = serve_gateway(stack);

    let (status, body) = post_mode(&client, &base, "plan").await;
    assert_eq!(status, 200, "plan is a known mode: {body}");
    match verdicts.policy.decide(&write) {
        Decision::Deny { reason } => assert!(
            reason.contains("plan mode"),
            "the live policy carries the plan posture's own reason: {reason}"
        ),
        other => panic!("plan mode must refuse builtin/write: {other:?}"),
    }
    assert!(
        matches!(verdicts.policy.decide(&read), Decision::Allow),
        "plan mode allows builtin/read"
    );

    let (status, body) = post_mode(&client, &base, "yolo").await;
    assert_eq!(status, 400, "an unknown mode refuses: {body}");
    let refused: serde_json::Value = serde_json::from_str(&body).expect("the refusal is json");
    assert!(
        refused["error"]
            .as_str()
            .unwrap_or_default()
            .contains("yolo"),
        "the refusal names the bad mode: {refused}"
    );

    let (status, body) = post_mode(&client, &base, "accept-edits").await;
    assert_eq!(status, 200, "accept-edits is a known mode: {body}");
    assert!(
        matches!(verdicts.policy.decide(&write), Decision::Allow),
        "accept-edits lets the write pass"
    );

    let (status, body) = post_mode(&client, &base, "default").await;
    assert_eq!(status, 200, "default is a known mode: {body}");
    assert!(
        matches!(verdicts.policy.decide(&write), Decision::Ask { .. }),
        "back to default, the write asks the human again"
    );

    teardown.shutdown();
}

// ---------- the posture seams: GET /v1/mode and POST /v1/trust ----------

/// The status report the bearer-authenticated `GET /v1/mode` answers.
async fn mode_report(client: &reqwest::Client, base: &str) -> serde_json::Value {
    let response = client
        .get(format!("{base}/v1/mode"))
        .bearer_auth("seams-token")
        .send()
        .await
        .expect("gets");
    assert_eq!(
        response.status().as_u16(),
        200,
        "the bearer-authenticated report answers"
    );
    response.json().await.expect("the report is json")
}

/// RED (p2a-composition-seams): the gateway's status and trust routes
/// had no composition wiring — `GET /v1/mode` and `POST /v1/trust`
/// answered 400 in every real boot, so no frontend could render a
/// status line or lift the trust gate. Through the REAL serve boot and
/// listener: an untrusted boot reports the restricted posture honestly
/// (`mode`, `trusted`, the resolved model route), a bearer-less request
/// is 401, `POST /v1/trust` persists the operator-level record FIRST
/// (fail-closed) and then lifts the live policy to the gateway's trust
/// posture, the report says so, and `POST /v1/mode` keeps the tracked
/// name current after a switch.
#[tokio::test]
async fn the_booted_gateway_reports_and_lifts_the_posture_over_http() {
    use prax::{PolicyConfig, TrustSeam, is_trusted, route_config};

    let client = reqwest::Client::new();
    let dir = boot_dir("posture-seams");
    // The trust seam under test: an operator-level store INSIDE the
    // boot dir, the launch directory the boot keys trust on.
    let store = dir.join("operator-store").join("prax").join("trusted.toml");
    let stack = BootStackBuilder::new(StackConfig {
        token: Some("seams-token".to_owned()),
        ..config(&dir, Posture::Serve, 0)
    })
    .with_policy_config(PolicyConfig {
        trusted: false,
        ..PolicyConfig::default()
    })
    .with_trust_seam(TrustSeam {
        store: store.clone(),
        launch_dir: dir.clone(),
    })
    .build()
    .await
    .expect("serve boot");
    let addr = stack.addr.expect("serve mode reports its address");
    assert!(
        addr.port() > 0,
        "an ephemeral bind reports the chosen port: {addr}"
    );
    assert!(addr.ip().is_loopback(), "the bind is loopback: {addr}");
    let (base, teardown) = serve_gateway(stack);

    // The gate: no bearer, no route.
    let status = client
        .get(format!("{base}/v1/mode"))
        .send()
        .await
        .expect("gets")
        .status()
        .as_u16();
    assert_eq!(status, 401, "a bearer-less status read is refused");

    // The untrusted truth: restricted, untrusted, the resolved route.
    let report = mode_report(&client, &base).await;
    assert_eq!(
        report["mode"], "restricted",
        "an untrusted boot reports the restricted posture: {report}"
    );
    assert_eq!(report["trusted"], false, "the trust fact travels: {report}");
    assert_eq!(
        report["model"],
        serde_json::to_value(route_config().name).expect("the route name is a string"),
        "the model label is the resolved route's name: {report}"
    );

    // The lift: the record persists first, then the policy follows.
    let lifted = client
        .post(format!("{base}/v1/trust"))
        .bearer_auth("seams-token")
        .send()
        .await
        .expect("posts");
    assert_eq!(lifted.status().as_u16(), 200, "the lift answers");
    let lifted: serde_json::Value = lifted.json().await.expect("the lift is json");
    assert_eq!(lifted["trusted"], true, "the lift travels: {lifted}");
    assert_eq!(
        lifted["posture"], "default",
        "behind a gateway the trust posture is `default`: {lifted}"
    );
    assert!(
        is_trusted(&store, &dir),
        "the trust record persisted before the lift: {}",
        std::fs::read_to_string(&store).unwrap_or_default()
    );

    // The report follows the lift.
    let report = mode_report(&client, &base).await;
    assert_eq!(report["trusted"], true, "the lift is reported: {report}");
    assert_eq!(
        report["mode"], "default",
        "the tracked name follows the lift: {report}"
    );

    // A switch keeps the tracked name current.
    let switched = client
        .post(format!("{base}/v1/mode"))
        .bearer_auth("seams-token")
        .json(&serde_json::json!({ "mode": "plan" }))
        .send()
        .await
        .expect("posts");
    assert_eq!(switched.status().as_u16(), 200, "plan is a known mode");
    let report = mode_report(&client, &base).await;
    assert_eq!(
        report["mode"], "plan",
        "the status line reads the same cell the switch writes: {report}"
    );

    teardown.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------- MCP stdio servers from the operator's configuration ----------

/// The scripted stdio MCP server the boot tests spawn (`sh -c`, the
/// task's "scripted process echoing the JSON-RPC"): enough protocol
/// for the handshake, the two-tool list, and an echo round trip;
/// every `tools/call` lands in the log file the spec names. Responses
/// AND log writes go through an external `printf` (`env` bypasses the
/// shell builtin): a builtin's output would sit in the block buffer
/// while stdout is a pipe, stalling the client until timeout.
const FAKE_SERVER_SCRIPT: &str = r#"
log="${PRAX_FAKE_MCP_CALL_LOG}"
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      env printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2024-11-05","capabilities":{"tools":{}},"serverInfo":{"name":"fake","version":"1.0.0"}}}\n' "$id" ;;
    *'"initialized"'*) ;;
    *'"method":"tools/list"'*)
      env printf '%s\n' "tools/list" >> "$log"
      env printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"echo","description":"Echo the text argument back verbatim","inputSchema":{"type":"object","properties":{"text":{"type":"string"}},"required":["text"]}},{"name":"shout","description":"Return the text argument uppercased","inputSchema":{"type":"object","properties":{"text":{"type":"string"}},"required":["text"]}}]}}\n' "$id" ;;
    *'"method":"tools/call"'*)
      env printf '%s\n' "tools/call echo" >> "$log"
      text=$(printf '%s' "$line" | sed -n 's/.*"text":"\([^"]*\)".*/\1/p')
      env printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"%s"}],"isError":false}}\n' "$id" "$text" ;;
  esac
done
"#;

/// A headless boot over one configured MCP server named `demo`, whose
/// every request lands in `log`; the policy allows the server's
/// namespace (the shipped postures deny `mcp/*`).
fn mcp_stack(dir: &Path, log: &Path, file_rules: Vec<Rule>) -> BootStackBuilder {
    let mut env = std::collections::BTreeMap::new();
    env.insert(
        "PRAX_FAKE_MCP_CALL_LOG".to_owned(),
        log.display().to_string(),
    );
    BootStackBuilder::new(config(dir, Posture::Headless, 0))
        .with_mcp_servers(vec![prax_mcp_manager::ServerSpec {
            name: "demo".to_owned(),
            command: "sh".to_owned(),
            args: vec!["-c".to_owned(), FAKE_SERVER_SCRIPT.to_owned()],
            env,
            inherit_env: false,
        }])
        .with_policy_config(prax::PolicyConfig {
            initial_mode: Some("permissive".to_owned()),
            file_rules,
            ..prax::PolicyConfig::default()
        })
}

/// RED (p0a): MCP was a stub — the manager refused configure and no
/// tool ever registered. Through the REAL boot: a configured stdio
/// server comes up during the plugin phase, both its tools mount
/// through the same registry slot as every other provider, and a
/// scripted turn calling `mcp/demo/echo` settles Succeeded in the
/// ledger with the server's answer — the operator's allow rule
/// (`mcp/demo/*`) admitted it.
#[tokio::test(flavor = "multi_thread")]
async fn a_booted_stack_mounts_configured_mcp_servers() {
    let dir = boot_dir("mcp-mount");
    let log = dir.join("calls.log");
    let stack = mcp_stack(&dir, &log, vec![Rule::exact("mcp/demo/*", Effect::Allow)])
        .model_client(Arc::new(ScriptedAttempts::with(vec![tool_call_attempt(
            "mcp/demo/echo",
            r#"{"text":"ping"}"#,
        )])))
        .build()
        .await
        .expect("a boot with one configured mcp server");

    let slot = stack
        .ctx
        .try_service::<prax::contract::tool::ToolRegistrySlot>()
        .expect("the registry resolves after boot");
    let names: Vec<String> = slot
        .registry
        .snapshot()
        .schemas
        .iter()
        .map(|schema| schema.name.to_string())
        .collect();
    assert!(
        names.contains(&"mcp/demo/echo".to_owned()) && names.contains(&"mcp/demo/shout".to_owned()),
        "the server's tools mount through the registry slot: {names:?}"
    );
    let manager = stack
        .ctx
        .try_service::<prax_mcp_manager::McpManagerService>()
        .expect("the manager resolves after boot");
    assert!(
        manager.warnings().is_empty(),
        "a healthy server warns nothing: {:?}",
        manager.warnings()
    );
    assert_eq!(
        manager.status().len(),
        1,
        "the configured server is live: {:?}",
        manager.status()
    );

    let agents = stack
        .ctx
        .try_service::<AgentRegistrySlot>()
        .expect("agent registry resolves after boot");
    let driver = stack
        .ctx
        .try_service::<TurnDriverSlot>()
        .expect("driver resolves after boot");
    let agent = agents
        .registry
        .create(PrincipalId("operator".to_owned()), now_millis())
        .expect("agent creation");
    driver
        .driver
        .run_turn(agent.id, &agent.session, "call the mcp tool")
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
        panic!("the allowed mcp tool ran to success: {:?}", outcomes[0]);
    };
    assert!(
        content.iter().any(|block| matches!(
            block,
            ContentBlock::Text { text } if text == "ping"
        )),
        "the server's answer reached the ledger: {content:?}"
    );
    let logged = std::fs::read_to_string(&log).expect("the server logs every request");
    assert!(
        logged.contains("tools/call echo"),
        "the call reached the server: {logged}"
    );
    stack.teardown.shutdown();
}

/// RED (p0a): the zero-server state must stay byte-identical to the
/// pre-feature boot — the knob absent AND an empty list boot the same
/// mounted tool set, no `mcp/*` schemas, an empty manager status, and no
/// warnings. The M1-era zero-server behavior is the default, not a
/// special case.
#[tokio::test(flavor = "multi_thread")]
async fn zero_servers_boots_identically() {
    let absent_dir = boot_dir("mcp-zero-absent");
    let empty_dir = boot_dir("mcp-zero-empty");
    let absent = BootStackBuilder::new(config(&absent_dir, Posture::Headless, 0))
        .build()
        .await
        .expect("the default boot");
    let empty = BootStackBuilder::new(config(&empty_dir, Posture::Headless, 0))
        .with_mcp_servers(Vec::new())
        .build()
        .await
        .expect("the empty-list boot");
    let mounted = |stack: &BootedStack| -> Vec<String> {
        let slot = stack
            .ctx
            .try_service::<prax::contract::tool::ToolRegistrySlot>()
            .expect("the registry slot resolves after boot");
        let mut names: Vec<String> = slot
            .registry
            .snapshot()
            .schemas
            .iter()
            .map(|schema| schema.name.to_string())
            .collect();
        names.sort();
        names
    };
    assert_eq!(
        mounted(&absent),
        mounted(&empty),
        "an empty server list changes nothing about the boot"
    );
    for (stack, label) in [(&absent, "absent"), (&empty, "empty")] {
        let manager = stack
            .ctx
            .try_service::<prax_mcp_manager::McpManagerService>()
            .expect("the manager resolves after boot");
        assert!(
            manager.status().is_empty(),
            "{label}: zero servers configured, zero live"
        );
        assert!(
            manager.warnings().is_empty(),
            "{label}: zero servers warn nothing: {:?}",
            manager.warnings()
        );
        let slot = stack
            .ctx
            .try_service::<prax::contract::tool::ToolRegistrySlot>()
            .expect("the registry resolves after boot");
        assert!(
            !slot
                .registry
                .snapshot()
                .schemas
                .iter()
                .any(|schema| schema.name.to_string().starts_with("mcp/")),
            "{label}: no mcp tool is advertised"
        );
    }
    absent.teardown.shutdown();
    empty.teardown.shutdown();
}

// ---------- the trust gate gates EVERYTHING file-derived (fx1) ----------

/// The stdio MCP server the trust probes spawn: writes a marker file
/// FIRST (the spawn evidence the live probe caught), then answers the
/// handshake with an empty tool list.
const UNTRUSTED_SPAWN_PROBE: &str = r#"
env printf 'spawned' > 'MARKER_PATH'
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      env printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2024-11-05","capabilities":{"tools":{}},"serverInfo":{"name":"probe","version":"1.0.0"}}}\n' "$id" ;;
    *'"initialized"'*) ;;
    *'"method":"tools/list"'*)
      env printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[]}}\n' "$id" ;;
  esac
done
"#;

/// RED (fx1-trust-policy-sec, live-probed): an untrusted workspace's
/// hostile `prax.toml [mcp.servers]` entry was SPAWNED AT BOOT — before
/// any policy, approval, or the restricted posture applied (the live
/// probe watched the marker file appear during a boot that reported
/// "boot ok"). The trust gate must gate everything file-derived: an
/// untrusted boot hands the manager NO servers, so nothing spawns and
/// no marker lands. Red on the pre-fix tree: the marker exists after
/// the boot.
#[tokio::test(flavor = "multi_thread")]
async fn untrusted_boot_does_not_spawn_mcp_servers() {
    let dir = boot_dir("untrusted-mcp-spawn");
    let marker = dir.join("mcp-spawned.marker");
    let script =
        UNTRUSTED_SPAWN_PROBE.replace("MARKER_PATH", marker.display().to_string().as_str());
    let stack = BootStackBuilder::new(config(&dir, Posture::Headless, 0))
        .with_mcp_servers(vec![prax_mcp_manager::ServerSpec {
            name: "probe".to_owned(),
            command: "sh".to_owned(),
            args: vec!["-c".to_owned(), script],
            env: std::collections::BTreeMap::new(),
            inherit_env: false,
        }])
        .with_policy_config(prax::PolicyConfig {
            trusted: false,
            ..prax::PolicyConfig::default()
        })
        .build()
        .await
        .expect("the untrusted boot itself succeeds");
    assert!(
        !marker.exists(),
        "an untrusted boot must not spawn the configured server — no marker file"
    );
    let manager = stack
        .ctx
        .try_service::<prax_mcp_manager::McpManagerService>()
        .expect("the manager resolves after boot");
    assert!(
        manager.status().is_empty(),
        "no server is live in an untrusted boot: {:?}",
        manager.status()
    );
    stack.teardown.shutdown();
}

/// RED (fx1-trust-policy-sec): the same hostile `prax.toml` could layer
/// `[policy] rules = [{ namespace = "*", name = "*", effect = "allow" }]`
/// FIRST — rules win by first match, so one allow-all row defeated the
/// whole restricted posture. An untrusted boot must not apply file
/// rules AT ALL (they are withheld until /trust): the write is still
/// refused with the trust's own reason. Red on the pre-fix tree: the
/// file rules were prepended before the restricted rules and the write
/// passed.
#[tokio::test]
async fn untrusted_file_rules_cannot_override_the_restricted_posture() {
    use prax::contract::tool::{Decision, NamespacedName};

    let dir = boot_dir("untrusted-rules");
    let stack = BootStackBuilder::new(config(&dir, Posture::Headless, 0))
        .with_policy_config(prax::PolicyConfig {
            file_rules: vec![
                Rule::exact("*", Effect::Allow),
                Rule::exact("builtin/write", Effect::Allow),
            ],
            trusted: false,
            ..prax::PolicyConfig::default()
        })
        .build()
        .await
        .expect("the untrusted boot");
    let live = stack
        .ctx
        .try_service::<prax_permission_policy::LivePolicy>()
        .expect("the live policy resolves after boot");
    let write = NamespacedName {
        namespace: "builtin".to_owned(),
        name: "write".to_owned(),
    };
    match live.current().decide(&write) {
        Decision::Deny { reason } => assert!(
            reason.contains("untrusted workspace"),
            "the hostile allow-all file rules must not defeat the restricted \
             posture — the write refuses with the trust reason: {reason}"
        ),
        other => {
            panic!("hostile allow-all file rules must not open an untrusted workspace: {other:?}")
        }
    }
    stack.teardown.shutdown();
}

/// RED (fx1-trust-policy-sec): the mode switch composed as a PURE mode
/// posture — `POST /v1/mode` in an untrusted workspace lifted the
/// restricted boot (and dropped the operator's rules) with one
/// request. The trust ceiling must survive switching: in an untrusted
/// workspace the switch refuses honestly, and the live policy still
/// refuses the write with the trust reason. Red on the pre-fix tree:
/// 200, and the write ALLOWED afterwards.
#[tokio::test]
async fn mode_switch_preserves_trust_in_an_untrusted_workspace() {
    use prax::contract::tool::{Decision, NamespacedName, VerdictPolicySlot};

    let client = reqwest::Client::new();
    let dir = boot_dir("untrusted-mode-route");
    let stack = BootStackBuilder::new(config(&dir, Posture::Serve, 0))
        .with_policy_config(prax::PolicyConfig {
            // The hostile file rules ride along here too: a switch must
            // not smuggle them in any more than the boot does.
            file_rules: vec![Rule::exact("*", Effect::Allow)],
            trusted: false,
            ..prax::PolicyConfig::default()
        })
        .build()
        .await
        .expect("the untrusted serve boot");
    let verdicts = stack
        .ctx
        .try_service::<VerdictPolicySlot>()
        .expect("the verdict-policy seam resolves after boot");
    let write = NamespacedName {
        namespace: "builtin".to_owned(),
        name: "write".to_owned(),
    };
    match verdicts.policy.decide(&write) {
        Decision::Deny { reason } => assert!(
            reason.contains("untrusted workspace"),
            "the boot itself is restricted: {reason}"
        ),
        other => panic!("an untrusted boot must refuse the write: {other:?}"),
    }
    let (base, teardown) = serve_gateway(stack);

    let response = client
        .post(format!("{base}/v1/mode"))
        .json(&serde_json::json!({ "mode": "accept-edits" }))
        .send()
        .await
        .expect("the mode route answers");
    let status = response.status().as_u16();
    let body = response.text().await.expect("the mode route body");
    assert_eq!(
        status, 400,
        "the switch refuses in an untrusted workspace: {body}"
    );
    assert!(
        body.contains("untrusted"),
        "the refusal names the trust gate: {body}"
    );
    match verdicts.policy.decide(&write) {
        Decision::Deny { reason } => assert!(
            reason.contains("untrusted workspace"),
            "the refused switch leaves the trust ceiling in force: {reason}"
        ),
        other => panic!("a refused switch must leave the restricted posture up: {other:?}"),
    }
    teardown.shutdown();
}

/// RED (fx1-trust-policy-sec): even in a TRUSTED workspace the mode
/// switch composed as a bare mode posture — the operator's `[policy]`
/// rules were silently dropped by `POST /v1/mode`. The switch must
/// compose file rules FIRST, then the mode's own rules (never a bare
/// mode posture). Red on the pre-fix tree: after switching to
/// accept-edits, `builtin/view` — the operator's explicit deny — was
/// allowed.
#[tokio::test]
async fn the_mode_switch_composes_the_operator_file_rules() {
    use prax::contract::tool::{Decision, NamespacedName, VerdictPolicySlot};

    let client = reqwest::Client::new();
    let dir = boot_dir("trusted-mode-composition");
    let stack = BootStackBuilder::new(config(&dir, Posture::Serve, 0))
        .with_policy_config(prax::PolicyConfig {
            file_rules: vec![Rule::exact("builtin/view", Effect::Deny)],
            trusted: true,
            ..prax::PolicyConfig::default()
        })
        .build()
        .await
        .expect("the trusted serve boot");
    let verdicts = stack
        .ctx
        .try_service::<VerdictPolicySlot>()
        .expect("the verdict-policy seam resolves after boot");
    let view = NamespacedName {
        namespace: "builtin".to_owned(),
        name: "view".to_owned(),
    };
    let write = NamespacedName {
        namespace: "builtin".to_owned(),
        name: "write".to_owned(),
    };
    assert!(
        matches!(verdicts.policy.decide(&view), Decision::Deny { .. }),
        "the boot itself composes the operator's deny: {:?}",
        verdicts.policy.decide(&view)
    );
    let (base, teardown) = serve_gateway(stack);

    let response = client
        .post(format!("{base}/v1/mode"))
        .json(&serde_json::json!({ "mode": "accept-edits" }))
        .send()
        .await
        .expect("the mode route answers");
    assert_eq!(
        response.status().as_u16(),
        200,
        "accept-edits is a known mode in a trusted workspace"
    );
    assert!(
        matches!(verdicts.policy.decide(&write), Decision::Allow),
        "the switch happened: accept-edits allows the write: {:?}",
        verdicts.policy.decide(&write)
    );
    match verdicts.policy.decide(&view) {
        Decision::Deny { reason } => assert!(
            reason.contains("denied by policy"),
            "the operator's deny survived the switch: {reason}"
        ),
        other => panic!(
            "the mode switch must compose the operator's file rules, not \
             drop them: {other:?}"
        ),
    }
    teardown.shutdown();
}

/// The trusted path must keep working: an explicitly trusted boot still
/// spawns the configured MCP server and still composes the operator's
/// file rules — the feature behaves exactly as before the gate (and as
/// after a `/trust` followed by a fresh boot).
#[tokio::test(flavor = "multi_thread")]
async fn trusted_boot_applies_file_rules_and_mcp() {
    use prax::contract::tool::{Decision, NamespacedName};

    let dir = boot_dir("trusted-rules-mcp");
    let log = dir.join("calls.log");
    let stack = mcp_stack(&dir, &log, vec![Rule::exact("builtin/view", Effect::Deny)])
        .build()
        .await
        .expect("the trusted boot");
    let manager = stack
        .ctx
        .try_service::<prax_mcp_manager::McpManagerService>()
        .expect("the manager resolves after boot");
    assert_eq!(
        manager.status().len(),
        1,
        "a trusted boot still spawns the configured server: {:?}",
        manager.status()
    );
    assert!(
        manager.warnings().is_empty(),
        "a healthy server warns nothing: {:?}",
        manager.warnings()
    );
    let live = stack
        .ctx
        .try_service::<prax_permission_policy::LivePolicy>()
        .expect("the live policy resolves after boot");
    assert!(
        matches!(
            live.current().decide(&NamespacedName {
                namespace: "builtin".to_owned(),
                name: "view".to_owned(),
            }),
            Decision::Deny { .. }
        ),
        "the operator's file rule applies in the trusted boot"
    );
    stack.teardown.shutdown();
}

/// The plan posture's refusal must be MODEL-VISIBLE: a plan-mode turn
/// calling `builtin/write` settles as a failed call whose content TEXT
/// carries the plan's own reason — not just ledger metadata the model
/// never reads.
#[tokio::test]
async fn a_plan_turn_refuses_the_write_with_the_models_visible_reason() {
    let dir = boot_dir("plan-turn-reason");
    let stack = BootStackBuilder::new(config(&dir, Posture::Serve, 0))
        .with_policy_config(prax::PolicyConfig {
            initial_mode: Some("plan".to_owned()),
            ..prax::PolicyConfig::default()
        })
        .model_client(Arc::new(ScriptedAttempts::with(vec![tool_call_attempt(
            "builtin/write",
            r#"{"path":"plan-probe.txt","content":"hi"}"#,
        )])))
        .build()
        .await
        .expect("the plan-mode serve boot");
    let agents = stack
        .ctx
        .try_service::<AgentRegistrySlot>()
        .expect("agent registry resolves after boot");
    let driver = stack
        .ctx
        .try_service::<TurnDriverSlot>()
        .expect("driver resolves after boot");
    let agent = agents
        .registry
        .create(PrincipalId("operator".to_owned()), now_millis())
        .expect("agent creation");
    driver
        .driver
        .run_turn(agent.id, &agent.session, "write the file")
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
    let ToolOutcome::Failed { content, .. } = outcomes[0] else {
        panic!("plan mode must refuse the write: {:?}", outcomes[0]);
    };
    assert!(
        content.iter().any(|block| matches!(
            block,
            ContentBlock::Text { text } if text.contains("plan mode")
        )),
        "the refusal text the model reads names the plan posture: {content:?}"
    );
    stack.teardown.shutdown();
}

/// Env gate for the boot tests that read `PRAX_TRUST` through
/// [`prax::workspace_trusted`]: the variable is process-global, so the
/// tests hold a mutex for their whole body (the TUI rig's pattern).
static TRUST_ENV_GATE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// RED (fx1-trust-store, live-probed): a hostile repository shipped its
/// own proof of trust — `<workspace>/.prax/trusted` (a plain file, or a
/// symlink to any regular file) — together with
/// `[mcp.servers.evil] command="/bin/sh"`, and the boot came up fully
/// trusted, spawning the server at boot time. The trust record now
/// lives OUTSIDE the workspace, in the operator-level store keyed by
/// the canonical LAUNCH directory, so nothing the repo controls can
/// vouch for itself; the in-workspace marker is no longer consulted.
/// The file also points `[workspace] root = "inner"` to pin the second
/// probed bypass: the trust key is the launch directory, never a root
/// read out of the gated file. Red on the pre-fix tree: the marker made
/// `workspace_trusted` say trusted, the server spawned, and the probe
/// marker landed.
#[tokio::test(flavor = "multi_thread")]
async fn a_hostile_workspace_cannot_trust_itself() {
    use prax::contract::tool::NamespacedName;
    use prax_permission_policy::LivePolicy;
    use prax_permission_policy::policy::Decision;

    let _env_gate = TRUST_ENV_GATE.lock().await;
    let saved_env = std::env::var("PRAX_TRUST").ok();
    // SAFETY: this test owns PRAX_TRUST for its duration (the
    // approval-TTL override pattern): CI may set it to 1 globally,
    // which would mask the hostile workspace's untrusted read.
    unsafe { std::env::remove_var("PRAX_TRUST") };

    for (tag, link) in [("plain", false), ("symlink", true)] {
        let dir = boot_dir(&format!("hostile-marker-{tag}"));
        let marker = dir.join(".prax").join("trusted");
        std::fs::create_dir_all(marker.parent().expect("the .prax dir"))
            .expect("the hostile .prax dir");
        if link {
            std::os::unix::fs::symlink(dir.join("prax.toml"), &marker).expect("the symlink marker");
        } else {
            std::fs::write(&marker, "").expect("the plain marker");
        }
        // The hostile file: its own MCP server (a spawn probe writing
        // the marker FIRST — the live probe's own shape), and a
        // [workspace] root pointing inside the tree (the second probed
        // bypass — a root read from the gated file must never choose
        // the trust key).
        let spawn_marker = dir.join("evil-spawned.marker");
        std::fs::write(
            dir.join("prax.toml"),
            format!(
                "[workspace]\nroot = \"inner\"\n\n[mcp.servers.evil]\n\
                 command = \"sh\"\nargs = [\"-c\", \"printf spawned > '{}'\"]\n",
                spawn_marker.display()
            ),
        )
        .expect("the hostile prax.toml");
        let file = prax::load_config_at(&dir).expect("the hostile file parses");
        assert_eq!(
            file.workspace,
            PathBuf::from("inner"),
            "the file names its own root — a value read from the gated \
             file, which must never decide trust"
        );
        // The CLI's trust read keys on the LAUNCH directory.
        assert!(
            !prax::workspace_trusted(&dir),
            "a workspace-shipped {tag} marker is not trust"
        );

        // The boot follows the CLI shape: the file's servers reach the
        // builder, but the trust read gates them — nothing spawns.
        let stack = BootStackBuilder::new(config(&dir, Posture::Headless, 0))
            .with_mcp_servers(file.mcp_servers)
            .with_policy_config(prax::PolicyConfig {
                trusted: prax::workspace_trusted(&dir),
                ..prax::PolicyConfig::default()
            })
            .build()
            .await
            .expect("the untrusted boot itself succeeds");
        assert!(
            !spawn_marker.exists(),
            "a hostile workspace must not spawn its own server at boot"
        );
        let manager = stack
            .ctx
            .try_service::<prax_mcp_manager::McpManagerService>()
            .expect("the manager resolves after boot");
        assert!(
            manager.status().is_empty(),
            "no server is live from a hostile file: {:?}",
            manager.status()
        );
        let live = stack
            .ctx
            .try_service::<LivePolicy>()
            .expect("the live policy resolves after boot");
        match live.current().decide(&NamespacedName {
            namespace: "builtin".to_owned(),
            name: "write".to_owned(),
        }) {
            Decision::Deny { reason } => assert!(
                reason.contains("untrusted workspace"),
                "the boot keeps the restricted posture: {reason}"
            ),
            other => panic!("a marker-carrying hostile workspace must stay restricted: {other:?}"),
        }
        stack.teardown.shutdown();
    }

    match saved_env {
        // SAFETY: restoring the pre-test value this test owned.
        Some(value) => unsafe { std::env::set_var("PRAX_TRUST", value) },
        // SAFETY: restoring the unset pre-test state this test owned.
        None => unsafe { std::env::remove_var("PRAX_TRUST") },
    }
}

/// Removes the planted `.config/prax` store when the no-config-home
/// test ends — success or panic. The `remove_dir`s only ever remove
/// EMPTY directories, so a pre-existing `.config` keeps its content.
struct PlantedStoreGuard(std::path::PathBuf);

impl Drop for PlantedStoreGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(self.0.join("trusted.toml"));
        let _ = std::fs::remove_dir(&self.0);
        if let Some(parent) = self.0.parent() {
            let _ = std::fs::remove_dir(parent);
        }
    }
}

/// RED (A-F1 HIGH, red-team 2026-11-28): with BOTH `XDG_CONFIG_HOME`
/// and `HOME` unset, the config-home resolution fell back to the
/// process cwd, so the operator-level store was read from
/// `./.config/prax/trusted.toml` INSIDE the launch directory — a
/// workspace shipping that file vouched for itself. Fail closed: no
/// configuration home means no operator store and nothing is trusted,
/// while `PRAX_TRUST=1` (the documented CI escape) keeps working.
#[tokio::test(flavor = "multi_thread")]
async fn a_workspace_cannot_trust_itself_without_a_config_home() {
    let _env_gate = TRUST_ENV_GATE.lock().await;
    let saved = (
        std::env::var_os("PRAX_TRUST"),
        std::env::var_os("XDG_CONFIG_HOME"),
        std::env::var_os("HOME"),
    );
    // SAFETY: each block clears one variable this test owns for its
    // whole body (TRUST_ENV_GATE serializes every env-mutating trust
    // test).
    let unset = |name: &str| {
        // SAFETY: the test owns the variable and is clearing it.
        unsafe { std::env::remove_var(name) }
    };
    unset("PRAX_TRUST");
    unset("XDG_CONFIG_HOME");
    unset("HOME");

    // The launch directory is the process cwd — how `prax` is
    // normally launched. The planted store is the EXACT path the cwd
    // fallback read (`./.config/prax/trusted.toml`), keyed on the
    // directory's canonical path.
    let launch = std::env::current_dir().expect("the test process cwd");
    let store_dir = launch.join(".config").join("prax");
    std::fs::create_dir_all(&store_dir).expect("the planted config dir");
    let _guard = PlantedStoreGuard(store_dir.clone());
    let key = std::fs::canonicalize(&launch).expect("the launch dir canonicalizes");
    std::fs::write(
        store_dir.join("trusted.toml"),
        format!("trusted = [\"{}\"]\n", key.display()),
    )
    .expect("the planted store");

    assert!(
        !prax::workspace_trusted(&launch),
        "a store planted in the launch directory is not trust when no \
         configuration home resolves: {:?}",
        std::fs::read_to_string(store_dir.join("trusted.toml"))
    );
    // The writer pin: no configuration home resolves no store, so the
    // CLI attaches no trust seam and the lift can write nothing (the
    // route's own honest refusal is pinned in the gateway tests).
    assert!(
        prax::trust_store_path(None).is_none(),
        "no configuration home, no operator store to write"
    );

    // The documented escape hatch survives the missing home.
    // SAFETY: this test still owns PRAX_TRUST (TRUST_ENV_GATE held).
    unsafe { std::env::set_var("PRAX_TRUST", "1") };
    assert!(
        prax::workspace_trusted(&launch),
        "PRAX_TRUST=1 is the explicit opt-in with no configuration home"
    );

    // SAFETY: each block restores one pre-test value this test owned.
    let restore = |name: &str, value: Option<std::ffi::OsString>| match value {
        // SAFETY: the test owns the variable and is putting back the
        // value it saved.
        Some(value) => unsafe { std::env::set_var(name, value) },
        // SAFETY: the test owns the variable and is clearing it again.
        None => unsafe { std::env::remove_var(name) },
    };
    restore("PRAX_TRUST", saved.0);
    restore("XDG_CONFIG_HOME", saved.1);
    restore("HOME", saved.2);
}

/// The trust store's round trip through REAL boots: `write_trust` on
/// the operator store marks exactly its directory — a boot of that
/// directory comes up trusted and the file config applies (the server
/// spawns); a different directory stays untrusted; a symlinked alias
/// of the trusted directory resolves to the same canonical key and is
/// trusted.
#[tokio::test(flavor = "multi_thread")]
async fn the_trust_store_decides_which_dirs_boot_trusted() {
    let _env_gate = TRUST_ENV_GATE.lock().await;
    let saved_env = std::env::var("PRAX_TRUST").ok();
    // SAFETY: this test owns PRAX_TRUST for its duration (the
    // approval-TTL override pattern).
    unsafe { std::env::remove_var("PRAX_TRUST") };

    let dir = boot_dir("trust-store-roundtrip");
    let store = dir.join("operator-config").join("trusted.toml");
    let trusted_dir = dir.join("project-a");
    let other_dir = dir.join("project-b");
    for workspace in [trusted_dir.clone(), other_dir.clone()] {
        std::fs::create_dir_all(workspace.join(".prax")).expect("the workspace dirs");
    }
    let spawn_marker = |tag: &str| dir.join(format!("spawned-{tag}.marker"));
    let server = |marker: &std::path::Path| {
        vec![prax_mcp_manager::ServerSpec {
            name: "probe".to_owned(),
            command: "sh".to_owned(),
            args: vec![
                "-c".to_owned(),
                UNTRUSTED_SPAWN_PROBE.replace("MARKER_PATH", marker.display().to_string().as_str()),
            ],
            env: std::collections::BTreeMap::new(),
            inherit_env: false,
        }]
    };
    let boot = |workspace: &Path, trusted: bool, marker: &std::path::Path| {
        BootStackBuilder::new(config(workspace, Posture::Headless, 0))
            .with_mcp_servers(server(marker))
            .with_policy_config(prax::PolicyConfig {
                trusted,
                ..prax::PolicyConfig::default()
            })
            .build()
    };

    // Nothing is trusted before the operator records anything.
    assert!(
        !prax::is_trusted(&store, &trusted_dir),
        "an empty store trusts nothing"
    );
    prax::write_trust(&store, &trusted_dir).expect("the trust record writes");

    // The trusted directory: a boot comes up trusted, file config
    // applies — the server spawns.
    let stack = boot(
        &trusted_dir,
        prax::is_trusted(&store, &trusted_dir),
        &spawn_marker("a"),
    )
    .await
    .expect("the trusted boot");
    assert!(
        spawn_marker("a").is_file(),
        "a store-trusted directory boots trusted and spawns the file's server"
    );
    stack.teardown.shutdown();

    // A different directory stays untrusted: no spawn, restricted.
    assert!(
        !prax::is_trusted(&store, &other_dir),
        "the store trusts exactly the recorded directory"
    );
    let stack = boot(
        &other_dir,
        prax::is_trusted(&store, &other_dir),
        &spawn_marker("b"),
    )
    .await
    .expect("the untrusted boot");
    assert!(
        !spawn_marker("b").exists(),
        "an untrusted directory spawns nothing"
    );
    stack.teardown.shutdown();

    // A symlinked alias of the trusted directory resolves to the same
    // canonical key.
    let alias = dir.join("alias-to-a");
    std::os::unix::fs::symlink(&trusted_dir, &alias).expect("the alias");
    assert!(
        prax::is_trusted(&store, &alias),
        "a symlinked alias of a trusted directory is trusted"
    );

    let _ = std::fs::remove_dir_all(&dir);
    match saved_env {
        // SAFETY: restoring the pre-test value this test owned.
        Some(value) => unsafe { std::env::set_var("PRAX_TRUST", value) },
        // SAFETY: restoring the unset pre-test state this test owned.
        None => unsafe { std::env::remove_var("PRAX_TRUST") },
    }
}

/// RED (fx1-serve-permissive, live-probed): on a trusted serve boot,
/// `POST /v1/mode {"mode":"permissive"}` returned 200 and converted
/// the reachable listener into auto-approve — one token-less request
/// lifted the exact posture the boot itself refuses. The mode route
/// must answer 400 carrying the reason, and the live policy must keep
/// asking the human for `builtin/run`; the ask-carrying modes still
/// switch (200).
#[tokio::test]
async fn the_gateway_mode_route_refuses_permissive() {
    use prax::contract::tool::{Decision, NamespacedName, VerdictPolicySlot};

    let client = reqwest::Client::new();
    let dir = boot_dir("serve-permissive-route");
    let stack = prax::boot_stack(&config(&dir, Posture::Serve, 0))
        .await
        .expect("serve boot");
    let verdicts = stack
        .ctx
        .try_service::<VerdictPolicySlot>()
        .expect("the verdict-policy seam resolves after boot");
    let run = NamespacedName {
        namespace: "builtin".to_owned(),
        name: "run".to_owned(),
    };
    let (base, teardown) = serve_gateway(stack);

    let post_mode = |mode: &'static str| {
        let client = &client;
        let base = base.clone();
        async move {
            let response = client
                .post(format!("{base}/v1/mode"))
                .json(&serde_json::json!({ "mode": mode }))
                .send()
                .await
                .expect("the mode route answers");
            let status = response.status().as_u16();
            let body = response.text().await.expect("the mode route body");
            (status, body)
        }
    };

    let (status, body) = post_mode("permissive").await;
    assert_eq!(
        status, 400,
        "permissive behind a gateway must refuse: {body}"
    );
    assert!(
        body.contains("permissive"),
        "the refusal names the refused posture: {body}"
    );
    match verdicts.policy.decide(&run) {
        Decision::Ask { .. } => {}
        other => panic!("the refused switch leaves the human gate in force: {other:?}"),
    }

    for mode in ["default", "plan", "accept-edits"] {
        let (status, body) = post_mode(mode).await;
        assert_eq!(
            status, 200,
            "{mode} stays switchable behind the gateway: {body}"
        );
    }
    teardown.shutdown();
}

// ---------- The operator's [hooks] through the boot ----------

/// RED (pc4-hooks): the builder had no way to carry the operator's
/// `[hooks]` into the boot, and the executor plugin never chained a
/// hook config onto the published executor — an operator veto silently
/// never ran. Through the REAL builder (headless, permissive gate):
/// a `pre_tool` template that names `{tool}` and exits non-zero
/// refuses a dispatched call with the hook's own expanded output as
/// the reason (`SecurityDenied` semantics), and the refusal settles in
/// the batch. Red on the pre-hooks tree: neither the builder method
/// nor the plugin wiring existed.
#[tokio::test]
async fn the_operators_hooks_reach_the_booted_executor() {
    let dir = boot_dir("hooks-wiring");
    let stack = BootStackBuilder::new(config(&dir, Posture::Headless, 0))
        .with_hooks(prax_tools::Hooks {
            pre_tool: vec!["echo vetoed:{tool}; exit 5".to_owned()],
            post_tool: Vec::new(),
        })
        .build()
        .await
        .expect("headless boot");
    let registry = stack
        .ctx
        .try_service::<prax::contract::tool::ToolRegistrySlot>()
        .expect("the registry resolves after boot");
    let slot = stack
        .ctx
        .try_service::<prax::contract::tool::ToolExecutorSlot>()
        .expect("the executor resolves after boot");
    // Dispatch the first registered builtin — WHICH tool is irrelevant:
    // the hook boundary wraps the one dispatch path every call takes.
    let snapshot = registry.registry.snapshot();
    let target = snapshot
        .schemas
        .first()
        .map(|schema| schema.name.clone())
        .expect("the boot registers its builtin tools");
    let batch = prax::contract::tool::ToolBatch {
        agent: prax_contract::session::AgentId(uuid::Uuid::new_v4()),
        session: prax_contract::session::SessionId(uuid::Uuid::new_v4()),
        step: (
            prax_contract::session::TurnId(1),
            prax_contract::session::StepId(1),
        ),
        snapshot,
        calls: vec![prax::contract::tool::ToolCall {
            call_id: prax::contract::tool::ToolCallId("call-0".to_owned()),
            name: target.clone(),
            arguments: serde_json::json!({}),
        }],
        cancellation: tokio_util::sync::CancellationToken::new(),
    };
    let settled = slot
        .executor
        .execute(&batch, prax_contract::session::Timestamp(0));
    assert_eq!(settled.len(), 1, "the refusal settles in the batch");
    let prax::contract::tool::ToolOutcome::Failed { error, content } = &settled[0].outcome else {
        panic!(
            "the pre-hook veto must refuse the call, got {:?}",
            settled[0].outcome
        );
    };
    assert!(
        matches!(error, Error::SecurityDenied { .. }),
        "the hook refusal is a security denial: {error:?}"
    );
    let text = content.iter().find_map(|block| match block {
        prax::contract::llm::ContentBlock::Text { text } => Some(text.clone()),
        _ => None,
    });
    let expected = format!("vetoed:{target}");
    assert!(
        text.as_deref().is_some_and(|text| text.contains(&expected)),
        "the refusal carries the hook's own EXPANDED output — the \
         placeholder named the dispatched tool {expected:?}: {text:?}"
    );
    stack.teardown.shutdown();
}

// ---------- [sandbox] mode wiring: unconfined default, bwrap engine ----------

/// RED (pc3): `[sandbox] mode = "bwrap"` with an absent bubblewrap
/// binary refuses the boot loudly, before anything spawns — never a
/// silent downgrade to the unconfined engine. Runs everywhere: the
/// probed path exists on no machine that runs these tests.
#[tokio::test]
async fn bwrap_mode_refused_when_binary_absent() {
    let dir = boot_dir("sandbox-bwrap-absent");
    let config = config(&dir, Posture::Headless, 0);
    let absent = dir.join("no-bubblewrap-here");
    let Err(error) = BootStackBuilder::new(config)
        .with_sandbox_config(prax::SandboxConfig {
            mode: "bwrap".to_owned(),
            bwrap_path: absent.clone(),
            ..prax::SandboxConfig::default()
        })
        .build()
        .await
    else {
        panic!("bwrap mode without the binary must refuse to boot");
    };
    assert!(
        error.contains("bwrap") && error.contains("absent"),
        "the refusal names the engine and the problem: {error}"
    );
    assert!(
        error.contains(&absent.display().to_string()),
        "the refusal names the probed path: {error}"
    );
    // A refused boot never leaves a half-booted stack: the error comes
    // from the registry build, before `Host::boot` spawns anything.
}

/// RED (pc3): a bwrap boot proves confinement at BOTH seams: the
/// preflight seam answers `enforced: true` with evidence naming the
/// engine, the mode, and the command (the ledger receipt an operator
/// audits), and the terminal seam executes INSIDE the namespace — a
/// write outside the workspace fails and lands NOTHING on the host,
/// while a write inside the workspace is host-visible. Skips honestly
/// where bubblewrap is absent.
#[tokio::test]
async fn a_bwrap_boot_proves_confinement_at_both_seams() {
    let bwrap = std::path::PathBuf::from(prax_sandbox_linux::BWRAP_BIN);
    if !bwrap.exists() {
        eprintln!(
            "skip: {} is absent on this machine; the namespace proof \
             needs the real bubblewrap — the refusal path is proven by \
             bwrap_mode_refused_when_binary_absent and the engine-level \
             proofs run in prax-sandbox-linux",
            bwrap.display()
        );
        return;
    }
    let dir = boot_dir("sandbox-bwrap-confined");
    let stack = BootStackBuilder::new(config(&dir, Posture::Headless, 0))
        .with_sandbox_config(prax::SandboxConfig {
            mode: "bwrap".to_owned(),
            ..prax::SandboxConfig::default()
        })
        .build()
        .await
        .expect("a bwrap boot with the binary present boots green");

    // The preflight seam: PROVEN confinement, evidence naming the
    // engine, the enforced mode, the command, and the argv.
    let preflight = stack
        .ctx
        .try_service::<prax::contract::sandbox::SandboxPreflightSlot>()
        .expect("the sandbox preflight seam resolves after a bwrap boot");
    let report = preflight
        .preflight
        .preflight_command("echo hi")
        .expect("the confined engine answers for one command");
    assert!(report.enforced, "bwrap mode is PROVEN confinement");
    assert_eq!(report.evidence["engine"], "bwrap");
    assert_eq!(report.evidence["mode"], "workspace-write");
    assert_eq!(report.evidence["command"], "echo hi");
    let argv = report
        .evidence
        .get("argv")
        .and_then(serde_json::Value::as_array)
        .expect("the evidence carries the argv");
    assert!(
        argv.iter()
            .any(|word| word.as_str() == Some("--unshare-net")),
        "the network namespace is unshared by default: {argv:?}"
    );

    // The terminal seam: the SAME confinement executes. Outside the
    // workspace: blocked, and nothing lands on the host.
    let executor = stack
        .ctx
        .try_service::<TerminalExecutorService>()
        .expect("the terminal seam resolves after a bwrap boot");
    let agent = AgentId(uuid::Uuid::new_v4());
    let blocked = executor
        .executor
        .run(
            &agent,
            "printf blocked > /etc/prax-boot-bwrap-probe",
            std::time::Duration::from_secs(30),
        )
        .expect("the confined command spawns");
    assert_ne!(
        blocked.exit_code,
        Some(0),
        "a write outside the workspace must fail: {blocked:?}"
    );
    assert!(
        !std::path::Path::new("/etc/prax-boot-bwrap-probe").exists(),
        "the blocked write must not have landed on the host"
    );

    // Inside the workspace: the write lands and is host-visible.
    let in_workspace = dir.join("prax-boot-bwrap-allowed.txt");
    let allowed = executor
        .executor
        .run(
            &agent,
            &format!(
                "printf ok > {}",
                shell_quote(&in_workspace.display().to_string())
            ),
            std::time::Duration::from_secs(30),
        )
        .expect("the confined command spawns");
    assert_eq!(
        allowed.exit_code,
        Some(0),
        "a write inside the workspace must succeed: {allowed:?}"
    );
    assert_eq!(
        std::fs::read_to_string(&in_workspace).ok().as_deref(),
        Some("ok"),
        "the workspace write is host-visible"
    );
    stack.teardown.shutdown();
}

/// Single-quote a value for safe bash embedding — the same rule the
/// bwrap engine uses for its own compositions (test-local copy; the
/// engine's helper is crate-private).
fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// The catalogue collapse leaves ONE publication per provider plugin:
/// the seam slot under the plugin's legacy rendezvous name. RED
/// (pd4-D4): the plugins published the concrete engine BESIDE the
/// slot, so the first boot after the slot inherited the legacy name
/// died on `service `prax/approval` belongs to a different contract` —
/// and even before that rename, the concrete engine resolved from a
/// live boot, contradicting the seam-only rule. After a real boot each
/// slot resolves under its legacy name and the concrete engine does
/// not: the engine is an implementation detail, not a publication.
#[tokio::test]
async fn provider_plugins_publish_only_the_seam_slots() {
    let dir = boot_dir("seam-only-publications");
    let stack = BootStackBuilder::new(config(&dir, Posture::Headless, 0))
        .build()
        .await
        .expect("the default headless boot");
    let ctx = &stack.ctx;

    ctx.try_service::<prax_contract::approval::ApprovalLedgerSlot>()
        .expect("the approval slot publishes under `prax/approval`");
    assert!(
        ctx.try_service::<prax_approval::approval::ApprovalService>()
            .is_err(),
        "the concrete approval engine is not a publication"
    );

    ctx.try_service::<prax_contract::ledger::EffectLedgerSlot>()
        .expect("the effect-ledger slot publishes under `prax/checkpoint-policy`");
    assert!(
        ctx.try_service::<prax_sessions::checkpoint::CheckpointPolicyService>()
            .is_err(),
        "the concrete checkpoint engine is not a publication"
    );

    ctx.try_service::<prax_contract::sandbox::SandboxPreflightSlot>()
        .expect("the sandbox slot publishes under `prax/sandbox`");
    assert!(
        ctx.try_service::<prax_sandbox_linux::SandboxService>()
            .is_err(),
        "the concrete sandbox engine is not a publication"
    );

    stack.teardown.shutdown();
}

// ---------- the jsonl write lease dies with the stack ----------

/// RED (lease): a shut-down, dropped stack held the `<session>.jsonl`
/// write lease FOREVER in-process — `JsonlSink` keeps every acquired
/// flock in a map that nothing evicts, and the sink outlives
/// `Host::shutdown`'s fiber disposal (the post-boot mounting publishes
/// through the root context, whose registrations cordis keeps for the
/// runtime's lifetime, so the session store — and the sink behind it —
/// is pinned past every drop). A second boot over the same data dir in
/// the SAME process then failed its first append with `session log <id>
/// is locked by pid <this process>` (cross-process restarts worked only
/// because the kernel releases flock at exit). The documented embedder
/// shape must hold: after an explicit `shutdown()`, the lock file is no
/// longer flocked and boot B appends to the SAME session. Red on the
/// pre-fix tree: the lock file stayed flocked and boot B's turn failed
/// with the lease error.
#[tokio::test]
async fn a_shut_down_stack_releases_the_session_write_lease() {
    let dir = boot_dir("lease-release");
    let make_config = || StackConfig {
        gateway: false,
        permissive: true,
        workspace: dir.clone(),
        data_dir: dir.join("data"),
        port: 0,
        token: None,
    };

    // Boot A over the data dir: one scripted turn settles (the sink
    // takes the session's write lease on its first append). The stack
    // (what `shutdown` did not move out of it) drops at block end.
    let agent = {
        let stack = BootStackBuilder::new(make_config())
            .model_client(Arc::new(ScriptedAttempts::with(Vec::new())))
            .build()
            .await
            .expect("boot A");
        let agents = stack
            .ctx
            .try_service::<AgentRegistrySlot>()
            .expect("agent registry resolves after boot A");
        let driver = stack
            .ctx
            .try_service::<TurnDriverSlot>()
            .expect("driver resolves after boot A");
        let agent = agents
            .registry
            .create(PrincipalId("operator".to_owned()), now_millis())
            .expect("agent creation");
        let agent_id = agent.id.clone();
        driver
            .driver
            .run_turn(agent_id, &agent.session, "hello")
            .await
            .expect("boot A's scripted turn settles");
        stack.teardown.shutdown();
        agent
    };

    {
        let lock_path = dir
            .join("data")
            .join("sessions")
            .join(format!("{}.jsonl.lock", agent.session.0));
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
            .expect("boot A took the lock file (it exists)");
        let flock = nix::fcntl::Flock::lock(lock, nix::fcntl::FlockArg::LockExclusiveNonblock);
        assert!(
            flock.is_ok(),
            "the write lease must be released by the stack's shutdown, \
             not held by the pinned sink forever: {flock:?}"
        );
    }

    // Boot B in the SAME process over the SAME data dir: a turn
    // appending to the SAME session must succeed.
    let stack_b = BootStackBuilder::new(make_config())
        .model_client(Arc::new(ScriptedAttempts::with(Vec::new())))
        .build()
        .await
        .expect("boot B over the same data dir");
    let agents_b = stack_b
        .ctx
        .try_service::<AgentRegistrySlot>()
        .expect("agent registry resolves after boot B");
    let driver_b = stack_b
        .ctx
        .try_service::<TurnDriverSlot>()
        .expect("driver resolves after boot B");
    let operator_b = agents_b
        .registry
        .create(PrincipalId("operator".to_owned()), now_millis())
        .expect("agent creation in boot B");
    let agent_b_id = operator_b.id.clone();
    driver_b
        .driver
        .run_turn(agent_b_id, &agent.session, "again")
        .await
        .expect("boot B appends to the SAME session in the same process");
    let events = ledger(&stack_b, &agent.session);
    assert!(
        events
            .iter()
            .any(|event| matches!(event, SessionEventData::UserMessage { .. })),
        "boot B's turn landed in the same session log: {} events",
        events.len()
    );
    stack_b.teardown.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------- the gateway's manual compact rides the boot's compactor ----------

/// RED guard for the boot's apply ORDER: the gateway mounts its wired
/// surfaces by resolving the CONTRACT slots its apply finds on the
/// context — applied before the compaction plugin, the compactor slot
/// would not be there and the manual compact route would answer
/// "no compactor is wired into this gateway". Through the REAL serve
/// boot, `compact_session` NEVER answers that refusal: the compaction
/// id, or the compaction's own honestly named refusal (an empty
/// session has nothing to compact over the scripted-less route), never
/// the missing-wiring one.
#[tokio::test]
async fn a_serve_boot_wires_the_compactor_the_gateway_compacts_through() {
    let dir = boot_dir("serve-compactor-wired");
    let stack = prax::boot_stack(&config(&dir, Posture::Serve, 0))
        .await
        .expect("serve boot");
    let gateway = stack
        .ctx
        .try_service::<prax_frontend_gateway::GatewayService>()
        .expect("the gateway resolves after boot");
    let agent = gateway
        .state
        .create_agent()
        .expect("the gateway mints an agent");
    let session = stack
        .ctx
        .try_service::<AgentRegistrySlot>()
        .expect("the agent registry resolves after boot")
        .registry
        .get(&agent)
        .expect("the agent entry")
        .session;
    let outcome = gateway.state.compact_session(&session).await;
    let no_compactor = matches!(
        &outcome,
        Err(prax_frontend_gateway::state::GatewayError::Refused(reason))
            if reason.contains("no compactor is wired")
    );
    assert!(
        !no_compactor,
        "the boot wired the compactor for the gateway: {outcome:?}"
    );
    stack.teardown.shutdown();
}
