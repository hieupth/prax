//! prax-mcp-manager — MCP stdio servers from the trusted profile.
//!
//! # What this crate is
//!
//! The `prax/mcp-manager` service: it owns MCP server connections. The
//! server list comes from the trusted profile only (`prax.toml
//! [mcp.servers]` through the boot) — never from the model: nothing
//! client-facing reaches [`McpManagerService::configure`], so the
//! model cannot install or modify servers.
//!
//! `configure` spawns each configured server as a child process over
//! stdio pipes and speaks the MCP protocol across them: the JSON-RPC
//! `initialize` handshake, `notifications/initialized`, then
//! `tools/list`. A server that fails to start (spawn failure, hung or
//! broken handshake) is DROPPED with a warning the boot prints — one
//! broken server never fails the stack, and never fails silently.
//! Tools-only this wave: resources stay out, and a dead server's tool
//! call settles as an honest failure (no reconnect).
//!
//! Each server-declared tool registers through the CONTRACT registry
//! slot (`prax/tool-registry`) as a first-class
//! [`ToolImpl`](prax_contract::tool::ToolImpl) named
//! `mcp/<server>/<tool>`, schema = the server-declared `inputSchema`
//! verbatim — so MCP tools resolve through the frozen per-step
//! snapshot and pass the executor's policy gate like every tool. The
//! shipped postures carry no `mcp/*` rule: the operator allowlists
//! servers through `[policy]` rules; anything unruly falls to the
//! default deny.
//!
//! # How to check this crate
//!
//! ```text
//! cargo test -p prax-mcp-manager
//! ```

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use cordis_core::{Context, Plugin};
use prax_contract::error::Error;
use prax_contract::llm::ContentBlock;
use prax_contract::tool::{
    NamespacedName, Provenance, ToolDefinition, ToolImpl, ToolOutcome, ToolRegistry,
};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

/// The protocol budget, shared by the handshake and every tool call:
/// generous enough for a cold-starting `npx`-based server, short
/// enough that a hung server cannot stall a boot or a turn forever.
const PROTOCOL_TIMEOUT: Duration = Duration::from_secs(30);

/// The protocol version this client declares in `initialize`; the
/// server answers with its own and the pair proceeds.
const PROTOCOL_VERSION: &str = "2024-11-05";

/// How the client names itself to the server.
const CLIENT_NAME: &str = "prax";

/// The cap on `tools/list` pages followed: a server that keeps
/// returning new cursors is misbehaving, and the boot drops it with a
/// warning instead of looping.
const MAX_TOOL_PAGES: usize = 50;

/// One configured MCP server: a stdio command with arguments and extra
/// environment. Configured by the trusted profile only.
#[derive(Clone, PartialEq, Eq)]
pub struct ServerSpec {
    /// The configured name; tool names become `mcp/<name>/<tool>`.
    pub name: String,
    /// The executable to spawn.
    pub command: String,
    /// Command-line arguments, in order.
    pub args: Vec<String>,
    /// Extra environment for the child. Values are credentials as
    /// often as not — [`Debug for ServerSpec`] prints the keys only.
    pub env: BTreeMap<String, String>,
}

impl std::fmt::Debug for ServerSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The env values are routinely secrets (API keys); the keys
        // say what is configured, the values are never printed.
        f.debug_struct("ServerSpec")
            .field("name", &self.name)
            .field("command", &self.command)
            .field("args", &self.args)
            .field("env", &self.env.keys().collect::<Vec<_>>())
            .finish()
    }
}

/// One tool a server declared, kept as declared.
#[derive(Debug, Clone)]
struct ToolEntry {
    name: String,
    description: String,
    input_schema: Value,
}

/// The status view of one live server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerEntry {
    /// The configured name.
    pub name: String,
    /// The tool names the server declared, in declaration order.
    pub tools: Vec<String>,
}

