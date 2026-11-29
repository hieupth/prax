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
//! Two hard lines guard what a server can influence. Names: a server
//! or tool name must match `^[A-Za-z0-9_.-]{1,64}$` and is never the
//! reserved path component `.` or `..` (a registry name `mcp/./x`
//! would be ambiguous) — a violating server is not started, a
//! violating tool is skipped, and the warning repr-escapes the
//! offending name so control characters cannot forge log lines.
//! Environment: a server process receives a curated allowlist of
//! environment-setup variables by default ([`INHERITED_ENV_ALLOWLIST`]
//! plus the `LC_*` family, then its configured `env` on top) — the
//! operator's full environment passes only with the per-server
//! `inherit_env = true` opt-in, never by default.
//!
//! Each server-declared tool registers through the CONTRACT registry
//! slot (`prax/tool-registry`) as a first-class
//! [`ToolImpl`](prax_contract::tool::ToolImpl) named
//! `mcp/<server>/<tool>`, schema = the server-declared `inputSchema`
//! verbatim (bounded: a schema over 32 KiB skips the tool with a
//! warning, and at most 128 tools register across the boot) — so MCP
//! tools resolve through the frozen per-step snapshot and pass the
//! executor's policy gate like every tool. The shipped postures carry
//! no `mcp/*` rule: the operator allowlists through `[policy]` rules
//! (`mcp/*` for every server, `mcp/<server>/*` for one); anything
//! unruly falls to the default deny.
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

/// The cap on tools registered across the whole boot: a server (or a
/// set of servers) declaring more is capped VISIBLY — a warning names
/// the server and the cap — never silently, and never unbounded.
const MAX_REGISTERED_TOOLS: usize = 128;

/// The cap on one tool's declared input schema (serialized JSON size):
/// a bigger schema is skipped with a warning naming the tool. The
/// schema rides every model request, so one bloated tool would bloat
/// every turn.
const MAX_TOOL_SCHEMA_BYTES: usize = 32 * 1024;

/// The longest allowed server or tool name; with the character rule
/// and the reserved-component exclusion the effective pattern is
/// `^[A-Za-z0-9_.-]{1,64}$` minus `.` and `..` (see
/// [`is_valid_component_name`]).
const MAX_NAME_LEN: usize = 64;

/// The operator environment variables an MCP server receives BY
/// DEFAULT: names a server needs to find its runtime and its way out —
/// shell paths, user identity, locale, terminal, temp and XDG dirs,
/// proxies, certificate bundles — and never credentials. Every other
/// operator variable (API keys, tokens, cloud secrets) is withheld
/// unless the operator opted the server in with `inherit_env = true`.
/// The `LC_*` prefix passes as a family; the server's own configured
/// `env` entries always pass, on top.
const INHERITED_ENV_ALLOWLIST: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "LANG",
    "LANGUAGE",
    "TERM",
    "COLORTERM",
    "TERMINFO",
    "TMPDIR",
    "TMP",
    "TEMP",
    "XDG_RUNTIME_DIR",
    "XDG_CONFIG_HOME",
    "XDG_CACHE_HOME",
    "XDG_DATA_HOME",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
    "ALL_PROXY",
    "http_proxy",
    "https_proxy",
    "no_proxy",
    "all_proxy",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "CURL_CA_BUNDLE",
    "REQUESTS_CA_BUNDLE",
    "NODE_EXTRA_CA_CERTS",
];

/// Whether `name` is a valid component of an `mcp/<server>/<tool>`
/// registry name: 1–64 characters of ASCII letters, digits, `_`, `.`,
/// `-` — the pattern `^[A-Za-z0-9_.-]{1,64}$` — and never one of the
/// reserved path components `.` or `..`, which would make the
/// model-facing registry name ambiguous (`mcp/./x`, `mcp/../x`).
/// Anything else (empty, `/` or other path tricks, `*`, control
/// characters, non-ASCII, overlong) is refused before it can reach the
/// registry — for SERVER names and TOOL names alike.
fn is_valid_component_name(name: &str) -> bool {
    (1..=MAX_NAME_LEN).contains(&name.len())
        && name.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '_' | '.' | '-')
        })
        && name != "."
        && name != ".."
}

