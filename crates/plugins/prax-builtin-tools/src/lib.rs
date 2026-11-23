//! prax-builtin-tools — the built-in tool collection: the agent's one
//! door into files, search, and the shell.
//!
//! # What this crate is
//!
//! Five tool families under the `builtin` namespace, designed for the
//! agent rather than the human (the SWE-agent insight, arXiv 2405.15793:
//! interface design alone moved SWE-bench from ~4% to 12.5%):
//!
//! - `builtin/read` / `builtin/write` / `builtin/edit` — workspace files,
//!   confined to one root (the resolve walk refuses any symlinked
//!   component — the kernel follows symlinks), atomic writes, edits
//!   that refuse ambiguity instead of guessing — and **lint Rust after
//!   edit** so a broken change is reported with its location
//!   immediately; write and edit settle their external effect through
//!   the checkpoint ledger like `run`, declare `Exclusive`, hold a
//!   per-workspace write lock so same-path mutations serialize, and
//!   carry the same guard chain (`ask` ⇒ approval by the contract
//!   decider, absent ⇒ deny — the serve posture's human gate over
//!   persistent mutations)
//! - `builtin/view` — a windowed file view with line numbers (bounded)
//! - `builtin/run` — the ONE gated command door: permission policy →
//!   `ask` ⇒ approval by the contract decider (absent ⇒ deny) →
//!   sandbox preflight (mounted ⇒ its evidence lands in the ledger's
//!   receipt and a refusal fails the run closed; absent ⇒ the output
//!   says so) → dispatch-time revalidation → checkpoint ledger → the
//!   contract `terminal-executor` seam. The shell context is keyed by
//!   session, so `cd`/`export` persist across calls of one conversation
//! - `builtin/find` / `builtin/search` — glob and content search over
//!   the workspace (gitignore-aware, bounded, `X of Y` counts)
//!
//! Every seam is contract-owned: the terminal engine, the verdict
//! policy, the approval ledger, the effect ledger, and the sandbox
//! preflight are each resolved through their contract slot, so this
//! crate never names the plugin behind any of them — a sandbox or PTY
//! engine, a second policy, or another ledger replaces its
//! implementation without touching a line here.
//!
//! # How to check this crate
//!
//! ```text
//! cargo test -p prax-builtin-tools
//! cargo clippy -p prax-builtin-tools --all-targets -- -D warnings
//! ```

use std::path::PathBuf;
use std::sync::Arc;

use cordis_core::{Context, Plugin};
use prax_contract::approval::ApprovalLedgerSlot;
use prax_contract::error::Error;
use prax_contract::ledger::EffectLedgerSlot;
use prax_contract::llm::ContentBlock;
use prax_contract::sandbox::SandboxPreflightSlot;
use prax_contract::terminal::TerminalExecutorService;
use prax_contract::tool::{
    NamespacedName, ToolDefinition, ToolImpl, ToolOutcome, ToolRegistrySlot, VerdictPolicySlot,
};

mod effect;
mod files;
mod find;
mod run;
mod search;
mod view;

pub use files::{EditTool, FileError, ReadTool, WorkspaceRoot, WriteTool, register_all};
pub use find::FindTool;
pub use run::{Always, RunTool};
pub use search::SearchTool;
pub use view::ViewTool;

/// Failure while applying the plugin.
#[derive(Debug, thiserror::Error)]
#[error("builtin-tools plugin failed: {0}")]
pub struct BuiltinToolsPluginError(pub String);

/// Cordis plugin registering the built-in tools. Apply post-boot: it
/// publishes no service of its own (it only registers INTO the tool
/// registry), so it cannot be profile-selected — the composition root
/// applies it after `tools`, `terminal`, `permission-policy`,
/// `approval`, `checkpoint-policy`, and (when present) the gateway's
/// approval-decider bridge.
#[derive(Clone)]
pub struct BuiltinToolsPlugin {
    workspace_root: PathBuf,
}

/// Prepared input: the sealed root.
pub struct BuiltinToolsInput {
    workspace_root: PathBuf,
}

impl std::fmt::Debug for BuiltinToolsPlugin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BuiltinToolsPlugin").finish_non_exhaustive()
    }
}

impl std::fmt::Debug for BuiltinToolsInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BuiltinToolsInput").finish_non_exhaustive()
    }
}

