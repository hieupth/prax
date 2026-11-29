//! The flattened boot's shutdown parity: every resource fiber disposal
//! used to free is released by the boot's ordered teardown list, pinned
//! through the public boot (`boot_stack` / [`BootStackBuilder`]). The
//! tests run under one gate — each boots its own stack, and the
//! terminal state directories they observe are identified by set
//! difference, which only holds when no sibling test boots concurrently
//! in this binary (cargo runs test binaries serially; the gate
//! serializes within it).

use std::collections::BTreeMap;
use std::collections::VecDeque;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use prax::BootStackBuilder;
use prax::StackConfig;
use prax::contract::auth::PrincipalId;
use prax::contract::llm::{
    AssembledAttempt, ContentBlock, FinishReason, LlmFailure, LlmRequest, ModelClient,
};
use prax::contract::session::AgentId;
use prax_sessions::core::now_millis;

/// Serializes the three tests: each observes filesystem state (the
/// terminal engine's state directories all carry THIS process's pid in
/// their names, so concurrent boots in one binary cannot tell each
/// other's apart).
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn boot_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("prax-teardown-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir boot dir");
    dir
}

fn config(dir: &Path) -> StackConfig {
    StackConfig {
        gateway: false,
        permissive: true,
        workspace: dir.to_path_buf(),
        data_dir: dir.join("data"),
        port: 0,
        token: None,
    }
}

/// Replies in push order; when the script runs dry it answers "done"
/// (a miscounted script fails the flow loudly, not by hanging).
struct ScriptedAttempts {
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

/// Every terminal state directory this process could own: the engine's
/// own parent choice (`XDG_RUNTIME_DIR` when it is a directory, else
/// the temp dir) scanned for the `prax-shell-state-<pid>-<random>`
/// leaves. Under [`SERIAL`] the set changes only when THIS test's
/// stack runs a command.
fn state_dirs() -> Vec<PathBuf> {
    let prefix = format!("prax-shell-state-{}-", std::process::id());
    let mut roots = Vec::new();
    if let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR") {
        roots.push(PathBuf::from(runtime));
    }
    roots.push(std::env::temp_dir());
    let mut found = Vec::new();
    for root in &roots {
        let Ok(entries) = std::fs::read_dir(root) else {
            continue;
        };
        for entry in entries.flatten() {
            if entry.file_name().to_string_lossy().starts_with(&prefix) {
                found.push(entry.path());
            }
        }
    }
    found.sort();
    found
}

// ---------- the MCP server's child dies with the stack ----------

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
  esac
done
"#;