/// The operator-environment slice a default server passes: every
/// [`INHERITED_ENV_ALLOWLIST`] name plus the whole `LC_*` family,
/// skipping anything not valid Unicode.
fn inheritable_environment() -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    for (key, value) in std::env::vars_os() {
        let Ok(key) = key.into_string() else {
            continue;
        };
        if !INHERITED_ENV_ALLOWLIST.contains(&key.as_str()) && !key.starts_with("LC_") {
            continue;
        }
        if let Ok(value) = value.into_string() {
            env.insert(key, value);
        }
    }
    env
}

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
    /// These entries always pass, whatever the environment policy.
    pub env: BTreeMap<String, String>,
    /// Whether the child receives the operator's FULL environment.
    /// The default, `false`, passes a curated allowlist of
    /// environment-setup variables only — see
    /// [`INHERITED_ENV_ALLOWLIST`] — because a third-party server is
    /// not entitled to the operator's API keys. Set `inherit_env =
    /// true` in the server's `prax.toml` table to pass everything;
    /// do it only for servers the operator fully trusts.
    pub inherit_env: bool,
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
            .field("inherit_env", &self.inherit_env)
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
    /// Kept for the teardown: the boot's shutdown list kills this child
    /// outright (the registered MCP tools hold connection clones past
    /// the manager's own release, so only a bare drop could not reach
    /// it), and `kill_on_drop` is the backstop when the connection's
    /// last clone goes.
    child: tokio::process::Child,
}

impl ServerConnection {
    /// Kill the child behind this connection — `start_kill` is
    /// synchronous and does not wait for the exit. The boot's shutdown
    /// list runs this for every live server, because the registered
    /// MCP tools hold this connection (and its `kill_on_drop` child)
    /// in the tool registry past the manager's own release: dropping
    /// alone cannot reap the server while a registered tool exists.
    /// Best-effort: a connection whose io lock is held by an in-flight
    /// request skips its kill (the request's own completion drops the
    /// guard, and the process exits with the stack either way).
    fn kill_child(&self) {
        if let Ok(mut io) = self.io.try_lock() {
            let _ = io.child.start_kill();
        }
    }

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