/// How one MCP round-trip failed. Distinctions the tool settlement
/// needs: a timeout maps to the contract's `Timeout`, everything else
/// is an honest failure whose text names what happened.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
enum McpFailure {
    /// The server did not answer within [`PROTOCOL_TIMEOUT`].
    #[error("no answer within {timeout:?}")]
    TimedOut {
        /// The budget that was exceeded.
        timeout: Duration,
    },
    /// The transport died: the write failed or the server closed its
    /// output before answering.
    #[error("{0}")]
    Connection(
        /// What happened, in client-safe wording.
        String,
    ),
    /// The server answered with a JSON-RPC error object.
    #[error("the server answered an error: {0}")]
    Server(
        /// The server's message.
        String,
    ),
}

/// One live server connection: the child process and its pipes, plus
/// the runtime handle the synchronous tool path blocks on.
#[derive(Debug)]
struct ServerConnection {
    /// The stdio pipes and child, serialized: one request in flight at
    /// a time per server (responses are matched by id; a skipped line
    /// is a notification or a stale answer from an earlier call).
    io: tokio::sync::Mutex<ConnectionIo>,
    /// The runtime captured at configure time; `invoke` runs on the
    /// executor's plain threads and blocks on this handle.
    runtime: tokio::runtime::Handle,
    /// The next JSON-RPC request id.
    next_id: AtomicU64,
}

#[derive(Debug)]
struct ConnectionIo {
    stdin: tokio::process::ChildStdin,
    stdout: tokio::io::Lines<tokio::io::BufReader<tokio::process::ChildStdout>>,
    /// Kept for the `kill_on_drop` teardown: dropping the connection
    /// (and so the child) kills the server process.
    _child: tokio::process::Child,
}

impl ServerConnection {
    /// One JSON-RPC request/response round-trip: send, then read
    /// lines until the response with this id arrives (notifications
    /// and stale answers are skipped).
    async fn request(&self, method: &str, params: &Value) -> Result<Value, McpFailure> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut io = self.io.lock().await;
        let line = serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        })
        .to_string();
        io.stdin.write_all(line.as_bytes()).await.map_err(|error| {
            McpFailure::Connection(format!("write to the server failed: {error}"))
        })?;
        io.stdin.write_all(b"\n").await.map_err(|error| {
            McpFailure::Connection(format!("write to the server failed: {error}"))
        })?;
        let read = async {
            loop {
                let Some(line) = io.stdout.next_line().await.map_err(|error| {
                    McpFailure::Connection(format!("read from the server failed: {error}"))
                })?
                else {
                    return Err(McpFailure::Connection(format!(
                        "the server closed its output before answering `{method}`"
                    )));
                };
                let Ok(message) = serde_json::from_str::<Value>(line.trim()) else {
                    continue; // not JSON: skip the line, keep reading
                };
                if !response_for(&message, id) {
                    continue; // a notification or another call's answer
                }
                return match message.get("error") {
                    Some(error) => Err(McpFailure::Server(
                        error
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("unspecified")
                            .to_owned(),
                    )),
                    None => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
                };
            }
        };
        match tokio::time::timeout(PROTOCOL_TIMEOUT, read).await {
            Ok(answer) => answer,
            Err(_) => Err(McpFailure::TimedOut {
                timeout: PROTOCOL_TIMEOUT,
            }),
        }
    }

    /// One JSON-RPC notification: sent, no answer expected.
    async fn notify(&self, method: &str) -> Result<(), McpFailure> {
        let mut io = self.io.lock().await;
        let line = serde_json::json!({ "jsonrpc": "2.0", "method": method }).to_string();
        io.stdin.write_all(line.as_bytes()).await.map_err(|error| {
            McpFailure::Connection(format!("write to the server failed: {error}"))
        })?;
        io.stdin.write_all(b"\n").await.map_err(|error| {
            McpFailure::Connection(format!("write to the server failed: {error}"))
        })?;
        Ok(())
    }

    /// The full `tools/list`, following the server's cursors.
    async fn list_tools(&self) -> Result<Vec<ToolEntry>, McpFailure> {
        let mut tools = Vec::new();
        let mut cursor: Option<String> = None;
        let mut pages = 0;
        loop {
            pages += 1;
            if pages > MAX_TOOL_PAGES {
                return Err(McpFailure::Server(format!(
                    "tools/list paginated past {MAX_TOOL_PAGES} pages"
                )));
            }
            let params = match &cursor {
                Some(cursor) => serde_json::json!({ "cursor": cursor }),
                None => serde_json::json!({}),
            };
            let result = self.request("tools/list", &params).await?;
            let page = result
                .get("tools")
                .and_then(Value::as_array)
                .ok_or_else(|| {
                    McpFailure::Server("tools/list carried no tools array".to_owned())
                })?;
            for tool in page {
                let Some(name) = tool.get("name").and_then(Value::as_str) else {
                    return Err(McpFailure::Server(
                        "a listed tool carries no name".to_owned(),
                    ));
                };
                tools.push(ToolEntry {
                    name: name.to_owned(),
                    description: tool
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                    // The spec makes inputSchema a required object; a
                    // server that omits it gets the permissive empty
                    // object rather than a dropped tool.
                    input_schema: tool
                        .get("inputSchema")
                        .cloned()
                        .unwrap_or_else(|| serde_json::json!({ "type": "object" })),
                });
            }
            cursor = result
                .get("nextCursor")
                .and_then(Value::as_str)
                .map(str::to_owned);
            if cursor.is_none() {
                return Ok(tools);
            }
        }
    }

    /// The synchronous path the executor's plain threads take: block
    /// the calling thread on a `tools/call` round-trip through the
    /// configure-time runtime.
    fn call_blocking(&self, tool: &str, arguments: &Value) -> Result<Value, McpFailure> {
        self.runtime.block_on(self.request(
            "tools/call",
            &serde_json::json!({ "name": tool, "arguments": arguments }),
        ))
    }
}