/// RED guard for the mcp-manager teardown step: the manager's server
/// connections were dropped by fiber disposal withdrawing the
/// publication — the child behind each is spawned `kill_on_drop`, and
/// the registered MCP tools hold connection clones, so the boot's
/// shutdown list must kill (and reap) the server itself. The fake
/// server writes its own pid; after `shutdown()` that process is gone.
#[tokio::test(flavor = "multi_thread")]
async fn a_shut_down_stack_kills_the_mcp_server_process() {
    let _gate = SERIAL.lock().await;
    let dir = boot_dir("mcp-shutdown");
    let pid_file = dir.join("server.pid");
    let mut script = String::from("printf '%s\\n' \"$$\" > \"$PRAX_FAKE_MCP_PID_FILE\"\n");
    script.push_str(FAKE_SERVER_SCRIPT);
    let mut env = BTreeMap::new();
    env.insert(
        "PRAX_FAKE_MCP_PID_FILE".to_owned(),
        pid_file.display().to_string(),
    );
    let stack = BootStackBuilder::new(config(&dir))
        .with_mcp_servers(vec![prax_mcp_manager::ServerSpec {
            name: "demo".to_owned(),
            command: "sh".to_owned(),
            args: vec!["-c".to_owned(), script],
            env,
            inherit_env: false,
        }])
        .build()
        .await
        .expect("the boot spawns the configured server");
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    while !pid_file.exists() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the fake server never wrote its pid"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let pid: u32 = std::fs::read_to_string(&pid_file)
        .expect("the pid file")
        .trim()
        .parse()
        .expect("the pid");
    let proc_entry = PathBuf::from(format!("/proc/{pid}"));
    assert!(proc_entry.exists(), "the server is alive before shutdown");
    stack.teardown.shutdown();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    while proc_entry.exists() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the MCP server outlived the stack: pid {pid}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

// ---------- running background tasks die with the stack ----------

/// RED guard for the background-registry teardown step: running
/// background task trees were killed by fiber disposal dropping the
/// registry — the boot's shutdown list must sweep them itself. A
/// five-second sleeper is Running when the stack shuts down; the
/// sweep kills it, so its completion marker never lands.
#[tokio::test(flavor = "multi_thread")]
async fn a_shut_down_stack_sweeps_running_background_tasks() {
    let _gate = SERIAL.lock().await;
    let dir = boot_dir("bg-shutdown");
    let marker = dir.join("bg-done.marker");
    let command = format!("sleep 5 && echo done > {}", marker.display());
    let stack = BootStackBuilder::new(config(&dir))
        .model_client(Arc::new(ScriptedAttempts::with(vec![tool_call_attempt(
            "builtin/run",
            &serde_json::json!({ "command": command, "run_in_background": true }).to_string(),
        )])))
        .build()
        .await
        .expect("headless boot");
    let agent = stack
        .agents
        .create(PrincipalId("operator".to_owned()), now_millis())
        .expect("agent creation");
    // The run tool's shell key — the session id wearing an agent id —
    // is the background task's owner, so the snapshot keys on it too.
    let shell_key = AgentId(agent.session.0);
    let tool_ctx = prax::contract::tool::ToolContext {
        session: agent.session.clone(),
        agent: AgentId(uuid::Uuid::new_v4()),
        cancellation: prax::contract::tool::CancellationToken::new(),
    };
    let registry = std::sync::Arc::clone(&stack.registry);
    let snapshot = registry.snapshot();
    let run = registry
        .resolve(&snapshot, "builtin/run")
        .expect("run mounted");
    let _ = run
        .implementation
        .invoke_with_session(
            &tool_ctx,
            &serde_json::json!({
                "command": command,
                "run_in_background": true
            }),
        )
        .expect("session-aware call");
    let background = stack
        .background
        .as_ref()
        .expect("the background registry resolves after boot");
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    while background.snapshot(&shell_key, "bg-1").is_none() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the background task never registered"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    stack.teardown.shutdown();
    // The sweep killed the sleeper inside shutdown(): wait past the
    // command's own runtime — a survivor would complete it and write
    // the marker.
    tokio::time::sleep(std::time::Duration::from_secs(6)).await;
    assert!(
        !marker.exists(),
        "a background task outlived the stack and completed its command"
    );
}

// ---------- the terminal state directory goes with the stack ----------

/// RED guard for the terminal teardown step: the shell engine's
/// private state directory was removed by fiber disposal dropping the
/// service — the boot's shutdown list must release it itself. One real
/// command makes the engine create `prax-shell-state-<pid>-<random>`
/// under the runtime parent; after `shutdown()` the directory is gone.
/// The directory is identified by set difference over a serial gate
/// (see [`SERIAL`]), not by its random leaf.
#[tokio::test(flavor = "multi_thread")]
async fn a_shut_down_stack_removes_the_terminal_state_dir() {
    let _gate = SERIAL.lock().await;
    let dir = boot_dir("terminal-shutdown");
    let stack = BootStackBuilder::new(config(&dir))
        .model_client(Arc::new(ScriptedAttempts::with(vec![tool_call_attempt(
            "builtin/run",
            // The command must CHANGE the shell's tracked state: the
            // wrapper publishes a record (and the engine adopts it)
            // only for what the command actually changed.
            r#"{"command":"export NOTE=c9 && echo hi"}"#,
        )])))
        .build()
        .await
        .expect("headless boot");
    let agent = stack
        .agents
        .create(PrincipalId("operator".to_owned()), now_millis())
        .expect("agent creation");

    let before = state_dirs();
    stack
        .driver
        .run_turn(agent.id, &agent.session, "run export note")
        .await
        .expect("one scripted turn");
    let after = state_dirs();
    let mut created: Vec<PathBuf> = after
        .iter()
        .filter(|path| !before.contains(path))
        .cloned()
        .collect();
    assert_eq!(
        created.len(),
        1,
        "the turn created exactly one terminal state dir: {created:?}"
    );
    let state_dir = created.remove(0);
    assert!(state_dir.is_dir(), "the state dir exists before shutdown");
    stack.teardown.shutdown();
    assert!(
        !state_dir.exists(),
        "the terminal state dir outlived the stack: {}",
        state_dir.display()
    );
}

// ---------- a busy MCP server dies with the stack ----------

/// The fake server with a delaying tools/call: the pid write (as
/// always) plus an echo that answers only after
/// `PRAX_FAKE_MCP_TOOL_DELAY` seconds — long enough that a direct
/// invoke is IN FLIGHT (holding the connection's io lock) when the
/// stack shuts down.
const BUSY_SERVER_SCRIPT: &str = r#"
log="${PRAX_FAKE_MCP_CALL_LOG}"
printf '%s\n' "$$" > "${PRAX_FAKE_MCP_PID_FILE}"
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      env printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2024-11-05","capabilities":{"tools":{}},"serverInfo":{"name":"fake","version":"1.0.0"}}}\n' "$id" ;;
    *'"initialized"'*) ;;
    *'"method":"tools/list"'*)
      env printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"echo","description":"Echo the text argument back verbatim","inputSchema":{"type":"object","properties":{"text":{"type":"string"}},"required":["text"]}}]}}\n' "$id" ;;
    *'"method":"tools/call"'*)
      env sleep "${PRAX_FAKE_MCP_TOOL_DELAY:-0}"
      text=$(printf '%s' "$line" | sed -n 's/.*"text":"\([^"]*\)".*/\1/p')
      env printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"%s"}],"isError":false}}\n' "$id" "$text" ;;
  esac