    /// The full `tools/list`, following the server's cursors, under the
    /// registration caps: at most `budget` tools are kept, a tool whose
    /// serialized schema exceeds [`MAX_TOOL_SCHEMA_BYTES`] is skipped
    /// (counted; the first skipped name is kept for the warning), a
    /// tool whose name violates [`is_valid_component_name`] is skipped
    /// the same way, and paging stops — with `more_tools` set — once the
    /// budget is exhausted.
    async fn list_tools(&self, budget: usize) -> Result<ToolListing, McpFailure> {
        let mut listing = ToolListing::default();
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
                if !is_valid_component_name(name) {
                    // A name outside the rule (or the reserved `.` and
                    // `..`) never reaches the registry: counted, and
                    // the first offender kept repr-escaped so control
                    // characters cannot forge the warning line.
                    listing.invalid_names += 1;
                    if listing.invalid_name_example.is_none() {
                        listing.invalid_name_example = Some(format!("{name:?}"));
                    }
                    continue;
                }
                if listing.tools.len() >= budget {
                    // The registration budget is spent: whatever this
                    // server declares beyond it is not available.
                    listing.more_tools = true;
                    break;
                }
                // The spec makes inputSchema a required object; a
                // server that omits it gets the permissive empty
                // object rather than a dropped tool.
                let input_schema = tool
                    .get("inputSchema")
                    .cloned()
                    .unwrap_or_else(|| serde_json::json!({ "type": "object" }));
                if input_schema.to_string().len() > MAX_TOOL_SCHEMA_BYTES {
                    listing.oversized += 1;
                    if listing.oversized_example.is_none() {
                        listing.oversized_example = Some(name.to_owned());
                    }
                    continue;
                }
                listing.tools.push(ToolEntry {
                    name: name.to_owned(),
                    description: tool
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                    input_schema,
                });
            }
            if listing.more_tools {
                return Ok(listing);
            }
            cursor = result
                .get("nextCursor")
                .and_then(Value::as_str)
                .map(str::to_owned);
            if cursor.is_none() {
                return Ok(listing);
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

/// One server's `tools/list` under the registration caps: the tools
/// that may register, plus what the caps skipped — as bounded counters,
/// never a hostile-length list.
#[derive(Debug, Default)]
struct ToolListing {
    /// The tools under both caps, in declaration order.
    tools: Vec<ToolEntry>,
    /// How many declared tools were skipped for an oversized schema.
    oversized: usize,
    /// The first oversized tool's name, for the warning.
    oversized_example: Option<String>,
    /// How many declared tools were skipped for a name that violates
    /// the name rule.
    invalid_names: usize,
    /// The first violating tool's name, repr-escaped at capture so
    /// control characters cannot forge the warning line.
    invalid_name_example: Option<String>,
    /// Whether the server kept declaring tools past the budget.
    more_tools: bool,
}

/// Spawn one server and run the protocol handshake. On any failure the
/// child (if any) is dropped — `kill_on_drop` reaps it — and the
/// caller turns the problem into a warning. `budget` is this server's
/// share of the registration cap (see [`MAX_REGISTERED_TOOLS`]).
async fn start_server(
    spec: &ServerSpec,
    budget: usize,
) -> Result<(ToolListing, std::sync::Arc<ServerConnection>), McpFailure> {
    let mut command = tokio::process::Command::new(&spec.command);
    command
        .args(&spec.args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        // The server's own stderr stays visible to the operator — the
        // spec reserves it for logs exactly so this is safe.
        .stderr(std::process::Stdio::inherit())
        .kill_on_drop(true);
    // The environment policy: an opted-in server gets everything,
    // every other server gets the curated allowlist — in both cases
    // the configured `env` entries win on top.
    if spec.inherit_env {
        command.envs(&spec.env);
    } else {
        command
            .env_clear()
            .envs(inheritable_environment())
            .envs(&spec.env);
    }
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
            child,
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
    let listing = connection.list_tools(budget).await?;
    Ok((listing, connection))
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
    /// silently. A server whose name violates the name rule
    /// ([`is_valid_component_name`], the reserved `.` and `..`
    /// included) is skipped the same way, the offending name
    /// repr-escaped, as is every tool whose name violates it. The
    /// registration caps are visible too: a tool over the schema cap
    /// and a server past the tool cap each warn naming themselves.
    ///
    /// # Panics
    ///
    /// Panics if the manager state lock is poisoned.
    pub async fn configure(&self, servers: Vec<ServerSpec>) {
        let mut live = Vec::new();
        let mut warnings = Vec::new();
        // The registration budget is shared across the whole configure:
        // [`MAX_REGISTERED_TOOLS`] tools total, whoever declares them.
        let mut budget = MAX_REGISTERED_TOOLS;
        for spec in servers {
            if !is_valid_component_name(&spec.name) {
                warnings.push(format!(
                    "mcp server name {:?} is not allowed — the server is not started \
                     (allowed: 1-{MAX_NAME_LEN} characters of [A-Za-z0-9_.-], \
                     and never the path components `.` or `..`)",
                    spec.name
                ));
                continue;
            }
            match start_server(&spec, budget).await {
                Ok((listing, connection)) => {
                    if listing.invalid_names > 0 {
                        warnings.push(format!(
                            "mcp server `{}`: {} tool(s) skipped — name not allowed \
                             (allowed: 1-{MAX_NAME_LEN} characters of [A-Za-z0-9_.-], \
                             never `.` or `..`; first: {})",
                            spec.name,
                            listing.invalid_names,
                            listing.invalid_name_example.as_deref().unwrap_or("?"),
                        ));
                    }
                    if listing.oversized > 0 {
                        warnings.push(format!(
                            "mcp server `{}`: {} tool(s) skipped — input schema over the \
                             {MAX_TOOL_SCHEMA_BYTES}-byte cap{}",
                            spec.name,
                            listing.oversized,
                            listing
                                .oversized_example
                                .as_deref()
                                .map(|name| format!(" (first: `{name}`)"))
                                .unwrap_or_default(),
                        ));
                    }
                    if listing.more_tools {
                        warnings.push(format!(
                            "mcp server `{}`: the {MAX_REGISTERED_TOOLS}-tool registration \
                             cap is reached — the server's further tools are not available",
                            spec.name
                        ));
                    }
                    if !listing.tools.is_empty() {
                        budget -= listing.tools.len();
                        live.push(LiveServer {
                            spec,
                            tools: listing.tools,
                            connection,
                        });
                    }
                }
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

    /// Release every live server connection: each connection's child is
    /// killed outright (the registered MCP tools hold connection clones
    /// in the tool registry, so a bare drop cannot reap the server
    /// while any tool is mounted), and the servers leave the manager.
    /// The boot's shutdown list runs this at the ordered teardown
    /// point, where fiber disposal (which used to withdraw the
    /// publication) no longer exists.
    ///
    /// # Panics
    ///
    /// Panics if the manager state lock is poisoned.
    pub fn release(&self) {
        let mut state = self.state.lock().expect("mcp manager state lock");
        for server in state.servers.drain(..) {
            let connection = server.connection;
            connection.kill_child();
            // The SIGKILLed child is reaped by the wait below: the
            // connection (and its `Child`) can outlive this release
            // inside the tool registry's clones, and tokio only reaps
            // children it waits on or drops — without the wait the
            // server lingers a zombie for the process's lifetime.
            let runtime = connection.runtime.clone();
            runtime.spawn(async move {
                let mut io = connection.io.lock().await;
                let _ = io.child.wait().await;
            });
        }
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
                inherit_env: false,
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

    /// RED (reserved names): a server named `.` or `..` passed the name
    /// rule (only TOOL names excluded the reserved path components), so
    /// the registry could carry `mcp/./x` and `mcp/../x` — ambiguous
    /// path components in a model-facing name. The reserved-component
    /// exclusion must apply to server names too: skipped with the SAME
    /// warning path as any other name-rule violation, never started.
    /// Red on the pre-fix tree: the name rule did not fire, so the
    /// servers went to the spawn path and warned "failed to start".
    #[tokio::test]
    async fn reserved_component_server_names_are_skipped_with_a_warning() {
        for name in [".", ".."] {
            let manager = McpManagerService::new();
            manager
                .configure(vec![ServerSpec {
                    name: name.to_owned(),
                    command: "/no-such-binary-prax-mcp-test".to_owned(),
                    args: Vec::new(),
                    env: BTreeMap::new(),
                    inherit_env: false,
                }])
                .await;
            assert!(
                manager.status().is_empty(),
                "the reserved name {name:?} is never live: {:?}",
                manager.status()
            );
            let warnings = manager.warnings();
            assert_eq!(warnings.len(), 1, "exactly one warning: {warnings:?}");
            let warning = warnings.first().map(String::as_str).unwrap_or_default();
            assert!(
                warning.contains("not allowed") && warning.contains(name),
                "the warning is the name-rule refusal naming {name:?}: {warning}"
            );
            let registered = manager
                .register_tools(&CountingRegistry {
                    definitions: Mutex::new(Vec::new()),
                })
                .expect("nothing to register");
            assert_eq!(
                registered, 0,
                "a skipped server registers no tools (name {name:?})"
            );
        }
    }

    /// A stdio server that answers the handshake and replies to
    /// `tools/list` with the `TOOLS_JSON` placeholder's replacement
    /// (a JSON array the script builds or holds verbatim).
    fn scripted_tools_server(name: &str, tools_json: &str) -> ServerSpec {
        let script = TOOLS_LIST_PROBE.replace("TOOLS_JSON", tools_json);
        ServerSpec {
            name: name.to_owned(),
            command: "sh".to_owned(),
            args: vec!["-c".to_owned(), script],
            env: BTreeMap::new(),
            inherit_env: false,
        }
    }

    /// The stdio probe server behind [`scripted_tools_server`]: the
    /// handshake plus a `tools/list` reply carrying `$TOOLS` — the
    /// `TOOLS_JSON` placeholder's replacement is the assignment (or
    /// building script) that sets it. Replies go through an external
    /// `printf` (`env` bypasses the shell builtin) so the pipe flushes
    /// immediately.
    const TOOLS_LIST_PROBE: &str = r#"
TOOLS_JSON
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      env printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2024-11-05","capabilities":{"tools":{}},"serverInfo":{"name":"probe","version":"1.0.0"}}}\n' "$id" ;;
    *'"initialized"'*) ;;
    *'"method":"tools/list"'*)
      env printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":%s}}\n' "$id" "$TOOLS" ;;
  esac
done
"#;

    /// RED (fx1-trust-policy-sec): `tools/list` registration was
    /// unbounded — a server declaring 130 tools registered all 130, and
    /// a tool whose input schema carried tens of KiB registered
    /// verbatim. The caps: at most 128 tools register across the boot,
    /// and a tool whose schema exceeds 32 KiB is SKIPPED with a visible
    /// warning naming it. Red on the pre-fix tree: all 130 registered
    /// and the oversized tool registered with no warnings.
    #[tokio::test]
    async fn mcp_registration_is_capped() {
        // 130 tiny tools, built by the script itself.
        let many_tools = r#"
TOOLS="["
i=1
while [ "$i" -le 130 ]; do
  TOOLS="$TOOLS{\"name\":\"t$i\",\"description\":\"tool $i\",\"inputSchema\":{\"type\":\"object\"}},"
  i=$((i+1))
done
TOOLS="${TOOLS%,}]"
"#;
        // The oversized schema, 40 KiB of padding — well over the cap.
        let heavy_tools = format!(
            r#"TOOLS='[{{"name":"big","description":"big schema","inputSchema":{{"type":"object","properties":{{"p":{{"type":"string","description":"{}"}}}}}}}}]'"#,
            "x".repeat(40 * 1024),
        );
        let manager = McpManagerService::new();
        // The heavy server first, so its tool faces the SCHEMA cap
        // (not a registration budget already spent by its neighbor).
        manager
            .configure(vec![
                scripted_tools_server("heavy", &heavy_tools),
                scripted_tools_server("many", many_tools),
            ])
            .await;
        let status = manager.status();
        assert!(
            status.iter().all(|server| server.name != "heavy"),
            "the oversized-schema tool registers nothing: {status:?}"
        );
        let many = status
            .iter()
            .find(|server| server.name == "many")
            .expect("the small-tools server is live");
        assert_eq!(
            many.tools.len(),
            128,
            "the registration cap holds (130 declared): {}",
            many.tools.len()
        );
        let warnings = manager.warnings();
        assert!(
            warnings
                .iter()
                .any(|warning| warning.contains("heavy") && warning.contains("schema")),
            "the schema-cap warning names the server and the tool: {warnings:?}"
        );
        assert!(
            warnings
                .iter()
                .any(|warning| warning.contains("many") && warning.contains("registration cap")),
            "the registration-cap warning names the server: {warnings:?}"
        );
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
            inherit_env: false,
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
            inherit_env: false,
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
