//! Integration tests for the MCP stdio client: a configured stdio
//! server's tools register through the contract registry under
//! `mcp/<server>/<tool>` names, calls round-trip through the executor's
//! policy gate (allowed calls reach the server, denied calls never
//! dispatch), and a dead server yields an honest tool failure.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use prax_contract::error::Error;
use prax_contract::llm::ContentBlock;
use prax_contract::session::{AgentId, SessionId, StepId, Timestamp, TurnId};
use prax_contract::tool::{
    CancellationToken, PolicyGate, ToolBatch, ToolCall, ToolCallId, ToolOutcome, ToolRegistry,
};
use prax_mcp_manager::{McpManagerService, ServerSpec};
use prax_permission_policy::LivePolicy;
use prax_permission_policy::policy::{Effect, Policy, Rule};
use prax_tools::ToolExecutorService;
use prax_tools::registry::ToolRegistryService;

/// The cargo-built fake stdio MCP server (see `[[bin]]` in
/// Cargo.toml); each test spawns it fresh as its server process.
fn fake_server_path() -> String {
    env!("CARGO_BIN_EXE_fake-mcp-server").to_owned()
}

/// A spec for one fake server under `name`, logging every received
/// request method to `log`.
fn spec(name: &str, args: &[&str], log: &Path) -> ServerSpec {
    let mut env = BTreeMap::new();
    env.insert(
        "PRAX_FAKE_MCP_CALL_LOG".to_owned(),
        log.display().to_string(),
    );
    ServerSpec {
        name: name.to_owned(),
        command: fake_server_path(),
        args: args.iter().map(|argument| (*argument).to_owned()).collect(),
        env,
        inherit_env: false,
    }
}

/// A fresh unique log path; the server appends there.
fn log_path(tag: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "prax-mcp-test-{tag}-{}-{:?}.log",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or_default()
    ))
}

/// A manager configured with one healthy `demo` server (handshake +
/// tools/list already done when `configure` resolves).
async fn demo_manager(tag: &str, args: &[&str]) -> (Arc<McpManagerService>, PathBuf) {
    let log = log_path(tag);
    let manager = Arc::new(McpManagerService::new());
    manager.configure(vec![spec("demo", args, &log)]).await;
    (manager, log)
}

/// Execute one call through the REAL executor over the REAL registry
/// with a policy that allows the `mcp/demo/*` namespace (or nothing,
/// for the deny phase).
fn execute_one(
    executor: &ToolExecutorService,
    registry: &dyn ToolRegistry,
    tool: &str,
    arguments: serde_json::Value,
) -> ToolOutcome {
    let batch = ToolBatch {
        agent: AgentId(uuid::Uuid::new_v4()),
        session: SessionId(uuid::Uuid::new_v4()),
        step: (TurnId(1), StepId(1)),
        snapshot: registry.snapshot(),
        calls: vec![ToolCall {
            call_id: ToolCallId(format!("call-{}", uuid::Uuid::new_v4())),
            // The model addresses the tool by its full display name;
            // the namespace is everything up to the LAST separator
            // (`mcp/<server>`), the name the rest.
            name: match tool.rsplit_once('/') {
                Some((namespace, name)) => prax_contract::tool::NamespacedName {
                    namespace: namespace.to_owned(),
                    name: name.to_owned(),
                },
                None => prax_contract::tool::NamespacedName {
                    namespace: String::new(),
                    name: tool.to_owned(),
                },
            },
            arguments,
        }],
        cancellation: CancellationToken::new(),
    };
    executor
        .execute(&batch, Timestamp(0))
        .into_iter()
        .next()
        .map(|settled| settled.outcome)
        .expect("one settled call")
}