done
"#;

/// RED guard for the kill's UNCONDITIONALITY: the child lives under its
/// OWN lock precisely because a tool call in flight holds the io lock
/// for the whole round-trip — a kill that tried to take io (or skipped
/// on contention) would strand a busy server past shutdown. The fake
/// delays its tools/call answer, a direct invoke parks in flight, and
/// the stack shuts down under it: the server pid is gone within the
/// deadline, and the parked call fails honestly.
#[tokio::test(flavor = "multi_thread")]
async fn a_shut_down_stack_kills_a_busy_mcp_server() {
    let _gate = SERIAL.lock().await;
    let dir = boot_dir("mcp-busy-shutdown");
    let pid_file = dir.join("server.pid");
    let mut env = BTreeMap::new();
    env.insert(
        "PRAX_FAKE_MCP_PID_FILE".to_owned(),
        pid_file.display().to_string(),
    );
    env.insert("PRAX_FAKE_MCP_TOOL_DELAY".to_owned(), "12".to_owned());
    let stack = BootStackBuilder::new(config(&dir))
        .with_mcp_servers(vec![prax_mcp_manager::ServerSpec {
            name: "demo".to_owned(),
            command: "sh".to_owned(),
            args: vec!["-c".to_owned(), BUSY_SERVER_SCRIPT.to_owned()],
            env,
            inherit_env: false,
        }])
        .build()
        .await
        .expect("the boot spawns the configured server");
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    while !pid_file.exists() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the fake server never wrote its pid"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let pid: u32 = std::fs::read_to_string(&pid_file)
        .expect("the pid file")
        .trim()
        .parse()
        .expect("the pid");
    let proc_entry = PathBuf::from(format!("/proc/{pid}"));
    assert!(proc_entry.exists(), "the server is alive before the call");
    let registry = std::sync::Arc::clone(&stack.registry);
    let snapshot = registry.snapshot();
    let echo = registry
        .resolve(&snapshot, "mcp/demo/echo")
        .expect("the server's tool mounted");
    // The call parks in flight on a plain thread: invoke is sync and
    // blocks this thread for the whole (delayed) round-trip.
    let parked = std::thread::spawn(move || {
        format!(
            "{:?}",
            echo.implementation
                .invoke(serde_json::json!({ "text": "busy" }))
        )
    });
    // The request is written and the io lock is held for the delayed
    // answer long before the sleep ends.
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    stack.teardown.shutdown();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    while proc_entry.exists() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "a BUSY MCP server outlived the stack: pid {pid}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let outcome_text = parked
        .join()
        .unwrap_or_else(|panic| format!("the parked call panicked: {panic:?}"));
    assert!(
        outcome_text.starts_with("Failed {"),
        "the parked call fails honestly once the server is gone: {outcome_text}"
    );
}