/// Whether `message` is the response to request `id`: it carries that
/// id (number or string form). Notifications carry no id and stale
/// answers carry another — both skipped.
fn response_for(message: &Value, id: u64) -> bool {
    match message.get("id") {
        Some(Value::Number(number)) => number.as_u64() == Some(id),
        Some(Value::String(text)) => text.parse::<u64>() == Ok(id),
        _ => false,
    }
}

/// Spawn one server and run the protocol handshake. On any failure the
/// child (if any) is dropped — `kill_on_drop` reaps it — and the
/// caller turns the problem into a warning.
async fn start_server(
    spec: &ServerSpec,
) -> Result<(Vec<ToolEntry>, std::sync::Arc<ServerConnection>), McpFailure> {
    let mut command = tokio::process::Command::new(&spec.command);
    command
        .args(&spec.args)
        .envs(&spec.env)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        // The server's own stderr stays visible to the operator — the
        // spec reserves it for logs exactly so this is safe.
        .stderr(std::process::Stdio::inherit())
        .kill_on_drop(true);
    let mut child = command.spawn().map_err(|error| {
        McpFailure::Connection(format!("could not spawn `{}`: {error}", spec.command))
    })?;
    let stdin = child.stdin.take().ok_or_else(|| {
        McpFailure::Connection("the server spawned without a usable stdin".to_owned())
    })?;
    let stdout = child.stdout.take().ok_or_else(|| {
        McpFailure::Connection("the server spawned without a usable stdout".to_owned())
    })?;
    let connection = std::sync::Arc::new(ServerConnection {
        io: tokio::sync::Mutex::new(ConnectionIo {
            stdin,
            stdout: tokio::io::BufReader::new(stdout).lines(),
            _child: child,
        }),
        runtime: tokio::runtime::Handle::current(),
        next_id: AtomicU64::new(1),
    });
    connection
        .request(
            "initialize",
            &serde_json::json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": { "name": CLIENT_NAME, "version": env!("CARGO_PKG_VERSION") },
            }),
        )
        .await?;
    connection.notify("notifications/initialized").await?;
    let tools = connection.list_tools().await?;
    Ok((tools, connection))
}