impl BuiltinToolsPlugin {
    /// Register the built-in tools confined to `workspace_root`.
    #[must_use]
    pub fn new(workspace_root: impl Into<PathBuf>) -> Self {
        Self {
            workspace_root: workspace_root.into(),
        }
    }
}

impl Plugin for BuiltinToolsPlugin {
    type Config = ();
    type Input = BuiltinToolsInput;
    type PrepareError = std::convert::Infallible;
    type ApplyError = BuiltinToolsPluginError;

    fn prepare(&self, (): ()) -> Result<BuiltinToolsInput, std::convert::Infallible> {
        Ok(BuiltinToolsInput {
            workspace_root: self.workspace_root.clone(),
        })
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "Cordis `Plugin::apply` is async; registration is synchronous"
    )]
    async fn apply(&self, ctx: Context, input: &BuiltinToolsInput) -> Result<(), Self::ApplyError> {
        let missing = |what: &str| {
            BuiltinToolsPluginError(format!(
                "builtin-tools needs {what}; spawn its plugin first"
            ))
        };
        let registry = ctx
            .try_service::<ToolRegistrySlot>()
            .map_err(|_| missing("a tool registry"))?;
        // The registry seam is the CONTRACT trait: whatever implementation
        // the host mounted under `prax/tool-registry` receives the tools.
        let registry = Arc::clone(&registry.registry);
        let executor = ctx
            .try_service::<TerminalExecutorService>()
            .map_err(|_| missing("the terminal-executor seam (spawn `terminal` first)"))?;
        // Every guard and ledger below is a CONTRACT slot too: whatever
        // implementation the host mounted under each name receives the
        // calls — this crate never names the plugin behind a seam.
        let policy = ctx
            .try_service::<VerdictPolicySlot>()
            .map_err(|_| missing("a verdict policy (`prax/verdict-policy`)"))?;
        let approval = ctx
            .try_service::<ApprovalLedgerSlot>()
            .map_err(|_| missing("an approval ledger (`prax/approval-ledger`)"))?;
        let ledger = ctx
            .try_service::<EffectLedgerSlot>()
            .map_err(|_| missing("an effect ledger (`prax/effect-ledger`)"))?;
        // Optional on purpose: without a gateway there is nobody to ask,
        // and `ask` verdicts deny by default — the safe direction.
        let decider = ctx
            .try_service::<prax_contract::approval::ApprovalDeciderService>()
            .ok()
            .map(|service| Arc::clone(&service.decider));
        // Optional the same way: a posture without the sandbox slot
        // mounted cannot preflight — `run` states that absence in its
        // output instead of silently enforcing nothing.
        let sandbox = ctx.try_service::<SandboxPreflightSlot>().ok();

        let root = WorkspaceRoot::new(input.workspace_root.clone());
        // Write and edit guard their mutations through the SAME seams
        // run carries: in the serve posture their `ask` verdicts round
        // to the decider, and with none attached they refuse closed.
        files::register_seams(
            registry.as_ref(),
            root.clone(),
            Arc::clone(&policy.policy),
            Arc::clone(&approval.ledger),
            Arc::clone(&ledger.ledger),
            decider.clone(),
        )
        .map_err(|error| BuiltinToolsPluginError(error.to_string()))?;
        let run = RunTool::from_seams(
            Arc::clone(&executor.executor),
            Arc::clone(&policy.policy),
            Arc::clone(&approval.ledger),
            Arc::clone(&ledger.ledger),
        );
        if let Some(decider) = decider {
            run.attach_decider(decider);
        }
        if let Some(sandbox) = sandbox {
            run.attach_sandbox(Arc::clone(&sandbox.preflight));
        }
        let tools: Vec<Arc<dyn ToolImpl>> = vec![
            Arc::new(ViewTool::new(input.workspace_root.clone())),
            Arc::new(FindTool::new(root.clone())),
            Arc::new(SearchTool::new(root)),
            Arc::new(run),
        ];
        for tool in tools {
            registry
                .register(tool)
                .map_err(|error| BuiltinToolsPluginError(error.to_string()))?;
        }
        Ok(())
    }
}

/// `builtin/view`: a windowed file view.
pub(crate) fn view_definition() -> ToolDefinition {
    named_tool(
        "view",
        "View a file with line numbers (bounded; use start/end for windows)",
        &[
            ("path", "string", "Workspace-relative file path"),
            (
                "start",
                "integer",
                "First 1-based LINE number of the window (lines, not bytes)",
            ),
            (
                "end",
                "integer",
                "Last 1-based LINE number of the window, inclusive (lines)",
            ),
        ],
        &["path"],
    )
}