/// RED (p0a): the manager was an M1 stub — `configure` refused and no
/// server ever spawned. A configured stdio server must come up through
/// the real protocol handshake, expose its tool list, and register
/// both tools through the contract registry under `mcp/<server>/<tool>`
/// names with the server-declared inputSchema verbatim.
#[tokio::test(flavor = "multi_thread")]
async fn a_configured_stdio_server_registers_its_tools() {
    let (manager, log) = demo_manager("register", &[]).await;

    let status = manager.status();
    assert_eq!(
        status.len(),
        1,
        "the configured server is live after configure: {status:?}"
    );
    assert_eq!(
        status[0].tools,
        vec!["echo".to_owned(), "shout".to_owned()],
        "the server's declared tool list, in declaration order: {status:?}"
    );
    assert!(
        manager.warnings().is_empty(),
        "a healthy server warns nothing: {:?}",
        manager.warnings()
    );
    let log_text = std::fs::read_to_string(&log).expect("the server logs its requests");
    assert!(
        log_text.contains("initialize") && log_text.contains("tools/list"),
        "the handshake reached the server: {log_text}"
    );

    // Move-and-coerce: a typed binding unsizes without an `as` cast.
    let registry: Arc<dyn ToolRegistry> = Arc::new(ToolRegistryService::new());
    let registered = manager
        .register_tools(registry.as_ref())
        .expect("registration into a fresh registry");
    assert_eq!(registered, 2, "both server tools register");

    let snapshot = registry.snapshot();
    let names: Vec<String> = snapshot
        .schemas
        .iter()
        .map(|schema| schema.name.to_string())
        .collect();
    assert!(
        names.contains(&"mcp/demo/echo".to_owned()) && names.contains(&"mcp/demo/shout".to_owned()),
        "the tools register under the mcp/<server>/<tool> names: {names:?}"
    );
    let echo = snapshot
        .schemas
        .iter()
        .find(|schema| schema.name.to_string() == "mcp/demo/echo")
        .expect("the echo schema is registered");
    assert_eq!(
        echo.description, "Echo the text argument back verbatim",
        "the server's description travels to the model"
    );
    assert_eq!(
        echo.parameters,
        serde_json::json!({
            "type": "object",
            "properties": {
                "text": { "type": "string", "description": "the text" },
                "extra": { "type": "boolean" },
            },
            "required": ["text"],
        }),
        "the registered schema is the server-declared inputSchema verbatim: {}",
        echo.parameters
    );
}

/// RED (p0a): MCP tools did not exist, so nothing rode the executor's
/// gate. An ALLOWED `mcp/demo/echo` call must round-trip through the
/// real executor gate to the server and settle Succeeded with the
/// echoed text — while the DEFAULT deny (no operator rule for
/// `mcp/*`) must refuse the call as `SecurityDenied` BEFORE dispatch:
/// the server's log proves the call never reached it.
#[tokio::test(flavor = "multi_thread")]
async fn an_mcp_tool_call_round_trips_through_the_gate() {
    // The allowed call: an operator rule allowlists the server's
    // namespace; the call dispatches and the server answers.
    let (manager, allowed_log) = demo_manager("gate-allow", &[]).await;
    // Move-and-coerce: a typed binding unsizes without an `as` cast.
    let registry: Arc<dyn ToolRegistry> = Arc::new(ToolRegistryService::new());
    manager
        .register_tools(registry.as_ref())
        .expect("registration");
    let allow: Arc<dyn PolicyGate> = Arc::new(LivePolicy::new(Policy::from_rules(
        vec![Rule::exact("mcp/demo/*", Effect::Allow)],
        Effect::Deny,
    )));
    let executor = ToolExecutorService::with_gate(Arc::clone(&registry), 4, allow);
    let settled = execute_one(
        &executor,
        registry.as_ref(),
        "mcp/demo/echo",
        serde_json::json!({ "text": "ping" }),
    );
    let ToolOutcome::Succeeded { content, .. } = settled else {
        panic!("the allowed mcp tool call must succeed: {settled:?}");
    };
    assert!(
        content.iter().any(|block| matches!(
            block,
            ContentBlock::Text { text } if text == "ping"
        )),
        "the server's echoed answer is the model-visible content: {content:?}"
    );
    let allowed = std::fs::read_to_string(&allowed_log).expect("the allowed server logs");
    assert!(
        allowed.contains("tools/call echo"),
        "the call reached the server: {allowed}"
    );

    // The denied call: the shipped postures carry no mcp/* rule, so the
    // default deny answers — the executor refuses the call BEFORE any
    // dispatch and the server never sees it.
    let (manager, denied_log) = demo_manager("gate-deny", &[]).await;
    // Move-and-coerce: a typed binding unsizes without an `as` cast.
    let registry: Arc<dyn ToolRegistry> = Arc::new(ToolRegistryService::new());
    manager
        .register_tools(registry.as_ref())
        .expect("registration");
    let deny: Arc<dyn PolicyGate> = Arc::new(LivePolicy::new(Policy::from_rules(
        Vec::new(),
        Effect::Deny,
    )));
    let executor = ToolExecutorService::with_gate(Arc::clone(&registry), 4, deny);
    let settled = execute_one(
        &executor,
        registry.as_ref(),
        "mcp/demo/echo",
        serde_json::json!({ "text": "ping" }),
    );
    assert!(
        matches!(
            settled,
            ToolOutcome::Failed {
                error: Error::SecurityDenied { .. },
                ..
            }
        ),
        "the default deny refuses the call before dispatch: {settled:?}"
    );
    let denied = std::fs::read_to_string(&denied_log).expect("the denied server logs");
    assert!(
        !denied.contains("tools/call"),
        "a policy-denied call never spawns a dispatch — the server saw only the \
         handshake: {denied}"
    );
}