/// One live server in the manager state: its spec, declared tools, and
/// connection.
#[derive(Debug)]
struct LiveServer {
    spec: ServerSpec,
    tools: Vec<ToolEntry>,
    connection: std::sync::Arc<ServerConnection>,
}

/// The manager's mutable state, replaced wholesale by `configure`.
#[derive(Debug, Default)]
struct ManagerState {
    servers: Vec<LiveServer>,
    warnings: Vec<String>,
}

/// The manager service (`prax/mcp-manager`): the configured servers'
/// connections and tool lists, the boot warnings for the dropped ones.
#[derive(Debug, Default)]
pub struct McpManagerService {
    state: Mutex<ManagerState>,
}

impl cordis_core::Service for McpManagerService {
    const NAME: &'static str = <prax_contract::service::McpManager as cordis_core::Service>::NAME;
}

/// Failure of a tool registration (a name conflict — practically
/// impossible for MCP names, but the registry's refusal never
/// vanishes).
#[derive(Debug, thiserror::Error)]
#[error("mcp tool registration failed: {0}")]
pub struct ToolRegistrationError(
    /// The registry's own refusal.
    pub String,
);

impl McpManagerService {
    /// An empty manager: nothing configured, nothing live.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Spawn and initialize the configured servers, replacing the
    /// previous set. A server that fails to start is dropped and
    /// recorded as a warning (see [`warnings`](Self::warnings)) — one
    /// broken server never fails the configuration, and never fails
    /// silently.
    ///
    /// # Panics
    ///
    /// Panics if the manager state lock is poisoned.
    pub async fn configure(&self, servers: Vec<ServerSpec>) {
        let mut live = Vec::new();
        let mut warnings = Vec::new();
        for spec in servers {
            match start_server(&spec).await {
                Ok((tools, connection)) => live.push(LiveServer {
                    spec,
                    tools,
                    connection,
                }),
                Err(failure) => warnings.push(format!(
                    "mcp server `{}` failed to start and is not available: {failure}",
                    spec.name
                )),
            }
        }
        let mut state = self.state.lock().expect("mcp manager state lock");
        state.servers = live;
        state.warnings = warnings;
    }

    /// The warnings for servers that failed to start: the boot prints
    /// each one so a dropped server is visible, never silent.
    ///
    /// # Panics
    ///
    /// Panics if the manager state lock is poisoned.
    #[must_use]
    pub fn warnings(&self) -> Vec<String> {
        self.state
            .lock()
            .expect("mcp manager state lock")
            .warnings
            .clone()
    }

    /// The live servers and their declared tools.
    ///
    /// # Panics
    ///
    /// Panics if the manager state lock is poisoned.
    #[must_use]
    pub fn status(&self) -> Vec<ServerEntry> {
        let state = self.state.lock().expect("mcp manager state lock");
        state
            .servers
            .iter()
            .map(|server| ServerEntry {
                name: server.spec.name.clone(),
                tools: server.tools.iter().map(|tool| tool.name.clone()).collect(),
            })
            .collect()
    }