/// `builtin/find`: find files by glob.
pub(crate) fn find_definition() -> ToolDefinition {
    named_tool(
        "find",
        "Find files by glob (e.g. `**/*.rs`); bounded, gitignore-aware",
        &[(
            "pattern",
            "string",
            "Glob pattern relative to the workspace root (e.g. `src/**/*.rs`)",
        )],
        &["pattern"],
    )
}

/// `builtin/search`: search file contents by regex.
pub(crate) fn search_definition() -> ToolDefinition {
    named_tool(
        "search",
        "Search file contents by regex (optional `glob` file filter); \
         bounded, gitignore-aware",
        &[
            (
                "pattern",
                "string",
                "Rust regex to match against file contents",
            ),
            (
                "glob",
                "string",
                "Optional file glob filter (e.g. `*.rs`); omit to search all files",
            ),
        ],
        &["pattern"],
    )
}

/// `builtin/run`: the ONLY tool that executes shell commands.
pub(crate) fn run_definition() -> ToolDefinition {
    named_tool(
        "run",
        "Run one shell command (bash: git, cargo, npm, make, \
         pipelines, scripts) in the session's persistent context; \
         returns exit code + last output (bounded tail). This is the \
         only tool that executes commands — build, test, commit, \
         merge, and run anything here.",
        &[
            ("command", "string", "The bash command line to run"),
            (
                "timeout_ms",
                "integer",
                "Optional kill-after budget in MILLISECONDS (max 600000; \
                 default 120000)",
            ),
        ],
        &["command"],
    )
}

/// Build one `builtin/<name>` definition with EXACTLY the parameters
/// that tool reads — a tool must not advertise parameters it ignores
/// (a shared kitchen-sink schema once made search/view/find advertise
/// `command`, and models dutifully tried to run commands through
/// them, concluded the environment was broken, and gave up). Each
/// parameter carries a description with its UNITS (lines, bytes,
/// milliseconds) — a bare `{"type": "integer"}` made models guess.
fn named_tool(
    name: &str,
    description: &str,
    parameters: &[(&str, &str, &str)],
    required: &[&str],
) -> ToolDefinition {
    let properties: serde_json::Map<String, serde_json::Value> = parameters
        .iter()
        .map(|(key, kind, description)| {
            (
                (*key).to_owned(),
                serde_json::json!({ "type": kind, "description": description }),
            )
        })
        .collect();
    ToolDefinition::new(
        NamespacedName {
            namespace: "builtin".to_owned(),
            name: name.to_owned(),
        },
        description,
        serde_json::json!({
            "type": "object",
            "properties": properties,
            "required": required,
        }),
    )
}

/// A successful single-text outcome.
pub(crate) fn ok(text: String) -> ToolOutcome {
    ToolOutcome::Succeeded {
        value: serde_json::json!({ "ok": true }),
        content: vec![ContentBlock::Text { text }],
        provenance: builtin_provenance(),
    }
}

/// A walk the batch cancellation cut short. What the walk had found so
/// far is only a prefix of the answer, so it is NOT returned as if it
/// were the whole result — the call settles cancelled and says so.
pub(crate) fn cancelled(tool: &str) -> ToolOutcome {
    ToolOutcome::Failed {
        error: Error::Cancelled {
            cause: prax_contract::error::CancelCause::Requested,
        },
        content: vec![ContentBlock::Text {
            text: format!(
                "{tool} was cancelled before it finished; no partial \
                 results are reported — re-issue the call, or narrow it"
            ),
        }],
    }
}

/// An invalid-argument failure with actionable feedback.
pub(crate) fn invalid(reason: &str) -> ToolOutcome {
    ToolOutcome::Failed {
        error: Error::InvalidInput {
            detail: prax_contract::error::SafeString(reason.to_owned()),
        },
        content: vec![ContentBlock::Text {
            text: reason.to_owned(),
        }],
    }
}

pub(crate) fn builtin_provenance() -> prax_contract::tool::Provenance {
    prax_contract::tool::Provenance {
        provider: "builtin".to_owned(),
        operation: None,
        policy: None,
    }
}