/// RED (p0a): a dead server had no story at all (no servers existed).
/// A server that dies the moment a call arrives must settle the call
/// as an honest FAILED outcome that names the server — never a hang,
/// a panic, or a silent success.
#[tokio::test(flavor = "multi_thread")]
async fn a_dead_server_yields_an_honest_tool_failure() {
    let (manager, log) = demo_manager("dead", &["--die-on-call"]).await;
    // Move-and-coerce: a typed binding unsizes without an `as` cast.
    let registry: Arc<dyn ToolRegistry> = Arc::new(ToolRegistryService::new());
    manager
        .register_tools(registry.as_ref())
        .expect("registration — the server was alive through the handshake");
    let allow: Arc<dyn PolicyGate> = Arc::new(LivePolicy::new(Policy::from_rules(
        vec![Rule::exact("mcp/demo/*", Effect::Allow)],
        Effect::Deny,
    )));
    let executor = ToolExecutorService::with_gate(Arc::clone(&registry), 4, allow);
    let settled = execute_one(
        &executor,
        registry.as_ref(),
        "mcp/demo/echo",
        serde_json::json!({ "text": "ping" }),
    );
    let ToolOutcome::Failed { content, .. } = settled else {
        panic!("a dead server must fail the call honestly: {settled:?}");
    };
    let text: Vec<&str> = content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    let text = text.join("\n");
    assert!(
        text.contains("demo"),
        "the failure names the server: {text}"
    );
    assert!(
        text.contains("connection lost") || text.contains("write to the server failed"),
        "the failure says what happened to the connection: {text}"
    );
    let logged = std::fs::read_to_string(&log).expect("the dying server logs first");
    assert!(
        logged.contains("tools/call echo"),
        "the call DID dispatch (the server died answering it): {logged}"
    );
}