    /// Register every live server's tools through the contract
    /// registry seam as first-class `mcp/<server>/<tool>` tools —
    /// the same snapshot and policy gate as every other tool. Called
    /// once at boot; a registry refusal (name conflict) fails the
    /// boot's tool mount.
    ///
    /// # Errors
    ///
    /// [`ToolRegistrationError`] when the registry refuses a name.
    ///
    /// # Panics
    ///
    /// Panics if the manager state lock is poisoned.
    pub fn register_tools(
        &self,
        registry: &dyn ToolRegistry,
    ) -> Result<usize, ToolRegistrationError> {
        let registered: Vec<(String, ToolEntry, std::sync::Arc<ServerConnection>)> = {
            let state = self.state.lock().expect("mcp manager state lock");
            state
                .servers
                .iter()
                .flat_map(|server| {
                    server.tools.iter().map(|tool| {
                        (
                            server.spec.name.clone(),
                            tool.clone(),
                            std::sync::Arc::clone(&server.connection),
                        )
                    })
                })
                .collect()
        };
        let mut count = 0;
        for (server, tool, connection) in registered {
            registry
                .register(std::sync::Arc::new(McpTool {
                    server,
                    entry: tool,
                    connection,
                }))
                .map_err(|error| ToolRegistrationError(error.to_string()))?;
            count += 1;
        }
        Ok(count)
    }
}

/// The `mcp/<server>/<tool>` tool implementation: definition from the
/// server's declaration, invoke = a bounded `tools/call` round-trip.
struct McpTool {
    server: String,
    entry: ToolEntry,
    connection: std::sync::Arc<ServerConnection>,
}

impl ToolImpl for McpTool {
    fn definition(&self) -> ToolDefinition {
        let description = if self.entry.description.is_empty() {
            format!(
                "MCP tool `{}` on server `{}` (the server declared no description)",
                self.entry.name, self.server
            )
        } else {
            self.entry.description.clone()
        };
        ToolDefinition::new(
            NamespacedName {
                namespace: format!("mcp/{}", self.server),
                name: self.entry.name.clone(),
            },
            description,
            self.entry.input_schema.clone(),
        )
    }

    fn invoke(&self, arguments: Value) -> ToolOutcome {
        match self.connection.call_blocking(&self.entry.name, &arguments) {
            Ok(result) if is_error_result(&result) => {
                let text = text_content(&result);
                failed(
                    Error::Internal {
                        cause: std::sync::Arc::new(std::io::Error::other(text.clone())),
                    },
                    format!(
                        "mcp server `{}` reported the call failed: {}",
                        self.server, text
                    ),
                )
            }
            Ok(result) => ToolOutcome::Succeeded {
                value: result.clone(),
                content: text_blocks(&result),
                provenance: Provenance {
                    provider: format!("mcp/{}", self.server),
                    operation: None,
                    policy: None,
                },
            },
            Err(McpFailure::TimedOut { timeout }) => failed(
                Error::Timeout { after: timeout },
                format!(
                    "mcp server `{}` did not answer `{}` within {timeout:?}",
                    self.server, self.entry.name
                ),
            ),
            Err(McpFailure::Connection(problem)) => failed(
                Error::Internal {
                    cause: std::sync::Arc::new(std::io::Error::other(problem.clone())),
                },
                format!("mcp server `{}` connection lost: {problem}", self.server),
            ),
            Err(McpFailure::Server(problem)) => failed(
                Error::Internal {
                    cause: std::sync::Arc::new(std::io::Error::other(problem.clone())),
                },
                format!("mcp server `{}` refused the call: {problem}", self.server),
            ),
        }
    }
}

/// Whether a `tools/call` result carries the protocol's `isError`
/// marker: the protocol call succeeded, the WORK failed.
fn is_error_result(result: &Value) -> bool {
    result.get("isError").and_then(Value::as_bool) == Some(true)
}

/// The text blocks of a `tools/call` result, as the model sees them.
/// Non-text blocks are marked, never silently dropped; an empty
/// content array says so.
fn text_blocks(result: &Value) -> Vec<ContentBlock> {
    let mut blocks = Vec::new();
    if let Some(content) = result.get("content").and_then(Value::as_array) {
        for entry in content {
            match entry.get("type").and_then(Value::as_str) {
                Some("text") => {
                    if let Some(text) = entry.get("text").and_then(Value::as_str) {
                        blocks.push(ContentBlock::Text {
                            text: text.to_owned(),
                        });
                    }
                }
                Some(other) => blocks.push(ContentBlock::Text {
                    text: format!("[{other} content omitted]"),
                }),
                None => {}
            }
        }
    }
    if blocks.is_empty() {
        blocks.push(ContentBlock::Text {
            text: "the server returned no content".to_owned(),
        });
    }
    blocks
}