// ---------- the FAIL path releases too ----------

/// RED guard for the fail-path teardown: a boot that fails AFTER the
/// manager spawned its server children (the blocked bind fires last,
/// after the whole step set) must not leave the child alive — the
/// shutdown list runs on the failed boot's release, and the server
/// process is gone within the deadline. The clean-shutdown sibling
/// above pins the lived-in stack; this one pins the half-built one.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_boot_kills_its_spawned_mcp_server() {
    let _gate = SERIAL.lock().await;
    let dir = boot_dir("mcp-failed-boot");
    let pid_file = dir.join("server.pid");
    // The plain fake script writes no pid; prepend the pid line the
    // probe reads (the mcp-shutdown test's pattern).
    let mut script = String::from("printf '%s\\n' \"$$\" > \"$PRAX_FAKE_MCP_PID_FILE\"\n");
    script.push_str(FAKE_SERVER_SCRIPT);
    let mut env = BTreeMap::new();
    env.insert(
        "PRAX_FAKE_MCP_PID_FILE".to_owned(),
        pid_file.display().to_string(),
    );
    let squatter = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("squatter");
    let port = squatter.local_addr().expect("addr").port();
    // SERVE posture: the gateway bind is the boot's LAST fallible
    // step, and the occupied port makes it refuse — after the whole
    // step set and the post-boot mounting built over the spawned
    // server.
    let serve = StackConfig {
        gateway: true,
        permissive: false,
        workspace: dir.clone(),
        data_dir: dir.join("data"),
        port,
        token: None,
    };
    let Err(error) = BootStackBuilder::new(serve)
        .with_mcp_servers(vec![prax_mcp_manager::ServerSpec {
            name: "demo".to_owned(),
            command: "sh".to_owned(),
            args: vec!["-c".to_owned(), script],
            env,
            inherit_env: false,
        }])
        .build()
        .await
    else {
        panic!("the blocked bind must fail the boot");
    };
    assert!(error.contains("cannot bind"), "the bind refusal: {error}");
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    let pid: u32 = loop {
        if let Ok(text) = std::fs::read_to_string(&pid_file) {
            break text.trim().parse().expect("the pid");
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the fake server never wrote its pid"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    };
    let proc_entry = PathBuf::from(format!("/proc/{pid}"));
    // The boot's fail path releases BEFORE returning, so by the time
    // the error is in hand the child is normally already gone; the
    // deadline loop is the guard — with the release removed the child
    // survives past this point and the assertion names it.
    while proc_entry.exists() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the MCP server outlived the FAILED boot: pid {pid}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    drop(squatter);
}