/// RED (parity-f2c-1): server names were unvalidated — `../evil` and
/// a 65-character name configured and came up like any server. The
/// rule is `^[A-Za-z0-9_.-]{1,64}$`: a violating NAME is skipped at
/// configure with a visible warning naming it, while a valid name —
/// the full charset, at the 64-character limit — still comes up.
#[tokio::test]
async fn hostile_server_names_are_skipped_with_a_warning() {
    let log = log_path("server-names");
    let long_ok = "a".repeat(64);
    let too_long = "b".repeat(65);
    let manager = Arc::new(McpManagerService::new());
    manager
        .configure(vec![
            spec(&long_ok, &[], &log),
            spec("../evil", &[], &log),
            spec(&too_long, &[], &log),
        ])
        .await;
    let status = manager.status();
    assert_eq!(
        status.len(),
        1,
        "only the valid-name server is live: {status:?}"
    );
    assert_eq!(
        status[0].name, long_ok,
        "the valid 64-character name comes up: {status:?}"
    );
    let warnings = manager.warnings();
    assert_eq!(
        warnings.len(),
        2,
        "one skip warning per hostile server name: {warnings:?}"
    );
    assert!(
        warnings
            .iter()
            .any(|warning| warning.contains(r#""../evil""#) && warning.contains("not allowed")),
        "the traversal name is refused, repr-escaped: {warnings:?}"
    );
    assert!(
        warnings
            .iter()
            .any(|warning| warning.contains(&too_long) && warning.contains("not allowed")),
        "the overlong name is refused: {warnings:?}"
    );
}

/// RED (parity-f2c-1): tool names from `tools/list` were registered
/// verbatim — `""`, `../run`, `a/b`, `*`, tab and newline carriers,
/// `builtin/run`, `.` and `..` all reached the model-facing schema
/// snapshot. A tool name violating `^[A-Za-z0-9_.-]{1,64}$` (or the
/// reserved `.`/`..`) must be skipped with a warning that names the
/// server and repr-escapes the offender, while a valid name registers.
#[tokio::test]
async fn hostile_tool_names_are_skipped_with_a_warning() {
    let overlong = "x".repeat(65);
    let tools = serde_json::json!([
        { "name": "b\ttab", "description": "tab carrier", "inputSchema": { "type": "object" } },
        { "name": "b\nnl", "description": "newline carrier", "inputSchema": { "type": "object" } },
        { "name": "", "description": "empty", "inputSchema": { "type": "object" } },
        { "name": "../run", "description": "traversal", "inputSchema": { "type": "object" } },
        { "name": "a/b", "description": "slash", "inputSchema": { "type": "object" } },
        { "name": "*", "description": "wildcard", "inputSchema": { "type": "object" } },
        { "name": "builtin/run", "description": "builtin-shaped", "inputSchema": { "type": "object" } },
        { "name": ".", "description": "dot", "inputSchema": { "type": "object" } },
        { "name": "..", "description": "dotdot", "inputSchema": { "type": "object" } },
        { "name": overlong, "description": "overlong", "inputSchema": { "type": "object" } },
        { "name": "good_tool-1", "description": "valid", "inputSchema": { "type": "object" } },
    ]);
    let tools_file = log_path("hostile-tools");
    std::fs::write(&tools_file, tools.to_string()).expect("plant the hostile tools/list reply");
    let mut env = BTreeMap::new();
    env.insert(
        "PRAX_FAKE_MCP_CALL_LOG".to_owned(),
        log_path("hostile-tools-log").display().to_string(),
    );
    env.insert(
        "PRAX_FAKE_MCP_TOOLS_FILE".to_owned(),
        tools_file.display().to_string(),
    );
    let manager = Arc::new(McpManagerService::new());
    manager
        .configure(vec![ServerSpec {
            name: "evilnames".to_owned(),
            command: fake_server_path(),
            args: Vec::new(),
            env,
            inherit_env: false,
        }])
        .await;
    let status = manager.status();
    assert_eq!(status.len(), 1, "the server itself stays live: {status:?}");
    assert_eq!(
        status[0].tools,
        vec!["good_tool-1".to_owned()],
        "only the valid tool name survives: {status:?}"
    );
    let warnings = manager.warnings();
    assert_eq!(
        warnings.len(),
        1,
        "one bounded warning reports the skips: {warnings:?}"
    );
    let warning = warnings.first().map(String::as_str).unwrap_or_default();
    assert!(
        warning.contains("evilnames") && warning.contains("skipped"),
        "the warning names the server and the consequence: {warning}"
    );
    assert!(
        warning.contains(r#""b\ttab""#),
        "the first offender is repr-escaped: {warning}"
    );
    assert!(
        !warning.contains(['\t', '\n']),
        "no control character forges the log line: {warning}"
    );
    let registry: Arc<dyn ToolRegistry> = Arc::new(ToolRegistryService::new());
    let registered = manager
        .register_tools(registry.as_ref())
        .expect("registration into a fresh registry");
    assert_eq!(registered, 1, "exactly the valid tool registers");
    let names: Vec<String> = registry
        .snapshot()
        .schemas
        .iter()
        .map(|schema| schema.name.to_string())
        .collect();
    assert_eq!(
        names,
        vec!["mcp/evilnames/good_tool-1".to_owned()],
        "no hostile name reaches the model-facing snapshot: {names:?}"
    );
}

/// RED (parity-f2c-2): MCP servers inherited the operator's FULL
/// environment — a planted canary secret reached the child process
/// untouched. The default must be an allowlist of environment-setup
/// variables (PATH, HOME, ...) plus the server's own configured
/// entries — never the operator's credentials. The per-server
/// `inherit_env = true` opt-in passes the full environment.
#[tokio::test]
async fn the_default_server_env_is_an_allowlist_not_the_operator_environment() {
    let canary = format!("PRAX_CANARY_{}", uuid::Uuid::new_v4().simple());
    // SAFETY: the name is unique to this test (no other test reads
    // it), the write happens before this test spawns anything, and
    // the variable is removed again at the end.
    unsafe { std::env::set_var(&canary, "canary-secret-value") };
    let dump = log_path("env-dump");
    let mut env = BTreeMap::new();
    env.insert(
        "PRAX_FAKE_MCP_CALL_LOG".to_owned(),
        log_path("env-log").display().to_string(),
    );
    env.insert(
        "PRAX_FAKE_MCP_ENV_DUMP".to_owned(),
        dump.display().to_string(),
    );
    env.insert("SERVER_SETTING".to_owned(), "configured-value".to_owned());
    // The opt-in server: identical except `inherit_env = true`, so
    // the two dumps differ exactly by the environment policy.
    let inherited_dump = log_path("env-dump-inherited");
    let mut inherited_env = env.clone();
    inherited_env.insert(
        "PRAX_FAKE_MCP_ENV_DUMP".to_owned(),
        inherited_dump.display().to_string(),
    );
    let manager = Arc::new(McpManagerService::new());
    manager
        .configure(vec![
            ServerSpec {
                name: "filtered".to_owned(),
                command: fake_server_path(),
                args: Vec::new(),
                env,
                inherit_env: false,
            },
            ServerSpec {
                name: "inheriting".to_owned(),
                command: fake_server_path(),
                args: Vec::new(),
                env: inherited_env,
                inherit_env: true,
            },
        ])
        .await;
    assert_eq!(manager.status().len(), 2, "both servers are live");
    let dumped =
        std::fs::read_to_string(&dump).expect("the server dumped the environment it received");
    assert!(
        dumped.contains("PATH=") && dumped.contains("HOME="),
        "environment-setup variables pass: {dumped}"
    );
    assert!(
        dumped.contains("SERVER_SETTING=configured-value"),
        "the configured env entries pass on top: {dumped}"
    );
    assert!(
        !dumped.contains(&canary),
        "the planted operator secret is withheld: {dumped}"
    );
    assert!(
        !dumped.contains("canary-secret-value"),
        "the secret value never reaches the child: {dumped}"
    );
    let inherited = std::fs::read_to_string(&inherited_dump)
        .expect("the opt-in server dumped the environment it received");
    assert!(
        inherited.contains(&canary) && inherited.contains("canary-secret-value"),
        "inherit_env = true passes the operator's full environment: {inherited}"
    );
    // SAFETY: the same uniquely-named variable this test planted.
    unsafe { std::env::remove_var(&canary) };
}