/// The joined text of a result's text blocks, for error wording.
fn text_content(result: &Value) -> String {
    result
        .get("content")
        .and_then(Value::as_array)
        .map(|content| {
            content
                .iter()
                .filter_map(|entry| entry.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

/// An honest failure settlement: the error is bookkeeping, the text is
/// what the model reads.
fn failed(error: Error, text: String) -> ToolOutcome {
    ToolOutcome::Failed {
        error,
        content: vec![ContentBlock::Text { text }],
    }
}

/// Cordis plugin configuring the manager from the trusted profile's
/// server list and publishing it (`prax/mcp-manager`). The spawning
/// and handshakes happen in `apply`, inside the boot's fail-closed
/// transaction: by the time the boot reports readiness, every live
/// server really is live.
#[derive(Debug, Clone, Default)]
pub struct McpManagerPlugin {
    servers: Vec<ServerSpec>,
}

/// Prepared input: the manager, sealed before the connections open.
#[derive(Debug, Default)]
pub struct McpManagerInput {
    service: std::sync::Arc<McpManagerService>,
}

/// Failure while publishing the manager service.
#[derive(Debug, thiserror::Error)]
#[error("mcp-manager plugin failed: {0}")]
pub struct McpManagerPluginError(
    /// The underlying publication failure.
    pub String,
);

impl McpManagerPlugin {
    /// A plugin over the trusted profile's server list.
    #[must_use]
    pub fn new(servers: Vec<ServerSpec>) -> Self {
        Self { servers }
    }
}

impl Plugin for McpManagerPlugin {
    type Config = ();
    type Input = McpManagerInput;
    type PrepareError = std::convert::Infallible;
    type ApplyError = McpManagerPluginError;

    fn prepare(&self, (): ()) -> Result<McpManagerInput, std::convert::Infallible> {
        Ok(McpManagerInput {
            service: std::sync::Arc::new(McpManagerService::new()),
        })
    }

    async fn apply(&self, ctx: Context, input: &McpManagerInput) -> Result<(), Self::ApplyError> {
        input.service.configure(self.servers.clone()).await;
        let _publication = ctx
            .provide(std::sync::Arc::clone(&input.service))
            .map_err(|error| McpManagerPluginError(error.to_string()))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use prax_contract::tool::{Generation, Registration, ToolSnapshot};

    /// A counting registry: records every registered definition.
    struct CountingRegistry {
        definitions: Mutex<Vec<ToolDefinition>>,
    }

    impl ToolRegistry for CountingRegistry {
        fn register(&self, tool: std::sync::Arc<dyn ToolImpl>) -> Result<Registration, Error> {
            self.definitions
                .lock()
                .expect("counting registry lock")
                .push(tool.definition());
            Ok(Registration {
                name: "counted".to_owned(),
                generation: Generation(0),
            })
        }

        fn snapshot(&self) -> ToolSnapshot {
            ToolSnapshot {
                generation: Generation(0),
                version: 1,
                schemas: Vec::new(),
            }
        }

        fn resolve(
            &self,
            snapshot: &ToolSnapshot,
            _name: &str,
        ) -> Result<prax_contract::tool::ResolvedTool, Error> {
            Err(Error::StaleGeneration {
                expected: snapshot.generation,
            })
        }
    }

    #[test]
    fn zero_servers_is_a_valid_state() {
        let manager = McpManagerService::new();
        assert!(
            manager.status().is_empty(),
            "an unconfigured manager lists nothing"
        );
        assert!(
            manager.warnings().is_empty(),
            "an unconfigured manager warns nothing"
        );
        let registered = manager
            .register_tools(&CountingRegistry {
                definitions: Mutex::new(Vec::new()),
            })
            .expect("an empty manager registers nothing");
        assert_eq!(registered, 0, "no servers, no registrations");
    }

    /// A server that cannot spawn (no such binary) is dropped with a
    /// warning naming it — never a panic, never a silent absence.
    #[tokio::test]
    async fn a_server_that_cannot_start_is_dropped_with_a_warning() {
        let manager = McpManagerService::new();
        manager
            .configure(vec![ServerSpec {
                name: "ghost".to_owned(),
                command: "/no-such-binary-prax-mcp-test".to_owned(),
                args: Vec::new(),
                env: BTreeMap::new(),
            }])
            .await;
        assert!(
            manager.status().is_empty(),
            "the failed server is not live: {:?}",
            manager.status()
        );
        let warnings = manager.warnings();
        assert_eq!(warnings.len(), 1, "exactly one warning: {warnings:?}");
        let warning = warnings.first().map(String::as_str).unwrap_or_default();
        assert!(
            warning.contains("ghost") && warning.contains("not available"),
            "the warning names the server and the consequence: {warning}"
        );
        let registered = manager
            .register_tools(&CountingRegistry {
                definitions: Mutex::new(Vec::new()),
            })
            .expect("nothing to register");
        assert_eq!(registered, 0, "a dropped server registers no tools");
    }

    /// The spec's environment can carry credentials: Debug prints the
    /// keys, never the values.
    #[test]
    fn debug_never_prints_server_env_values() {
        let mut env = BTreeMap::new();
        env.insert("API_KEY".to_owned(), "super-secret-value".to_owned());
        let spec = ServerSpec {
            name: "demo".to_owned(),
            command: "demo-server".to_owned(),
            args: vec!["--fast".to_owned()],
            env,
        };
        let rendered = format!("{spec:?}");
        assert!(
            rendered.contains("API_KEY"),
            "keys are diagnosable: {rendered}"
        );
        assert!(
            !rendered.contains("super-secret-value"),
            "the secret leaked through Debug: {rendered}"
        );
    }

    /// A refused publication fails the plugin apply — and a server
    /// that fails to start does NOT: the warnings travel as data, the
    /// manager still publishes (a broken server must not fail the
    /// boot).
    #[tokio::test]
    async fn a_failing_server_warns_but_a_refused_publication_fails() {
        let plugin = McpManagerPlugin::new(vec![ServerSpec {
            name: "ghost".to_owned(),
            command: "/no-such-binary-prax-mcp-test".to_owned(),
            args: Vec::new(),
            env: BTreeMap::new(),
        }]);
        let input = plugin.prepare(()).expect("infallible prepare");
        let ctx = Context::new();
        // Squat the exact `prax/mcp-manager` slot first: the plugin's
        // own publication is then refused (DuplicatePublication), and
        // a fail-closed apply must surface that refusal instead of
        // dropping it and reporting boot success with the service
        // missing.
        let _squatting_publication = ctx
            .provide(std::sync::Arc::new(McpManagerService::new()))
            .expect("squatting publication");
        let error = plugin
            .apply(ctx.clone(), &input)
            .await
            .expect_err("a refused publication must fail the plugin apply");
        let message = error.to_string();
        assert!(
            message.contains("prax/mcp-manager") && message.contains("already has a publication"),
            "error names the refusal: {message}"
        );

        // A clean context: the configure ran (the failure is recorded
        // on the service), the plugin still published.
        let input = plugin.prepare(()).expect("infallible prepare");
        let clean = Context::new();
        plugin
            .apply(clean.clone(), &input)
            .await
            .expect("a failing SERVER never fails the apply");
        let manager = clean
            .try_service::<McpManagerService>()
            .expect("the manager published");
        assert_eq!(
            manager.warnings().len(),
            1,
            "the failed server is recorded as a warning"
        );
    }
}
