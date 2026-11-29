//! Chat backends: where turns run. Production boots the Host
//! in-process; tests script the outcomes.

use prax_contract::session::SessionId;

/// One settled tool call, as the transcript fills it in. A streamed
/// tool block carries only the call — the driver streams the call the
/// moment it is ledgered, before any result exists — so the body
/// lands with the settled report.
#[derive(Debug, Clone)]
pub struct SettledTool {
    /// The tool name the call streamed under.
    pub name: String,
    /// The bounded result body (the tool's model-visible text).
    pub body: String,
}

/// What a completed turn reports back to the UI.
#[derive(Debug, Clone)]
pub struct TurnOutcome {
    /// The final assistant text ("" when the turn ended without one).
    pub final_text: String,
    /// How many steps the turn took.
    pub steps: usize,
    /// The turn's settled tool calls (name + bounded body), in ledger
    /// order. Streamed tool blocks fill their empty bodies from this
    /// list when the turn settles.
    pub tools: Vec<SettledTool>,
    /// The settled turn's token usage, summed over its attempts
    /// (prompt + completion). `None` when the provider sent no usage.
    pub usage: Option<prax_contract::llm::TokenUsage>,
    /// The agent's task list after the turn (completed/total from the
    /// newest `todo` session event) — the status line shows it; `None`
    /// while the session never made a list.
    pub todo: Option<(usize, usize)>,
}

/// One item of the fine-grained stream
/// ([`ChatBackend::run_turn_streaming`]): a transcript block to
/// append, or a settled tool body for a call streamed earlier this
/// turn.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum StreamEvent {
    /// Append this block (a streamed tool call header, assistant text,
    /// a note).
    Block(crate::blocks::Block),
    /// A tool call's result settled MID-TURN (the driver's
    /// `TurnEvent::ToolResult`): `nth` is the call's ordinal among the
    /// turn's ledgered tool calls — the order the tool blocks stream
    /// in — and `body_tail` the bounded result text, so the UI fills
    /// the nth streamed tool block in place.
    ToolBody {
        /// The call's ordinal among the turn's tool calls.
        nth: usize,
        /// The bounded tail of the result's model-visible text.
        body_tail: String,
    },
}

/// Where turns run. The in-process backend boots the full stack like
/// the CLI (no gateway; the TUI itself is the door); the scripted
/// backend drives tests.
///
/// Every method takes `&self` so one backend instance can be shared
/// between the turn worker (`run_turn`) and the UI thread (`cancel`
/// must reach a live turn — see `cancel`).
pub trait ChatBackend: Send + Sync + 'static {
    /// Mint (or return) the conversation's session id. The id is the
    /// backend's own — a fabricated one opens nothing (hunt: the
    /// driver failed every turn with "session does not exist").
    ///
    /// # Errors
    ///
    /// Agent creation refused, human-readable.
    fn new_session(&self) -> Result<SessionId, String>;

    /// Force-mint a NEW durable conversation, ignoring any cached
    /// session (the `/session` path — the durable `/clear`). The
    /// default is the same mint as [`ChatBackend::new_session`]; a
    /// backend with a cached conversation overrides it to forget that
    /// cache first.
    ///
    /// # Errors
    ///
    /// Whatever the backend cannot fulfill — agent or session creation
    /// refused — human-readable.
    fn new_conversation(&self) -> Result<SessionId, String> {
        self.new_session()
    }

    /// Compact one session now through this backend's compactor seam,
    /// if it has one; the human-readable outcome (or refusal) lands in
    /// the transcript as a note. The default refuses honestly: only the
    /// in-process backend resolves a compactor slot.
    ///
    /// # Errors
    ///
    /// No compactor in this stack, or the compaction itself refused
    /// ([`prax_contract::session::CompactionError`]) — human-readable,
    /// never a panic.
    fn compact_session(&self, _session: &SessionId) -> Result<String, String> {
        Err("backend này không có bộ nén ngữ cảnh".to_owned())
    }

    /// The ACTIVE permission mode name — the posture this backend's
    /// live policy carries. The status line seeds from it at attach and
    /// `/mode` keeps it current. The default is the headless posture: a
    /// backend that does not manage modes (test rigs) runs ungated.
    fn mode(&self) -> String {
        "permissive".to_owned()
    }

    /// Whether this backend's workspace is trusted in this session —
    /// the gate the `/mode` path reads: an untrusted workspace is not
    /// OFFERED a switch at all (the command shows one honest note
    /// until `/trust`). The default is trusted: backends without a
    /// workspace-trust concept (test rigs, the scripted binary) run
    /// the full cycle, and the boot's own `ModeComposition` stays the
    /// real enforcement behind the seam.
    fn is_trusted(&self) -> bool {
        true
    }

    /// Switch the permission posture to `mode` (the `/mode` path); the
    /// human-readable confirmation lands in the transcript as a note.
    /// The default refuses honestly: only a backend over a live policy
    /// can switch.
    ///
    /// # Errors
    ///
    /// No live policy behind this backend, or `mode` is not a known
    /// mode name — human-readable, and nothing changed.
    fn set_mode(&self, _mode: &str) -> Result<String, String> {
        Err("backend này không có công tắc chế độ".to_owned())
    }

    /// Trust this workspace (the `/trust` path): persist the trust
    /// record in the operator-level store (outside the workspace, so
    /// the tree under gate cannot vouch for itself) and lift the live
    /// policy through the boot's composition to the trust posture —
    /// `default` behind a gateway, the trusted-local posture in a
    /// gateway-less boot (the operator's explicit `/trust` IS the
    /// approval; an ask posture with no asker would refuse everything
    /// closed). The record write comes FIRST: a failed write refuses
    /// and the session stays restricted. The human-readable
    /// confirmation lands in the transcript as a note. The default
    /// refuses honestly: only a backend over a booted stack with a
    /// workspace root can trust one.
    ///
    /// # Errors
    ///
    /// No workspace root in this stack, the trust-store write refused
    /// (read-only config home), or no live policy/composition to lift
    /// — human-readable, and nothing changed.
    fn trust_workspace(&self) -> Result<String, String> {
        Err("backend này không có workspace để tin cậy".to_owned())
    }

    /// Undo the session's MOST RECENT rewritable file mutation through
    /// the `builtin/rewind` tool — the SAME executor invoke path the
    /// model's calls take (list, pick the latest operation, restore).
    /// One command, no interactive picker (the `/rewind` path); the
    /// human-readable outcome lands in the transcript as a note.
    ///
    /// # Errors
    ///
    /// No tool executor in this stack, no minted conversation, nothing
    /// rewritable, or the tool refused — human-readable, and nothing
    /// changed.
    fn rewind_latest(&self, _session: &SessionId) -> Result<String, String> {
        Err("backend này không có công cụ hoàn tác".to_owned())
    }

    /// Run one user message to settlement, streaming interim facts into
    /// the transcript through `sink`. `Send` because the sink rides the
    /// driver's (spawnable) turn future.
    ///
    /// # Errors
    ///
    /// Whatever the backend cannot fulfill — model failure, boot
    /// problems — as a human-readable string.
    fn run_turn(
        &self,
        session: &SessionId,
        text: &str,
        sink: &mut (dyn FnMut(crate::blocks::Block) + Send),
    ) -> Result<TurnOutcome, String>;

    /// Run one user message to settlement, streaming tool calls,
    /// assistant text AND settled tool bodies into `sink` AS THEY LAND
    /// (mid-turn), not just at settlement. The default delegates to
    /// [`ChatBackend::run_turn`] with a blocks-only view — backends
    /// that only implement `run_turn` keep their exact behavior;
    /// backends with a finer-grained stream (the in-process driver,
    /// via `run_turn_with_sink`) override this.
    ///
    /// # Errors
    ///
    /// Same as [`ChatBackend::run_turn`].
    fn run_turn_streaming(
        &self,
        session: &SessionId,
        text: &str,
        sink: &mut (dyn FnMut(StreamEvent) + Send),
    ) -> Result<TurnOutcome, String> {
        let mut forward = |block| sink(StreamEvent::Block(block));
        self.run_turn(session, text, &mut forward)
    }

    /// Ask this backend to cancel the running turn (best effort).
    /// Callable from any thread while `run_turn` is in flight; the
    /// target is the agent this backend created — not a derived or
    /// zero id (hunt: cancelling `AgentId(nil)` cancelled nothing).
    fn cancel(&self);

    /// A short label for the status line (the model name).
    fn label(&self) -> String;
}

/// The agent/session pair minted by `new_session`.
#[derive(Debug, Clone)]
struct Conversation {
    agent: prax_contract::session::AgentId,
    session: SessionId,
}

/// The TUI boot's label while the workspace is not yet trusted: what
/// the status line's mode slot shows until `/trust` (or `PRAX_TRUST=1`
/// at boot) lifts the restricted posture. The renderer reads it to give
/// the restricted posture its prominent treatment.
pub(crate) const UNTRUSTED_MODE_LABEL: &str = "chưa tin cậy";

/// The label the status line shows when the boot's route table has no
/// resolvable name — the provider's own honest word for it. The label
/// never carries a hardcoded model name (fx4-tui-fixes: the old
/// literal could disagree with the boot's actual route).
pub(crate) const UNROUTED_LABEL: &str = "unrouted";

/// The in-process backend: boots the stack (headless posture — no
/// gateway; the operator's `prax.toml` from the workspace root applies
/// under the boot's trust contract, defaulting to the permissive
/// posture) and drives turns through the driver.
///
/// The `host` field is only held, never read, outside the test build
/// (holding the Host keeps the booted stack alive; dropped = torn down
/// is NOT true — the tests shut it down explicitly) — hence the
/// test-gated expectation below.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "holding the Host keeps the booted stack alive; the tests shut it down \
                  explicitly, production never reads it"
    )
)]
pub struct LocalBackend {
    ctx: cordis_core::Context,
    /// The workspace root this backend booted over — where `/trust`
    /// writes the marker. Empty only in the bare test assembly (no
    /// bootable workspace, so trusting refuses).
    workspace: std::path::PathBuf,
    /// The conversation minted by `new_session` (None until then).
    /// Mutex: `cancel` reads it from the UI thread while the worker
    /// thread may be minting — shared `&self`, interior mutability.
    conversation: std::sync::Mutex<Option<Conversation>>,
    driver: std::sync::Arc<prax_contract::turn::TurnDriverSlot>,
    agents: std::sync::Arc<dyn prax_contract::session::AgentRegistry>,
    /// The session store behind the conversation — the seam the
    /// settled tool bodies read back through (`SessionStore::open`).
    sessions: std::sync::Arc<dyn prax_contract::session::SessionStore>,
    /// The ACTIVE permission mode name (the boot posture, then
    /// whatever `/mode` last switched to). Mutex: the UI thread reads
    /// it while turns run — shared `&self`, interior mutability.
    mode_name: std::sync::Mutex<String>,
    /// The operator-level trust store this boot reads and `/trust`
    /// records into — `${XDG_CONFIG_HOME:-$HOME/.config}/prax/
    /// trusted.toml` in production; a test store in the rigs. The
    /// boot's `ModeComposition` is the single source of the trust FACT
    /// (`is_trusted` reads it there), and this is where the fact
    /// persists for the NEXT boot.
    trust_store: std::path::PathBuf,
    /// The booted host, when this backend booted one. Test assemblies
    /// that wire the services directly carry `None` — the services are
    /// `Arc`-held and need no host fibers to stay alive.
    host: Option<prax_core::host::Host>,
    label: String,
}

/// The status-line model label: the boot's RESOLVED route name, read
/// from the same `ModelClientService` slot the agent loop drives — the
/// label can no longer disagree with what requests actually name
/// (fx4-tui-fixes: it was seeded from `PRAX_LLM_MODEL` or a literal
/// `glm` regardless of the route). A stack without the slot (a rig)
/// labels itself [`UNROUTED_LABEL`] honestly.
fn route_label(ctx: &cordis_core::Context) -> String {
    ctx.try_service::<prax_contract::llm::ModelClientService>()
        .map_or_else(
            |_| UNROUTED_LABEL.to_owned(),
            |slot| slot.route.provider.clone(),
        )
}

impl LocalBackend {
    /// Boot the stack for `workspace`; the shell opens there, logs go
    /// under `data_dir`. Trust is read from the operator-level store
    /// (`${XDG_CONFIG_HOME:-$HOME/.config}/prax/trusted.toml`).
    ///
    /// # Errors
    ///
    /// Any boot failure, human-readable.
    pub async fn boot(
        workspace: std::path::PathBuf,
        data_dir: std::path::PathBuf,
    ) -> Result<Self, String> {
        Self::boot_inner(workspace, data_dir, None, prax::trust_store_path(None)).await
    }

    /// The boot behind both entries: production resolves the real
    /// provider, the test rig scripts the model through the real stack
    /// (the boot.rs red-team rig's shape) so the driver, the session
    /// store, and the jsonl sink behave exactly as in production. The
    /// trust store is a parameter so the rigs read and write an
    /// isolated operator store, never the process owner's real one.
    ///
    /// # Errors
    ///
    /// Any boot failure, human-readable.
    async fn boot_inner(
        workspace: std::path::PathBuf,
        data_dir: std::path::PathBuf,
        model: Option<std::sync::Arc<dyn prax_contract::llm::ModelClient>>,
        trust_store: std::path::PathBuf,
    ) -> Result<Self, String> {
        let config = prax::StackConfig {
            gateway: false,
            permissive: true,
            workspace: workspace.clone(),
            data_dir,
            port: 0,
            token: None,
        };
        // The trust read decides the boot posture: a launch directory
        // absent from the operator-level store boots RESTRICTED (the
        // shell stays read-only until `/trust`), and the tracked mode
        // label says so. The trust key is the directory booted over —
        // the same root the config is loaded from, never a value read
        // out of that file.
        let trusted = prax::trusted_from(
            &trust_store,
            &workspace,
            std::env::var("PRAX_TRUST").ok().as_deref(),
        );
        // The operator's `prax.toml`, read from THIS workspace root
        // through the same loader the CLI uses (round 5: the TUI boot
        // used to build its own PolicyConfig and silently ignore the
        // file). Under the SAME trust contract: a trusted workspace's
        // file-derived knobs — policy rules, mode, command prefixes,
        // hooks, sandbox mode, MCP servers — reach the boot; an
        // untrusted one has them withheld by the boot builder (the
        // CLI's withholding logic, reused — not duplicated). The TUI
        // keeps its own workspace/data-dir choice: it boots the
        // directory it launched in, so `PRAX_WORKSPACE` /
        // `[workspace].root` stay CLI-only and `FileConfig.workspace`
        // is not consulted here.
        // A security-posture typo (an unknown mode, an invalid rule
        // row) refuses the boot — fail closed, the same load the CLI
        // runs.
        let file = prax::load_config_at(&workspace)?;
        let initial_mode = file.mode.clone().unwrap_or_else(|| "permissive".to_owned());
        let builder = prax::BootStackBuilder::new(config)
            .with_policy_config(prax::PolicyConfig {
                initial_mode: file.mode,
                file_rules: file.policy_rules,
                command_prefixes: file.command_prefixes,
                trusted,
            })
            .with_mcp_servers(file.mcp_servers)
            .with_hooks(file.hooks)
            .with_sandbox_config(prax::SandboxConfig {
                mode: file.sandbox_mode,
                share_net: file.sandbox_share_net,
                ..prax::SandboxConfig::default()
            });
        let stack = match model {
            Some(model) => builder.model_client(model).build().await?,
            None => builder.build().await?,
        };
        let driver = stack
            .ctx
            .try_service::<prax_contract::turn::TurnDriverSlot>()
            .map_err(|error| format!("driver unavailable: {error}"))?;
        let agents = stack
            .ctx
            .try_service::<prax_contract::session::AgentRegistrySlot>()
            .map_err(|error| format!("agent registry unavailable: {error}"))?;
        let sessions = stack
            .ctx
            .try_service::<prax_contract::session::SessionStoreSlot>()
            .map_err(|error| format!("session store unavailable: {error}"))?;
        let label = route_label(&stack.ctx);
        Ok(Self {
            conversation: std::sync::Mutex::new(None),
            ctx: stack.ctx,
            workspace,
            driver,
            agents: std::sync::Arc::clone(&agents.registry),
            sessions: std::sync::Arc::clone(&sessions.store),
            // The TUI boot is the headless posture — the operator's
            // configured mode when the trusted file names one, else
            // `permissive` — unless the workspace is untrusted, in
            // which case the boot's policy is RESTRICTED and the
            // tracked name says so until `/trust` swaps to `default`.
            // `/mode` keeps the name current after every switch.
            mode_name: std::sync::Mutex::new(if trusted {
                initial_mode
            } else {
                UNTRUSTED_MODE_LABEL.to_owned()
            }),
            trust_store,
            host: Some(stack.host),
            label,
        })
    }

    /// Test teardown: shut the booted host down in reverse spawn order.
    /// Dropping a `Host` does not tear its fibers down (the boot
    /// transaction's own note), so a second boot over the same data dir
    /// would find the jsonl write leases still held unless the first
    /// stack shut down explicitly.
    ///
    /// # Panics
    ///
    /// Panics if the teardown itself fails — the test cannot continue
    /// honestly on a half-torn-down stack.
    #[cfg(test)]
    pub async fn shutdown_test_stack(&mut self) {
        if let Some(host) = self.host.take() {
            host.shutdown()
                .await
                .expect("the test stack tears down cleanly");
        }
    }

    /// The live context (for tests resolving services).
    #[must_use]
    pub fn context(&self) -> &cordis_core::Context {
        &self.ctx
    }

    /// Test assembly: a backend over directly-wired services (a
    /// scripted model), with no booted host behind it.
    #[cfg(test)]
    fn for_test(
        driver: std::sync::Arc<prax_contract::turn::TurnDriverSlot>,
        agents: std::sync::Arc<dyn prax_contract::session::AgentRegistry>,
        sessions: std::sync::Arc<dyn prax_contract::session::SessionStore>,
    ) -> Self {
        Self {
            conversation: std::sync::Mutex::new(None),
            ctx: cordis_core::Context::new(),
            workspace: std::path::PathBuf::new(),
            driver,
            agents,
            sessions,
            // The test assembly boots no policy of its own; the mode
            // rigs seat a permissive-shaped `LivePolicy` to match.
            mode_name: std::sync::Mutex::new("permissive".to_owned()),
            trust_store: std::path::PathBuf::new(),
            host: None,
            label: "scripted".to_owned(),
        }
    }

    /// The minted conversation, if any.
    fn conversation(&self) -> Result<Option<Conversation>, String> {
        self.conversation
            .lock()
            .map(|guard| guard.clone())
            .map_err(|_| "conversation lock poisoned".to_owned())
    }

    /// Reopen a durable session as this backend's conversation: the id
    /// resolves through the session store, an OPEN turn (a crash
    /// mid-turn) self-heals through [`prax_contract::turn::TurnDriver::resume`]
    /// first (the gateway's pattern — the user lands on a clean state,
    /// and the repair events then replay like any other), and the
    /// persisted events replay as transcript blocks. A CLOSED session
    /// simply appends its next turn through the normal run path.
    ///
    /// The reopened id is the conversation: the next
    /// [`ChatBackend::new_session`] returns it instead of minting.
    ///
    /// # Errors
    ///
    /// The store cannot open the id, the self-heal resume fails, or the
    /// conversation lock is poisoned — human-readable.
    pub async fn reopen(&self, session: &SessionId) -> Result<ReplayedConversation, String> {
        let handle = self
            .sessions
            .open(session)
            .map_err(|error| format!("cannot open session {}: {error:?}", session.0))?;
        // The conversation agent is fresh: the agent registry is
        // in-memory and cannot recover the original id, and the driver
        // needs it only as a stable key (cancellation keys on it) — the
        // SESSION id is the durable identity this path restores.
        let agent = prax_contract::session::AgentId(uuid::Uuid::new_v4());
        if open_turn(&handle).is_some() {
            self.driver
                .driver
                .resume(agent.clone(), session)
                .await
                .map_err(|error| format!("resume failed: {error:?}"))?;
        }
        *self
            .conversation
            .lock()
            .map_err(|_| "conversation lock poisoned".to_owned())? = Some(Conversation {
            agent,
            session: session.clone(),
        });
        let events = handle.events(None);
        let turns = u64::try_from(
            events
                .iter()
                .filter(|event| {
                    matches!(
                        event.data,
                        prax_contract::session::SessionEventData::TurnStart { .. }
                    )
                })
                .count(),
        )
        .unwrap_or(u64::MAX);
        let todo = todo_state(self.sessions.as_ref(), session);
        Ok(ReplayedConversation {
            blocks: replay_blocks(&events),
            turns,
            todo,
        })
    }
}

/// A reopened conversation's replay: the persisted transcript as
/// blocks, plus how many turns the log already holds.
#[derive(Debug, Clone)]
pub struct ReplayedConversation {
    /// The persisted conversation, replayed as transcript blocks.
    pub blocks: Vec<crate::blocks::Block>,
    /// The number of turns the log holds — the ordinal the next
    /// settled turn continues from.
    pub turns: u64,
    /// The session's task list (completed/total) as the log's newest
    /// `todo` event holds it; `None` when the session never made one.
    pub todo: Option<(usize, usize)>,
}

impl std::fmt::Debug for LocalBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalBackend")
            .field("label", &self.label)
            .finish_non_exhaustive()
    }
}

impl ChatBackend for LocalBackend {
    fn new_session(&self) -> Result<SessionId, String> {
        if let Some(existing) = self.conversation()? {
            return Ok(existing.session);
        }
        let agent = self
            .agents
            .create(
                prax_contract::auth::PrincipalId("operator".to_owned()),
                prax_contract::session::now_millis(),
            )
            .map_err(|error| format!("agent creation failed: {error:?}"))?;
        let minted = Conversation {
            agent: agent.id.clone(),
            session: agent.session,
        };
        *self
            .conversation
            .lock()
            .map_err(|_| "conversation lock poisoned".to_owned())? = Some(minted.clone());
        Ok(minted.session)
    }

    fn new_conversation(&self) -> Result<SessionId, String> {
        // Forget the cached conversation FIRST: the mint below must be a
        // genuinely new durable session, not the cached id returned.
        *self
            .conversation
            .lock()
            .map_err(|_| "conversation lock poisoned".to_owned())? = None;
        self.new_session()
    }

    fn compact_session(&self, session: &SessionId) -> Result<String, String> {
        // The way this backend resolves every other contract slot:
        // `try_service` on the booted context — a stack without the
        // compaction plugin refuses honestly instead of panicking.
        let slot = self
            .ctx
            .try_service::<prax_contract::session::CompactorSlot>()
            .map_err(|error| format!("no compactor in this stack: {error}"))?;
        let handle = self
            .sessions
            .open(session)
            .map_err(|error| format!("cannot open session {}: {error:?}", session.0))?;
        let compactor = std::sync::Arc::clone(&slot.compactor);
        // Same runtime bridge as `run_turn`: the compactor is async
        // (the summarizer seam), the caller is the UI thread. The
        // whole bridge reports human-readable strings; the compaction
        // refusal renders through its Display.
        tokio::task::block_in_place(|| {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|error| error.to_string())?;
            runtime
                .block_on(async { compactor.compact(&handle).await })
                .map(|compaction| {
                    format!(
                        "đã nén ngữ cảnh ({}) — tin nhắn cũ nằm trong tóm tắt, log không bị xoá",
                        compaction.0
                    )
                })
                .map_err(|error| error.to_string())
        })
    }

    fn mode(&self) -> String {
        self.mode_name
            .lock()
            .expect("mode-name lock poisoned")
            .clone()
    }

    fn is_trusted(&self) -> bool {
        // The composition is the SINGLE source of the trust fact (the
        // `/mode` path and the enforcement behind `set_mode` read the
        // same cell, so the two cannot diverge — that divergence was
        // what made a failed trust write visible as a lifted session
        // under an "untrusted" label). A rig without a composition
        // runs the full cycle: the trait default.
        self.ctx
            .try_service::<prax::ModeComposition>()
            .map_or(true, |composition| composition.is_trusted())
    }

    fn set_mode(&self, mode: &str) -> Result<String, String> {
        // The host-side switch: resolve the live policy the boot
        // published, map the name to its posture, swap. `switch_mode`
        // refuses unknown names and stacks without a live policy
        // without touching the current posture.
        prax::switch_mode(&self.ctx, mode)?;
        mode.clone_into(&mut self.mode_name.lock().expect("mode-name lock poisoned"));
        Ok(format!("đã chuyển chế độ quyền: {mode}"))
    }

    fn trust_workspace(&self) -> Result<String, String> {
        // The composed lift: the trust record is persisted FIRST (the
        // fail-closed order — a failed write leaves the session fully
        // restricted), then the boot's mode composition swaps the live
        // policy to the trust posture (default behind a gateway,
        // trusted-local permissive in this gateway-less boot). The
        // composition is the one source of the fact, so `is_trusted`
        // follows the lift with no second flag to flip.
        let posture = prax::trust_session(&self.ctx, &self.trust_store, &self.workspace)?;
        posture.clone_into(&mut self.mode_name.lock().expect("mode-name lock poisoned"));
        Ok(format!(
            "đã tin cậy workspace này — chế độ quyền: {posture} \
             (MCP server và hook bị giữ lại trong prax.toml sẽ có hiệu \
             lực từ lần khởi động kế tiếp)"
        ))
    }

    fn rewind_latest(&self, session: &SessionId) -> Result<String, String> {
        use prax_contract::session::{StepId, TurnId, now_millis};
        use prax_contract::tool::{NamespacedName, ToolBatch, ToolCall, ToolCallId, ToolOutcome};
        // The executor and registry this stack boots — the same seams a
        // model-driven call flows through, gate included.
        let executor_slot = self
            .ctx
            .try_service::<prax_contract::tool::ToolExecutorSlot>()
            .map_err(|error| format!("no tool executor in this stack: {error}"))?;
        let executor = std::sync::Arc::clone(&executor_slot.executor);
        let registry_slot = self
            .ctx
            .try_service::<prax_contract::tool::ToolRegistrySlot>()
            .map_err(|error| format!("no tool registry in this stack: {error}"))?;
        let registry = std::sync::Arc::clone(&registry_slot.registry);
        let agent = self
            .conversation()?
            .map(|c| c.agent)
            .ok_or_else(|| "no conversation: the backend has no minted session".to_owned())?;
        let snapshot = registry.snapshot();
        // One rewind call, through the model's exact invoke path —
        // resolve, gate, dispatch, settle. Step (0, 0) is the slash's
        // own: the executor does not ledger results, so nothing fake
        // reaches the log.
        let call = |operation: Option<String>| ToolCall {
            call_id: ToolCallId("rewind-slash".to_owned()),
            name: NamespacedName {
                namespace: "builtin".to_owned(),
                name: "rewind".to_owned(),
            },
            arguments: match operation {
                Some(operation) => serde_json::json!({ "operation": operation }),
                None => serde_json::json!({}),
            },
        };
        let run = |calls: Vec<ToolCall>| -> Result<ToolOutcome, String> {
            let batch = ToolBatch {
                agent: agent.clone(),
                session: session.clone(),
                step: (TurnId(0), StepId(0)),
                snapshot: snapshot.clone(),
                calls,
                cancellation: prax_contract::tool::CancellationToken::new(),
            };
            executor
                .execute(&batch, now_millis())
                .into_iter()
                .next()
                .map(|settled| settled.outcome)
                .ok_or_else(|| "the executor returned no settlement".to_owned())
        };
        let body = |outcome: &ToolOutcome| match outcome {
            ToolOutcome::Succeeded { content, .. } | ToolOutcome::Failed { content, .. } => content
                .iter()
                .filter_map(|block| match block {
                    prax_contract::llm::ContentBlock::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n"),
            _ => String::new(),
        };
        // 1. List: the tool names its rewritable operations, most
        //    recent first, and mirrors them in the structured value.
        let listed = run(vec![call(None)])?;
        if !matches!(listed, ToolOutcome::Succeeded { .. }) {
            return Err(format!("rewind refused: {}", body(&listed)));
        }
        let ToolOutcome::Succeeded { value, .. } = &listed else {
            return Err("rewind listing was not a success".to_owned());
        };
        let latest = value
            .get("entries")
            .and_then(|entries| entries.get(0))
            .and_then(|entry| entry.get("operation"))
            .and_then(|operation| operation.as_str().map(str::to_owned));
        let Some(latest) = latest else {
            return Err("không có gì để hoàn tác: phiên chưa sửa file nào".to_owned());
        };
        // 2. Restore the latest operation (one command, no picker).
        let restored = run(vec![call(Some(latest))])?;
        let text = body(&restored);
        match restored {
            ToolOutcome::Succeeded { .. } => Ok(text),
            ToolOutcome::Failed { .. } => Err(format!("rewind lỗi: {text}")),
            other => Err(format!("rewind settled unsettled: {other:?}")),
        }
    }

    fn run_turn(
        &self,
        session: &SessionId,
        text: &str,
        sink: &mut (dyn FnMut(crate::blocks::Block) + Send),
    ) -> Result<TurnOutcome, String> {
        // The turn runs under the agent this backend created — the
        // registry's agent id is its own uuid, NOT the session id, and
        // cancellation is keyed on it.
        let Some(conversation) = self.conversation()? else {
            return Err("no conversation: the backend has no minted session".to_owned());
        };
        // The durable loop's driver is async; ride a throwaway runtime
        // under block_in_place — the turn worker is a plain thread, and
        // blocking outside any runtime is a passthrough there.
        let driver = std::sync::Arc::clone(&self.driver.driver);
        let sessions = std::sync::Arc::clone(&self.sessions);
        let agent = conversation.agent;
        tokio::task::block_in_place(|| {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|error| error.to_string())?;
            runtime
                .block_on(async move {
                    let report = driver
                        .run_turn(agent, session, text)
                        .await
                        .map_err(|error| format!("turn failed: {error:?}"))?;
                    let todo = todo_state(sessions.as_ref(), session);
                    Ok(TurnOutcome {
                        final_text: report.final_text,
                        steps: report.steps,
                        tools: Vec::new(),
                        usage: report.usage,
                        todo,
                    })
                })
                .inspect(|_| {
                    sink(crate::blocks::Block::Note("turn settled".to_owned()));
                })
        })
    }

    fn cancel(&self) {
        // cancel_turn keys on the agent id this backend created.
        if let Ok(Some(conversation)) = self.conversation.lock().map(|guard| guard.clone()) {
            let _ = self.driver.driver.cancel_turn(&conversation.agent);
        }
    }

    fn label(&self) -> String {
        self.label.clone()
    }

    fn run_turn_streaming(
        &self,
        session: &SessionId,
        text: &str,
        sink: &mut (dyn FnMut(StreamEvent) + Send),
    ) -> Result<TurnOutcome, String> {
        let Some(conversation) = self.conversation()? else {
            return Err("no conversation: the backend has no minted session".to_owned());
        };
        let driver = std::sync::Arc::clone(&self.driver.driver);
        let sessions = std::sync::Arc::clone(&self.sessions);
        let session = session.clone();
        let agent = conversation.agent;
        // Same runtime bridge as `run_turn`: the driver is async, the
        // turn worker is a plain thread (`block_in_place` is a
        // passthrough there) and a fresh single-threaded runtime
        // drives the turn while every driver event forwards into the
        // caller's sink as it lands.
        tokio::task::block_in_place(|| {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|error| error.to_string())?;
            runtime.block_on(async move {
                let report = driver
                    .run_turn_with_sink(agent, &session, text, &mut |event| {
                        forward_turn_event(sessions.as_ref(), &session, event, sink);
                    })
                    .await
                    .map_err(|error| format!("turn failed: {error:?}"))?;
                let tools = settled_tools(sessions.as_ref(), &session, report.turn);
                let todo = todo_state(sessions.as_ref(), &session);
                Ok(TurnOutcome {
                    final_text: report.final_text,
                    steps: report.steps,
                    tools,
                    usage: report.usage,
                    todo,
                })
            })
        })
    }
}

/// Longest transcript body a settled tool carries — the renderer shows
/// 20 lines when a block expands, so anything past this is cut with a
/// marker.
const MAX_TOOL_BODY_CHARS: usize = 2_000;

/// The session's task list (completed, total) from the NEWEST `todo`
/// session event — the whole-list replacement the `builtin/todo` tool
/// writes. `None` while the session never made a list; a log that
/// cannot open reports no list rather than failing a settled turn.
fn todo_state(
    sessions: &dyn prax_contract::session::SessionStore,
    session: &SessionId,
) -> Option<(usize, usize)> {
    use prax_contract::session::SessionEventData as Event;
    let handle = sessions.open(session).ok()?;
    handle
        .events(None)
        .into_iter()
        .filter_map(|event| match event.data {
            Event::Todo(list) => Some(list.items),
            _ => None,
        })
        .next_back()
        .map(|items| {
            let total = items.len();
            let done = items
                .iter()
                .filter(|item| item.status == prax_contract::session::TodoStatus::Completed)
                .count();
            (done, total)
        })
}

/// The turn's settled tool calls, read back from the session log
/// (name + bounded body, in ledger order). The driver streams a tool
/// call the moment it is ledgered — before any result exists — so the
/// streamed transcript block carries an empty body until this fills
/// it on the settled report. A call without a result (cancelled
/// before executing) is skipped; a session that cannot be opened
/// yields an empty list (the turn already settled successfully).
fn settled_tools(
    sessions: &dyn prax_contract::session::SessionStore,
    session: &prax_contract::session::SessionId,
    turn: prax_contract::session::TurnId,
) -> Vec<SettledTool> {
    use prax_contract::session::SessionEventData as Event;
    let Ok(handle) = sessions.open(session) else {
        return Vec::new();
    };
    let mut names: Vec<(prax_contract::tool::ToolCallId, String)> = Vec::new();
    let mut bodies: Vec<(prax_contract::tool::ToolCallId, String)> = Vec::new();
    for event in handle.events(None) {
        match event.data {
            Event::ToolCall {
                turn: at,
                call,
                name,
                ..
            } if at == turn => {
                names.push((call, name));
            }
            Event::ToolResult {
                turn: at,
                call,
                outcome,
                ..
            } if at == turn => {
                bodies.push((call, tool_body(outcome)));
            }
            _ => {}
        }
    }
    names
        .into_iter()
        .filter_map(|(call, name)| {
            bodies
                .iter()
                .find(|(settled, _)| *settled == call)
                .map(|(_, body)| SettledTool {
                    name,
                    body: body.clone(),
                })
        })
        .collect()
}

/// The transcript body for a settled tool outcome: the model-visible
/// text (its Text blocks joined), with an honest line for outcomes
/// that carry none. Bounded by [`MAX_TOOL_BODY_CHARS`].
fn tool_body(outcome: prax_contract::tool::ToolOutcome) -> String {
    let text = match outcome {
        prax_contract::tool::ToolOutcome::Succeeded { content, .. }
        | prax_contract::tool::ToolOutcome::Failed { content, .. } => content_text(&content),
        prax_contract::tool::ToolOutcome::NotStarted => {
            "(tool không chạy: bị chặn trước khi điều phối)".to_owned()
        }
        prax_contract::tool::ToolOutcome::UnknownEffect { .. } => {
            "(hiệu ứng chưa xác nhận)".to_owned()
        }
        _ => String::new(),
    };
    let text = if text.is_empty() {
        "(không có nội dung)".to_owned()
    } else {
        text
    };
    // Sanitize BEFORE the bound cut (the same gate every block passes
    // at insertion): a sequence straddling the cut can never leave half
    // of itself behind.
    let text = crate::sanitize::sanitize_terminal_text(&text);
    if text.chars().count() <= MAX_TOOL_BODY_CHARS {
        return text;
    }
    let cut: String = text.chars().take(MAX_TOOL_BODY_CHARS).collect();
    format!("{cut}\n… (cắt bớt)")
}

/// The Text blocks of a content list, joined by newlines.
fn content_text(content: &[prax_contract::llm::ContentBlock]) -> String {
    content
        .iter()
        .filter_map(|block| match block {
            prax_contract::llm::ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The session's open turn: the last `TurnStart` no `TurnEnd` closed —
/// the same bracket question the driver asks before admitting a turn.
/// `None` means every ledgered turn settled.
fn open_turn(
    handle: &prax_contract::session::SessionHandle,
) -> Option<prax_contract::session::TurnId> {
    use prax_contract::session::SessionEventData as Event;
    let mut open = None;
    for event in handle.events(None) {
        match event.data {
            Event::TurnStart { turn } => open = Some(turn),
            Event::TurnEnd { .. } => open = None,
            _ => {}
        }
    }
    open
}

/// The persisted events as transcript blocks: user and assistant
/// messages, tool calls with their settled bodies filled in, system
/// messages as notes. Structural events (turn/step brackets, compaction
/// markers, ledger records) render nothing — the transcript is the
/// conversation, not the bookkeeping.
fn replay_blocks(events: &[prax_contract::session::SessionEvent]) -> Vec<crate::blocks::Block> {
    use prax_contract::session::SessionEventData as Event;
    let mut blocks: Vec<crate::blocks::Block> = Vec::new();
    // Call id → index of the replayed tool block, so each settled
    // result fills the body of its own call (the `settled_tools`
    // pairing, replay edition).
    let mut calls: Vec<(prax_contract::tool::ToolCallId, usize)> = Vec::new();
    for event in events {
        match &event.data {
            Event::UserMessage { message, .. } => {
                if let prax_contract::llm::RequestMessage::User { content } = message
                    && !content.is_empty()
                {
                    let text = content_text(content);
                    if !text.is_empty() {
                        blocks.push(crate::blocks::Block::User(text));
                    }
                }
            }
            Event::AssistantMessage { content, .. } => {
                let text = content_text(content);
                if !text.is_empty() {
                    blocks.push(crate::blocks::Block::Assistant(text));
                }
            }
            Event::SystemMessage { message, .. } => {
                blocks.push(crate::blocks::Block::Note(message.clone()));
            }
            Event::ToolCall {
                call,
                name,
                arguments,
                ..
            } => {
                calls.push((call.clone(), blocks.len()));
                blocks.push(crate::blocks::Block::ToolCall {
                    name: name.clone(),
                    summary: summarize_arguments(arguments),
                    body: String::new(),
                    expanded: false,
                });
            }
            Event::ToolResult { call, outcome, .. } => {
                if let Some(&(_, index)) = calls.iter().find(|(settled, _)| settled == call)
                    && let crate::blocks::Block::ToolCall { body, .. } = &mut blocks[index]
                {
                    *body = tool_body(outcome.clone());
                }
            }
            _ => {}
        }
    }
    blocks
}

/// A bounded one-line summary of a tool call's arguments — the same
/// shape the driver's live stream emits (compact JSON when they parse,
/// trimmed raw text otherwise), so a replayed tool line looks like the
/// streamed one.
fn summarize_arguments(raw: &str) -> String {
    const LIMIT: usize = 120;
    // Sanitize before the parse AND the cut: raw escape bytes would
    // fail the JSON parse (dropping the compact-JSON shape) and a cut
    // sequence could otherwise leave its parameter garbage visible.
    let raw = crate::sanitize::sanitize_terminal_text(raw);
    let compact = match serde_json::from_str::<serde_json::Value>(&raw) {
        Ok(value) => value.to_string(),
        Err(_) => raw.trim().to_owned(),
    };
    if compact.chars().count() <= LIMIT {
        return compact;
    }
    let mut cut: String = compact.chars().take(LIMIT).collect();
    cut.push('…');
    cut
}

/// One driver event's landing: blocks forward whole; a `ToolResult`
/// becomes a [`StreamEvent::ToolBody`] whose `nth` is the call's
/// ordinal among THIS turn's ledgered tool calls — the order the tool
/// blocks stream in — so the UI can fill the matching block.
fn forward_turn_event(
    sessions: &dyn prax_contract::session::SessionStore,
    session: &SessionId,
    event: prax_contract::turn::TurnEvent,
    sink: &mut (dyn FnMut(StreamEvent) + Send),
) {
    match event {
        prax_contract::turn::TurnEvent::ToolResult { call, body_tail } => {
            sink(StreamEvent::ToolBody {
                nth: tool_ordinal(sessions, session, &call),
                body_tail,
            });
        }
        other => {
            if let Some(block) = block_of_event(other) {
                sink(StreamEvent::Block(block));
            }
        }
    }
}

/// `call`'s ordinal among the CURRENT turn's ledgered tool calls
/// (0-based, ledger order — the order the blocks stream in). The scan
/// resets at every `TurnStart`, so the match lands in the live turn's
/// window; a call the log does not know maps to `usize::MAX` (nothing
/// to fill).
fn tool_ordinal(
    sessions: &dyn prax_contract::session::SessionStore,
    session: &SessionId,
    call: &prax_contract::tool::ToolCallId,
) -> usize {
    use prax_contract::session::SessionEventData as Event;
    let Ok(handle) = sessions.open(session) else {
        return usize::MAX;
    };
    let mut since_start = 0usize;
    let mut ordinal = usize::MAX;
    for event in handle.events(None) {
        match &event.data {
            Event::TurnStart { .. } => since_start = 0,
            Event::ToolCall { call: ledgered, .. } => {
                if ledgered == call {
                    ordinal = since_start;
                }
                since_start += 1;
            }
            _ => {}
        }
    }
    ordinal
}

/// The transcript block one driver event lands as — `None` for an
/// event this TUI version does not know (the enum is
/// `#[non_exhaustive]`; newer drivers may emit more).
fn block_of_event(event: prax_contract::turn::TurnEvent) -> Option<crate::blocks::Block> {
    use prax_contract::turn::TurnEvent;
    match event {
        // The result body is unknown at call time; the block arrives
        // when the call lands, not after the turn.
        TurnEvent::ToolCall { name, summary } => Some(crate::blocks::Block::ToolCall {
            name,
            summary,
            body: String::new(),
            expanded: false,
        }),
        TurnEvent::AssistantText { text } => Some(crate::blocks::Block::Assistant(text)),
        TurnEvent::Settled => Some(crate::blocks::Block::Note("turn settled".to_owned())),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use prax_agent_registry::registry::AgentRegistryService;
    use prax_contract::llm::{
        AssembledAttempt, ContentBlock, FinishReason, ModelClient, ModelRoute, TokenUsage,
    };
    use prax_contract::orchestration::ChildTurnRunner;
    use prax_contract::prompt::SystemPrompt;
    use prax_contract::session::{
        CompactionError, CompactionId, Compactor, SessionHandle, SessionId, SessionStore,
    };
    use prax_contract::tool::{ToolExecutor, ToolRegistry};
    use prax_durable_react_agent_loop::driver::{BackoffPolicy, ReactDriver};
    use prax_sessions::core::{InMemorySink, SessionCore};
    use prax_tools::executor::ToolExecutorService;
    use prax_tools::registry::ToolRegistryService;

    use super::{ChatBackend, LocalBackend, StreamEvent};

    /// The shared rig behind the driver-backed tests: an EMPTY tool
    /// registry on purpose (a `ToolCall` event fires when the call is
    /// LEDGERED, before any execution — whether or not the tool exists
    /// must not change what the stream observes), a scripted model
    /// popping `responses`, and the session store both the driver and
    /// the registry read.
    fn scripted_rig(
        responses: Vec<Result<AssembledAttempt, prax_contract::llm::LlmFailure>>,
    ) -> (
        std::sync::Arc<prax_contract::turn::TurnDriverSlot>,
        std::sync::Arc<dyn SessionStore>,
    ) {
        let sessions: std::sync::Arc<dyn SessionStore> =
            std::sync::Arc::new(SessionCore::new(std::sync::Arc::new(InMemorySink::new())));
        let slot = scripted_rig_over(&sessions, responses);
        (slot, sessions)
    }

    /// [`scripted_rig`], over a CALLER-SUPPLIED store — the resume
    /// tests' need: the first conversation persists through the real
    /// JSONL sink, so a second backend over the same data dir restores
    /// it from disk.
    fn scripted_rig_over(
        sessions: &std::sync::Arc<dyn SessionStore>,
        responses: Vec<Result<AssembledAttempt, prax_contract::llm::LlmFailure>>,
    ) -> std::sync::Arc<prax_contract::turn::TurnDriverSlot> {
        let registry: std::sync::Arc<dyn ToolRegistry> =
            std::sync::Arc::new(ToolRegistryService::new());
        let executor: std::sync::Arc<dyn ToolExecutor> = std::sync::Arc::new(
            ToolExecutorService::new(std::sync::Arc::clone(&registry), 2),
        );
        let prompt: std::sync::Arc<dyn SystemPrompt> = std::sync::Arc::new(
            prax_system_prompt::prompt::SystemPromptService::new("test".to_owned()),
        );
        let model: std::sync::Arc<dyn ModelClient> = std::sync::Arc::new(ScriptedModel {
            responses: Mutex::new(responses),
        });
        let driver = std::sync::Arc::new(ReactDriver::new(
            std::sync::Arc::clone(sessions),
            registry,
            executor,
            prompt,
            model,
            ModelRoute {
                provider: "scripted".to_owned(),
                model: "scripted".to_owned(),
            },
            BackoffPolicy::default(),
        ));
        let runner: std::sync::Arc<dyn ChildTurnRunner> =
            std::sync::Arc::<ReactDriver>::clone(&driver);
        std::sync::Arc::new(prax_contract::turn::TurnDriverSlot { driver, runner })
    }

    /// A scripted model: pops one response per call (the driver crate's
    /// chat-rig shape) — the real network is never involved.
    struct ScriptedModel {
        responses: Mutex<Vec<Result<AssembledAttempt, prax_contract::llm::LlmFailure>>>,
    }

    impl std::fmt::Debug for ScriptedModel {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("ScriptedModel").finish_non_exhaustive()
        }
    }

    impl ModelClient for ScriptedModel {
        fn complete<'a>(
            &'a self,
            _request: &'a prax_contract::llm::LlmRequest,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<AssembledAttempt, prax_contract::llm::LlmFailure>,
                    > + Send
                    + 'a,
            >,
        > {
            Box::pin(async move {
                let next = self.responses.lock().expect("script lock").pop();
                next.expect("the script ran dry")
            })
        }
    }

    /// The in-process backend forwards every driver event into the
    /// caller's sink as it lands: the tool block arrives when the call
    /// is ledgered (mid-turn), the text when its message commits, and
    /// the settle note closes the stream. Red on old code: the backend
    /// streamed nothing (one synthetic note after settlement).
    #[test]
    fn local_backend_forwards_driver_events_to_the_sink() {
        let (slot, sessions) = scripted_rig(vec![
            Ok(AssembledAttempt {
                content: vec![ContentBlock::Text {
                    text: "all done".to_owned(),
                }],
                finish: FinishReason::Stop,
                usage: None,
                chunks: Vec::new(),
            }),
            Ok(AssembledAttempt {
                content: vec![ContentBlock::ToolCall {
                    id: prax_contract::tool::ToolCallId("call-1".to_owned()),
                    name: "builtin/run".to_owned(),
                    arguments: r#"{"command":"pwd"}"#.to_owned(),
                }],
                finish: FinishReason::ToolCalls,
                usage: None,
                chunks: Vec::new(),
            }),
        ]);
        let backend = LocalBackend::for_test(
            slot,
            Arc::new(AgentRegistryService::new(std::sync::Arc::clone(&sessions))),
            std::sync::Arc::clone(&sessions),
        );
        let session = backend.new_session().expect("session mints");

        let events = Mutex::new(Vec::new());
        let outcome = backend
            .run_turn_streaming(&session, "run pwd", &mut |event| {
                events.lock().expect("sink lock").push(event);
            })
            .expect("turn settles");
        assert_eq!(outcome.final_text, "all done", "the report is the driver's");
        assert_eq!(outcome.steps, 2, "one tool step, one final step");

        // Landing order: tool block, the call's settled result tail
        // (TOOLRESULT STREAM — mid-turn, before the text), text, settle
        // note.
        let events = events.into_inner().expect("sink lock");
        assert_eq!(events.len(), 4, "every landing forwarded once: {events:?}");
        assert!(
            matches!(&events[0], StreamEvent::Block(crate::blocks::Block::ToolCall { name, summary, .. })
                if name.as_str() == "builtin/run" && summary.contains("pwd")),
            "the tool call landed with an argument summary: {events:?}"
        );
        assert!(
            matches!(&events[1], StreamEvent::ToolBody { nth: 0, body_tail }
                if body_tail.contains("tool unavailable")),
            "the call's result tail landed mid-turn: {events:?}"
        );
        assert!(
            matches!(&events[2], StreamEvent::Block(crate::blocks::Block::Assistant(text))
                if text.as_str() == "all done"),
            "the final text landed as its own block: {events:?}"
        );
        assert!(
            matches!(&events[3], StreamEvent::Block(crate::blocks::Block::Note(note))
                if note.contains("settled")),
            "the stream closes with the settle note: {events:?}"
        );
    }

    /// The settled report carries the turn's tool bodies, read back
    /// from the session log: every ledgered call pairs with its
    /// `ToolResult` outcome (here the executor's unknown-tool failure
    /// text). The LIVE body now also lands mid-turn through
    /// `StreamEvent::ToolBody` — see
    /// [`local_backend_forwards_driver_events_to_the_sink`].
    #[test]
    fn settled_report_carries_the_turns_tool_bodies() {
        let (slot, sessions) = scripted_rig(vec![
            Ok(AssembledAttempt {
                content: vec![ContentBlock::Text {
                    text: "all done".to_owned(),
                }],
                finish: FinishReason::Stop,
                usage: None,
                chunks: Vec::new(),
            }),
            Ok(AssembledAttempt {
                content: vec![ContentBlock::ToolCall {
                    id: prax_contract::tool::ToolCallId("call-1".to_owned()),
                    name: "builtin/run".to_owned(),
                    arguments: r#"{"command":"pwd"}"#.to_owned(),
                }],
                finish: FinishReason::ToolCalls,
                usage: None,
                chunks: Vec::new(),
            }),
        ]);
        let backend = LocalBackend::for_test(
            slot,
            Arc::new(AgentRegistryService::new(std::sync::Arc::clone(&sessions))),
            std::sync::Arc::clone(&sessions),
        );
        let session = backend.new_session().expect("session mints");

        let outcome = backend
            .run_turn_streaming(
                &session,
                "run pwd",
                &mut |_: crate::backend::StreamEvent| {},
            )
            .expect("turn settles");
        assert_eq!(
            outcome.tools.len(),
            1,
            "the ledgered call has its settled result: {:?}",
            outcome.tools
        );
        assert_eq!(outcome.tools[0].name, "builtin/run", "the streamed name");
        assert!(
            outcome.tools[0].body.contains("tool unavailable"),
            "the executor's model-visible text is the body: {:?}",
            outcome.tools[0].body
        );
    }

    /// The settled outcome carries the turn's summed token usage (the
    /// report's own total, prompt + completion over both attempts).
    /// Red on the old code: the outcome carried no usage at all.
    #[test]
    fn settled_outcome_carries_the_turns_usage() {
        let mut tool_step = tool_step_attempt();
        tool_step.usage = Some(prax_contract::llm::TokenUsage {
            input: 100,
            output: 20,
            ..prax_contract::llm::TokenUsage::default()
        });
        let mut final_step = final_step_attempt();
        final_step.usage = Some(prax_contract::llm::TokenUsage {
            input: 50,
            output: 10,
            ..prax_contract::llm::TokenUsage::default()
        });
        let (slot, sessions) = scripted_rig(vec![Ok(final_step), Ok(tool_step)]);
        let backend = LocalBackend::for_test(
            slot,
            Arc::new(AgentRegistryService::new(std::sync::Arc::clone(&sessions))),
            std::sync::Arc::clone(&sessions),
        );
        let session = backend.new_session().expect("session mints");

        let outcome = backend
            .run_turn_streaming(
                &session,
                "run pwd",
                &mut |_: crate::backend::StreamEvent| {},
            )
            .expect("turn settles");
        assert_eq!(
            outcome.usage,
            Some(prax_contract::llm::TokenUsage {
                input: 150,
                output: 30,
                ..prax_contract::llm::TokenUsage::default()
            }),
            "the outcome carries the report's summed usage: {:?}",
            outcome.usage
        );
    }

    /// A provider that reported no usage settles a usage-less outcome.
    #[test]
    fn an_unreported_usage_settles_none_in_the_outcome() {
        let (slot, sessions) =
            scripted_rig(vec![Ok(final_step_attempt()), Ok(tool_step_attempt())]);
        let backend = LocalBackend::for_test(
            slot,
            Arc::new(AgentRegistryService::new(std::sync::Arc::clone(&sessions))),
            std::sync::Arc::clone(&sessions),
        );
        let session = backend.new_session().expect("session mints");

        let outcome = backend
            .run_turn_streaming(
                &session,
                "run pwd",
                &mut |_: crate::backend::StreamEvent| {},
            )
            .expect("turn settles");
        assert_eq!(
            outcome.usage, None,
            "no reported usage stays None, never zero"
        );
    }

    /// One tool-call attempt (the scripted model's first replay).
    fn tool_step_attempt() -> AssembledAttempt {
        AssembledAttempt {
            content: vec![ContentBlock::ToolCall {
                id: prax_contract::tool::ToolCallId("call-1".to_owned()),
                name: "builtin/run".to_owned(),
                arguments: r#"{"command":"pwd"}"#.to_owned(),
            }],
            finish: FinishReason::ToolCalls,
            usage: None,
            chunks: Vec::new(),
        }
    }

    /// One final-answer attempt (the scripted model's last replay).
    fn final_step_attempt() -> AssembledAttempt {
        AssembledAttempt {
            content: vec![ContentBlock::Text {
                text: "all done".to_owned(),
            }],
            finish: FinishReason::Stop,
            usage: None,
            chunks: Vec::new(),
        }
    }

    /// One tool-call attempt against a tool the registry never had:
    /// nothing external executes, and the settled result text is the
    /// executor's honest refusal.
    fn ghost_tool_step() -> AssembledAttempt {
        AssembledAttempt {
            content: vec![ContentBlock::ToolCall {
                id: prax_contract::tool::ToolCallId("call-ghost".to_owned()),
                name: "ghost/tool".to_owned(),
                arguments: r#"{"command": "disintegrate"}"#.to_owned(),
            }],
            finish: FinishReason::ToolCalls,
            usage: None,
            chunks: Vec::new(),
        }
    }

    /// A private data dir for one boot test (the boot.rs rig's
    /// convention: temp dir + pid; removed best-effort by the caller).
    pub(super) fn boot_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("prax-tui-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    /// The REAL stack over `data_dir` with a scripted model — the
    /// boot.rs red-team rig's shape, through the PRODUCTION
    /// `boot_inner` (including the operator-config load), so every boot
    /// test exercises exactly what the binary boots. The trust store is
    /// a fresh per-rig operator store under the rig root: reading or
    /// recording trust never touches the process owner's real config
    /// home.
    pub(super) async fn boot_scripted(
        workspace: std::path::PathBuf,
        data_dir: std::path::PathBuf,
        responses: Vec<Result<AssembledAttempt, prax_contract::llm::LlmFailure>>,
    ) -> Result<LocalBackend, String> {
        let store = store_for_rig(&workspace);
        boot_scripted_over_store(workspace, data_dir, responses, store).await
    }

    /// [`boot_scripted`] with an explicit operator trust store — the
    /// trust-journey rigs pass one so `/trust` records into a store the
    /// test can read back.
    pub(super) async fn boot_scripted_over_store(
        workspace: std::path::PathBuf,
        data_dir: std::path::PathBuf,
        responses: Vec<Result<AssembledAttempt, prax_contract::llm::LlmFailure>>,
        trust_store: std::path::PathBuf,
    ) -> Result<LocalBackend, String> {
        let model: Arc<dyn prax_contract::llm::ModelClient> = Arc::new(ScriptedModel {
            responses: Mutex::new(responses),
        });
        LocalBackend::boot_inner(workspace, data_dir, Some(model), trust_store).await
    }

    /// The per-rig operator trust store: next to the rig's workspace,
    /// under a name no production path reads.
    pub(super) fn store_for_rig(workspace: &std::path::Path) -> std::path::PathBuf {
        workspace
            .parent()
            .unwrap_or(workspace)
            .join("operator-config")
            .join("prax")
            .join("trusted.toml")
    }

    /// A compactor that records the sessions it was asked to compact —
    /// the slot-resolution proof for /compact.
    #[derive(Default)]
    struct RecordingCompactor {
        calls: Mutex<Vec<prax_contract::session::SessionId>>,
    }
    impl prax_contract::session::Compactor for RecordingCompactor {
        fn should_compact(&self, _session: &SessionHandle) -> bool {
            false
        }

        fn compact<'a>(
            &'a self,
            session: &'a SessionHandle,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<CompactionId, CompactionError>> + Send + 'a,
            >,
        > {
            Box::pin(async move {
                self.calls
                    .lock()
                    .expect("compactor call lock")
                    .push(session.id());
                Ok(CompactionId(uuid::Uuid::new_v4()))
            })
        }
    }

    /// RED (round 5): the compaction plugin registered ONLY behind the
    /// gateway flag, so the gateway-less TUI boot never published the
    /// slot `/compact` resolves — the command could never work. Through
    /// the REAL TUI boot (the production wiring, scripted model): the
    /// `CompactorSlot` resolves, and the backend's `/compact` seam runs
    /// the REAL compactor through it — a fresh session gets the real
    /// engine's own "too short" verdict, not the "no compactor" refusal.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_real_tui_boot_publishes_the_compactor_slot() {
        let root = boot_dir("tui-compactor-slot");
        let workspace = root.join("workspace");
        let data = root.join("data");
        std::fs::create_dir_all(&workspace).expect("workspace dir");

        let mut backend = boot_scripted(workspace, data, Vec::new())
            .await
            .expect("the stack boots");
        assert!(
            backend
                .context()
                .try_service::<prax_contract::session::CompactorSlot>()
                .is_ok(),
            "the gateway-less TUI boot publishes the compactor slot"
        );
        let session = backend.new_session().expect("session mints");
        let outcome = backend.compact_session(&session).expect_err(
            "a fresh session is too short to compact — but the REAL compactor must answer",
        );
        assert!(
            outcome.contains("too short"),
            "/compact reached the real compactor through the slot: {outcome}"
        );
        backend.shutdown_test_stack().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    /// THE user-visible auto-compaction fix: through the REAL TUI boot
    /// (the production wiring, scripted model), a turn that leaves the
    /// session past the configured threshold commits a `Compaction`
    /// marker WITHOUT the user typing `/compact` — the loop's own turn
    /// boundary does it. Red on the old tree: only the gateway's
    /// post-turn hook ever compacted, and this boot has no gateway.
    /// One turn stays under the compactor's log-length minimum, so the
    /// marker waits for the second turn: the threshold policy decides,
    /// never the loop.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_tui_turn_past_the_threshold_auto_compacts() {
        let root = boot_dir("tui-auto-compact");
        let workspace = root.join("workspace");
        let data = root.join("data");
        std::fs::create_dir_all(&workspace).expect("workspace dir");
        // Each turn reports 26k tokens — over the default 24,576
        // threshold — but the log-length minimum (8 events) only
        // clears on the second turn. The third reply is the
        // summarizer's: the boot's compactor rides the same scripted
        // model route, and the rig refuses an empty script.
        let heavy = || {
            Ok(AssembledAttempt {
                content: vec![ContentBlock::Text {
                    text: "settled answer".to_owned(),
                }],
                finish: FinishReason::Stop,
                usage: Some(TokenUsage {
                    input: 20_000,
                    output: 6_000,
                    ..TokenUsage::default()
                }),
                chunks: Vec::new(),
            })
        };
        let summary_reply = || {
            Ok(AssembledAttempt {
                content: vec![ContentBlock::Text {
                    text: "summary: the work so far".to_owned(),
                }],
                finish: FinishReason::Stop,
                usage: None,
                chunks: Vec::new(),
            })
        };
        let mut backend = boot_scripted(workspace, data, vec![heavy(), heavy(), summary_reply()])
            .await
            .expect("the stack boots");
        let session = backend.new_session().expect("session mints");
        let markers = |backend: &LocalBackend, session: &SessionId| -> usize {
            backend
                .sessions
                .open(session)
                .expect("opens")
                .events(None)
                .iter()
                .filter(|event| {
                    matches!(
                        &event.data,
                        prax_contract::session::SessionEventData::Compaction { .. }
                    )
                })
                .count()
        };

        backend
            .run_turn(&session, "first", &mut |_block| {})
            .expect("the first turn settles");
        assert_eq!(
            markers(&backend, &session),
            0,
            "one turn is under the log-length minimum — no marker yet"
        );

        backend
            .run_turn(&session, "second", &mut |_block| {})
            .expect("the second turn settles");
        assert_eq!(
            markers(&backend, &session),
            1,
            "the second turn's boundary compacts — no /compact was typed"
        );

        backend.shutdown_test_stack().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    /// /compact runs the compactor THROUGH THE SLOT: the backend
    /// resolves `CompactorSlot` from its context (the seam the gateway
    /// resolves — never a compaction plugin type), invokes it on the
    /// CURRENT session, and the outcome lands as a transcript note.
    /// Red on old code: the table had no /compact, so the menu picked
    /// another command and the compactor was never invoked.
    #[test]
    fn slash_compact_runs_the_compactor_through_the_slot() {
        use crate::app::{App, Mode, TurnWorker};
        use crate::blocks::Block;
        use crate::events::KeyEvent as K;
        use crate::events::TermEvent;

        let (slot, sessions) = scripted_rig(Vec::new());
        let backend = LocalBackend::for_test(
            slot,
            Arc::new(AgentRegistryService::new(std::sync::Arc::clone(&sessions))),
            std::sync::Arc::clone(&sessions),
        );
        let concrete = Arc::new(RecordingCompactor::default());
        // Move-and-coerce: `Arc::clone` with the trait-object annotation
        // expected a `&Arc<dyn Compactor>` argument and refused the
        // concrete one; the two-step binding keeps both handles.
        let pointer = Arc::clone(&concrete);
        let compactor: Arc<dyn Compactor> = pointer;
        let _seat = backend
            .context()
            .provide(Arc::new(prax_contract::session::CompactorSlot {
                compactor,
            }))
            .expect("the compactor slot seats into the backend context");
        let session = backend.new_session().expect("session mints");

        let mut app = App::new("prax".to_owned(), "glm".to_owned());
        let (link, mut join) = TurnWorker::spawn(Arc::new(backend)).split();
        app.attach_turns(link);
        // The state after a settled first turn: the app holds the
        // minted session id (the model script is empty on purpose — no
        // turn is driven here).
        app.session = Some(session.clone());

        // The real menu path: `/` opens the menu, three Downs select
        // /compact (help · clear · theme · compact · session · exit),
        // Enter submits it.
        app.on_event(TermEvent::Key(K::Char('/')));
        for _ in 0..3 {
            app.on_event(TermEvent::Key(K::Named("down")));
        }
        app.on_event(TermEvent::Key(K::Enter));

        let recorded = concrete.calls.lock().expect("call lock").clone();
        assert_eq!(
            recorded,
            vec![session],
            "the compactor ran exactly once, on the current session"
        );
        assert!(
            app.transcript.blocks.iter().any(|block| matches!(
                block,
                Block::Note(note) if note.contains("nén")
            )),
            "the outcome lands as a note: {:?}",
            app.transcript.blocks
        );
        assert_eq!(app.mode, Mode::Input, "the command leaves Input mode");
        app.turns = None;
        join.join();
    }

    /// /session force-mints a SECOND durable session through the
    /// backend (the durable /clear): the store ends with two distinct
    /// openable sessions and the transcript view clears. Red on old
    /// code: the table had no /session, so the menu picked another
    /// command and only one session ever existed.
    #[test]
    fn slash_session_mints_a_second_durable_session() {
        use crate::app::{App, Mode, TurnWorker};
        use crate::events::KeyEvent as K;
        use crate::events::TermEvent;

        let (slot, sessions) = scripted_rig(Vec::new());
        let backend = LocalBackend::for_test(
            slot,
            Arc::new(AgentRegistryService::new(std::sync::Arc::clone(&sessions))),
            std::sync::Arc::clone(&sessions),
        );
        let first = backend.new_session().expect("the first session mints");

        let mut app = App::new("prax".to_owned(), "glm".to_owned());
        let (link, mut join) = TurnWorker::spawn(Arc::new(backend)).split();
        app.attach_turns(link);
        app.session = Some(first.clone());

        // `/` opens the menu, four Downs select /session, Enter
        // submits it.
        app.on_event(TermEvent::Key(K::Char('/')));
        for _ in 0..4 {
            app.on_event(TermEvent::Key(K::Named("down")));
        }
        app.on_event(TermEvent::Key(K::Enter));

        let second = app.session.clone().expect("the app carries a session");
        assert_ne!(second, first, "a NEW session id is live");
        assert!(
            sessions.open(&first).is_ok(),
            "the first session still opens from the store"
        );
        assert!(
            sessions.open(&second).is_ok(),
            "the second session is durable in the same store"
        );
        assert!(
            app.transcript.blocks.is_empty(),
            "the transcript view cleared: {:?}",
            app.transcript.blocks
        );
        assert_eq!(app.mode, Mode::Input, "the command leaves Input mode");
        app.turns = None;
        join.join();
    }

    // ---------- PERMISSION MODE (pc1-plan-mode) ----------

    /// The mode-switch rig: a backend whose context seats a permissive
    /// live policy — the TUI boot's posture, so the tracked mode name
    /// and the seated policy agree — plus the held `Arc` for verdict
    /// reads after each switch.
    fn mode_rig() -> (
        LocalBackend,
        std::sync::Arc<prax_permission_policy::LivePolicy>,
    ) {
        use prax_permission_policy::LivePolicy;
        use prax_permission_policy::policy::{Effect, Policy, Rule};

        let (slot, sessions) = scripted_rig(Vec::new());
        let backend = LocalBackend::for_test(
            slot,
            Arc::new(AgentRegistryService::new(std::sync::Arc::clone(&sessions))),
            std::sync::Arc::clone(&sessions),
        );
        let live: Arc<LivePolicy> = Arc::new(LivePolicy::new(Policy::from_rules(
            vec![
                Rule::exact("builtin/*", Effect::Allow),
                Rule::exact("skill/*", Effect::Allow),
                Rule::exact("tool-subagent/*", Effect::Allow),
                Rule::exact("tool-workflow/*", Effect::Allow),
            ],
            Effect::Deny,
        )));
        let seat = Arc::clone(&live);
        let _publication = backend
            .context()
            .provide(seat)
            .expect("the live policy seats into the backend context");
        (backend, live)
    }

    /// RED (pc1-plan-mode): the table had no /mode — the TUI could not
    /// move its live policy at all. Through the REAL menu path, /mode
    /// cycles permissive → default → plan → accept-edits, the status
    /// line tracks the active mode, a write REFUSES under plan with the
    /// plan posture's own reason, and passes again after stepping out
    /// of plan (accept-edits allows it). Red on old code: the command,
    /// the status field, and the backend seam did not exist.
    #[test]
    fn the_tui_mode_command_switches_the_active_policy() {
        use crate::app::{App, Mode, TurnWorker};
        use crate::blocks::Block;
        use crate::events::KeyEvent as K;
        use crate::events::TermEvent;
        use prax_contract::tool::NamespacedName;
        use prax_permission_policy::policy::Decision;

        let (backend, live) = mode_rig();
        let write = NamespacedName {
            namespace: "builtin".to_owned(),
            name: "write".to_owned(),
        };
        assert!(
            matches!(live.current().decide(&write), Decision::Allow),
            "the seeded posture (permissive) lets the write pass"
        );

        let mut app = App::new("prax".to_owned(), "glm".to_owned());
        let (link, mut join) = TurnWorker::spawn(Arc::new(backend)).split();
        app.attach_turns(link);
        assert_eq!(
            app.status.mode.as_deref(),
            Some("permissive"),
            "the status line seeds from the backend's active mode"
        );

        // One step of the cycle per round through the real menu path:
        // `/` opens the menu, six Downs select /mode (the last row),
        // Enter submits it.
        for expected in ["default", "plan", "accept-edits"] {
            app.on_event(TermEvent::Key(K::Char('/')));
            for _ in 0..6 {
                app.on_event(TermEvent::Key(K::Named("down")));
            }
            app.on_event(TermEvent::Key(K::Enter));

            assert_eq!(
                app.status.mode.as_deref(),
                Some(expected),
                "/mode stepped the active mode to {expected}"
            );
            assert_eq!(app.mode, Mode::Input, "the command leaves Input mode");
            let decision = live.current().decide(&write);
            match expected {
                "default" => assert!(
                    matches!(decision, Decision::Ask { .. }),
                    "default routes the write to a human: {decision:?}"
                ),
                "plan" => match decision {
                    Decision::Deny { reason } => assert!(
                        reason.contains("plan mode"),
                        "plan refuses the write with its own reason: {reason}"
                    ),
                    other => panic!("plan mode must refuse the write: {other:?}"),
                },
                _ => assert!(
                    matches!(decision, Decision::Allow),
                    "accept-edits lets the write pass: {decision:?}"
                ),
            }
        }

        assert!(
            app.transcript.blocks.iter().any(|block| matches!(
                block,
                Block::Note(note) if note.contains("chế độ quyền")
            )),
            "each switch confirms in the transcript: {:?}",
            app.transcript.blocks
        );
        app.turns = None;
        join.join();
    }

    /// RED (pc1-plan-mode): the backend had no mode seam. An unknown
    /// name refuses with the known list and leaves the policy alone; a
    /// known name swaps the live policy (the write's verdict follows)
    /// and the active-mode read tracks it. Red on old code: no
    /// `set_mode`/`mode` existed on the backend.
    #[test]
    fn set_mode_refuses_unknown_names_and_reports_the_active_mode() {
        use prax_contract::tool::NamespacedName;
        use prax_permission_policy::policy::Decision;

        let (backend, live) = mode_rig();
        assert_eq!(backend.mode(), "permissive", "the boot posture is the seed");

        let error = backend
            .set_mode("yolo")
            .expect_err("an unknown mode is refused");
        assert!(error.contains("yolo"), "names the bad mode: {error}");
        assert!(error.contains("known"), "lists the known modes: {error}");
        assert_eq!(
            backend.mode(),
            "permissive",
            "a refused switch keeps the active mode"
        );

        let note = backend.set_mode("plan").expect("plan is a known mode");
        assert!(
            note.contains("plan"),
            "the confirmation names the mode: {note}"
        );
        assert_eq!(backend.mode(), "plan", "the active mode follows the switch");

        let write = NamespacedName {
            namespace: "builtin".to_owned(),
            name: "write".to_owned(),
        };
        match live.current().decide(&write) {
            Decision::Deny { reason } => assert!(
                reason.contains("plan mode"),
                "the swap reached the live policy with the plan reason: {reason}"
            ),
            other => panic!("the live policy must carry the plan posture: {other:?}"),
        }
    }

    /// The resume path: one settled turn persists on a temp data dir
    /// (a `LocalBackend` over the real JSONL sink); a SECOND
    /// `LocalBackend` — booted over the same dir, as a fresh process
    /// would be — reopens the session: the persisted events replay as
    /// transcript blocks (user, tool call with its settled body,
    /// assistant) and the next settled turn continues the log's turn
    /// ordinal. Red on old code: the backend had no reopen path at
    /// all.
    ///
    /// The FIRST backend is the test assembly (scripted driver over a
    /// raw jsonl store), not a full boot: the booted stack's services
    /// outlive `Host::shutdown` in-process, so a second boot over the
    /// same dir would find the first stack's write lease still held —
    /// a raw store drops its lease deterministically (the same reason
    /// a second PROCESS would be the real resume shape).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn resume_replays_the_persisted_conversation_and_continues_the_turn_counter() {
        use crate::blocks::Block;
        use prax_contract::session::{
            SessionEventData as Event, SessionStore, SessionStoreSlot, TurnId,
        };
        use prax_sessions::core::SessionCore;
        use prax_sessions::jsonl::JsonlSink;

        let root = boot_dir("resume-replays");
        let workspace = root.join("workspace");
        let data = root.join("data");
        std::fs::create_dir_all(&workspace).expect("workspace dir");

        // FIRST: the persisted turn, through the real JSONL sink.
        let sink = JsonlSink::open(data.join("sessions")).expect("the jsonl sink opens");
        let store: std::sync::Arc<dyn SessionStore> =
            std::sync::Arc::new(SessionCore::new(std::sync::Arc::new(sink)));
        let slot = scripted_rig_over(
            &store,
            vec![Ok(final_step_attempt()), Ok(ghost_tool_step())],
        );
        let first = LocalBackend::for_test(
            slot,
            Arc::new(AgentRegistryService::new(std::sync::Arc::clone(&store))),
            std::sync::Arc::clone(&store),
        );
        let session = first.new_session().expect("the first session mints");
        let settled = first
            .run_turn_streaming(&session, "summon the ghost tool", &mut |_| {})
            .expect("the first turn settles");
        assert_eq!(settled.steps, 2, "tool step plus final answer");
        drop(first);
        drop(store); // the write lease dies with the store's sink

        // SECOND: a fresh boot over the SAME data dir — the log
        // restores from disk, not from any live registry.
        let mut second = boot_scripted(workspace, data.clone(), vec![Ok(final_step_attempt())])
            .await
            .expect("the second stack boots");
        let replayed = second.reopen(&session).await.expect("the session reopens");
        assert_eq!(replayed.turns, 1, "one turn was persisted");
        assert_eq!(
            replayed.blocks.len(),
            3,
            "user, tool call, assistant replay: {:?}",
            replayed.blocks
        );
        assert_eq!(
            replayed.blocks[0],
            Block::User("summon the ghost tool".to_owned()),
            "the user message replays: {:?}",
            replayed.blocks
        );
        let Block::ToolCall {
            name,
            summary,
            body,
            expanded,
        } = &replayed.blocks[1]
        else {
            panic!(
                "the tool call replays as a tool block: {:?}",
                replayed.blocks
            );
        };
        assert_eq!(name, "ghost/tool", "the ledgered tool name");
        assert_eq!(
            summary, r#"{"command":"disintegrate"}"#,
            "the arguments summarize as compact JSON, like the live stream"
        );
        assert!(
            body.contains("tool unavailable"),
            "the settled result fills the body: {body:?}"
        );
        assert!(!expanded, "replayed calls start collapsed");
        assert_eq!(
            replayed.blocks[2],
            Block::Assistant("all done".to_owned()),
            "the final text replays"
        );

        // The next settled turn continues the persisted ordinal.
        second
            .run_turn_streaming(&session, "one more", &mut |_| {})
            .expect("the next turn settles");
        let store = second
            .context()
            .try_service::<SessionStoreSlot>()
            .expect("the session store resolves on the second stack");
        let starts: Vec<TurnId> = store
            .store
            .open(&session)
            .expect("the log reopens")
            .events(None)
            .into_iter()
            .filter_map(|event| match event.data {
                Event::TurnStart { turn } => Some(turn),
                _ => None,
            })
            .collect();
        assert_eq!(
            starts,
            vec![TurnId(1), TurnId(2)],
            "the next settled turn continues the log's ordinal: {starts:?}"
        );
        second.shutdown_test_stack().await;
        drop(second);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `--continue` opens the MOST RECENTLY MODIFIED session: two
    /// sessions persist on one data dir (the second minted via the
    /// /session path and settled later); the listing names the second
    /// first, and reopening it replays the second conversation's
    /// content. Red on old code: there was no listing and no reopen
    /// path. (The persisting backend is the test assembly over the
    /// real JSONL sink — see the resume test's doc comment for why the
    /// second backend is a full boot and the first is not.)
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn continue_opens_the_most_recent_session() {
        use crate::blocks::Block;
        use prax_contract::session::SessionStore;
        use prax_sessions::core::SessionCore;
        use prax_sessions::jsonl::JsonlSink;
        use prax_sessions::list_recent_sessions;

        let root = boot_dir("continue-latest");
        let workspace = root.join("workspace");
        let data = root.join("data");
        std::fs::create_dir_all(&workspace).expect("workspace dir");

        let sink = JsonlSink::open(data.join("sessions")).expect("the jsonl sink opens");
        let store: std::sync::Arc<dyn SessionStore> =
            std::sync::Arc::new(SessionCore::new(std::sync::Arc::new(sink)));
        let slot = scripted_rig_over(
            &store,
            vec![Ok(final_step_attempt()), Ok(final_step_attempt())],
        );
        let stack = LocalBackend::for_test(
            slot,
            Arc::new(AgentRegistryService::new(std::sync::Arc::clone(&store))),
            std::sync::Arc::clone(&store),
        );
        let first = stack.new_session().expect("the first session mints");
        stack
            .run_turn_streaming(&first, "the first conversation", &mut |_| {})
            .expect("the first turn settles");
        let second = stack
            .new_conversation()
            .expect("the second session force-mints");
        stack
            .run_turn_streaming(&second, "the second conversation", &mut |_| {})
            .expect("the second turn settles");
        drop(stack);
        drop(store); // the write leases die with the store's sink

        // The listing `--continue` reads: later-modified first.
        let listed = list_recent_sessions(&data.join("sessions"));
        assert_eq!(listed.len(), 2, "both durable logs list: {listed:?}");
        assert_eq!(
            listed[0].0, second,
            "the later-modified session lists first: {listed:?}"
        );
        assert_eq!(listed[1].0, first, "the older session lists second");

        // What a fresh process continues INTO: the second
        // conversation's content, not the first's.
        let mut resumed = boot_scripted(workspace, data, Vec::new())
            .await
            .expect("the second stack boots");
        let replayed = resumed
            .reopen(&listed[0].0)
            .await
            .expect("the latest session reopens");
        assert_eq!(replayed.turns, 1, "one turn was persisted");
        assert_eq!(
            replayed.blocks[0],
            Block::User("the second conversation".to_owned()),
            "the LATEST conversation replays: {:?}",
            replayed.blocks
        );
        resumed.shutdown_test_stack().await;
        drop(resumed);
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod trust_tests {
    use super::UNTRUSTED_MODE_LABEL;
    use super::tests::{boot_dir, boot_scripted};
    use super::*;

    /// The env gate: `PRAX_TRUST` is process-global, and the two
    /// untrusted boots below must not race each other's remove/restore
    /// (a CI that sets `PRAX_TRUST=1` would otherwise let one test's
    /// restore mask the other's boot read). Held for the WHOLE test —
    /// the boot reads the env mid-test.
    static TRUST_ENV_GATE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    /// RED (pd6-trust, updated by fx1-trust-store): an untrusted
    /// workspace booted permissive and the TUI had no way to trust it.
    /// The journey, end to end over real boots: an untrusted workspace's
    /// backend reports the restricted label and its live policy refuses
    /// a write with the trust reason; `/trust` (the backend seam)
    /// records the directory in the OPERATOR-LEVEL trust store
    /// (outside the workspace — the tree under gate cannot vouch for
    /// itself) and lifts the live policy to the TRUSTED-LOCAL posture —
    /// gateway-less, so there is no asker behind the ask postures; the
    /// write and the command path ALLOW outright (an ask with no
    /// decider refuses closed, so lifting to `default` here would
    /// leave the stack unable to act). A SECOND boot over the same
    /// workspace reads the store and is unrestricted again. An
    /// in-workspace `.prax/trusted` marker (the retired record) no
    /// longer decides anything.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn trust_persists_the_record_and_lifts_the_restriction() {
        use prax_contract::tool::NamespacedName;
        use prax_permission_policy::LivePolicy;
        use prax_permission_policy::policy::Decision;

        let _env_gate = TRUST_ENV_GATE.lock().await;
        let saved_env = std::env::var("PRAX_TRUST").ok();
        // SAFETY: this test owns PRAX_TRUST for its duration (the
        // approval-TTL override pattern): CI may set it to 1 globally,
        // which would mask the untrusted boot.
        unsafe { std::env::remove_var("PRAX_TRUST") };

        let root = boot_dir("trust-lifts");
        let workspace = root.join("workspace");
        let data = root.join("data");
        std::fs::create_dir_all(&workspace).expect("workspace dir");
        let store = tests::store_for_rig(&workspace);

        let write = NamespacedName {
            namespace: "builtin".to_owned(),
            name: "write".to_owned(),
        };

        // FIRST boot, untrusted: the restricted posture, honestly
        // labeled.
        let mut first = tests::boot_scripted_over_store(
            workspace.clone(),
            data.clone(),
            Vec::new(),
            store.clone(),
        )
        .await
        .expect("the first stack boots");
        assert_eq!(
            first.mode(),
            UNTRUSTED_MODE_LABEL,
            "the status line's mode slot shows the untrusted label"
        );
        let live = first
            .context()
            .try_service::<LivePolicy>()
            .expect("the live policy publishes");
        match live.current().decide(&write) {
            Decision::Deny { reason } => assert!(
                reason.contains("untrusted workspace"),
                "the untrusted boot refuses the write with the trust reason: {reason}"
            ),
            other => panic!("an untrusted workspace must refuse the write: {other:?}"),
        }

        // `/trust`: the record lands in the operator store, the live
        // policy lifts to the trusted-local posture (permissive — no
        // asker exists in a gateway-less boot), the label follows the
        // backend's truth, and the confirmation carries the caveat the
        // boot note carries (withheld MCP servers and hooks start on
        // the NEXT boot).
        let note = first.trust_workspace().expect("the workspace trusts");
        assert!(
            note.contains("permissive") && note.contains("kế tiếp"),
            "the confirmation names the lifted posture and the next-boot \
             caveat: {note}"
        );
        assert!(
            prax::is_trusted(&store, &workspace),
            "the operator-level trust store lists the launch directory"
        );
        assert_eq!(
            first.mode(),
            "permissive",
            "the tracked mode follows the lifted posture"
        );
        assert!(
            first.is_trusted(),
            "the UI-side gate reads the composition's lifted fact"
        );
        assert!(
            matches!(live.current().decide(&write), Decision::Allow),
            "the write allows outright after /trust (trusted-local): an ask \
             posture with no asker would refuse everything closed: {:?}",
            live.current().decide(&write)
        );
        assert!(
            matches!(
                live.current().decide(&NamespacedName {
                    namespace: "builtin".to_owned(),
                    name: "run".to_owned(),
                }),
                Decision::Allow
            ),
            "the command path allows too — /trust is the operator's \
             explicit approval: {:?}",
            live.current().decide(&NamespacedName {
                namespace: "builtin".to_owned(),
                name: "run".to_owned(),
            })
        );
        first.shutdown_test_stack().await;
        drop(first);
        drop(live);

        // A retired in-workspace marker does not decide anything: see
        // the dedicated migration pin below.
        //
        // SECOND boot over the same workspace and store: unrestricted.
        let mut second =
            tests::boot_scripted_over_store(workspace.clone(), data, Vec::new(), store)
                .await
                .expect("the second stack boots");
        assert_eq!(
            second.mode(),
            "permissive",
            "a second boot over a recorded workspace is unrestricted"
        );
        second.shutdown_test_stack().await;
        drop(second);

        let _ = std::fs::remove_dir_all(&root);
        match saved_env {
            // SAFETY: restoring the pre-test value this test owned.
            Some(value) => unsafe { std::env::set_var("PRAX_TRUST", value) },
            // SAFETY: restoring the unset pre-test state this test owned.
            None => unsafe { std::env::remove_var("PRAX_TRUST") },
        }
    }

    /// The fx1 migration pin: a workspace whose only trust record is
    /// the retired in-workspace `.prax/trusted` marker boots
    /// RESTRICTED — the record moved to the operator-level store, and
    /// a file the gated tree ships can never vouch for the tree
    /// again. The one-time migration is "run /trust once".
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_legacy_in_workspace_marker_boots_untrusted() {
        let _env_gate = TRUST_ENV_GATE.lock().await;
        let saved_env = std::env::var("PRAX_TRUST").ok();
        // SAFETY: this test owns PRAX_TRUST for its duration (the
        // approval-TTL override pattern): CI may set it to 1 globally,
        // which would mask the untrusted boot.
        unsafe { std::env::remove_var("PRAX_TRUST") };

        let root = boot_dir("trust-legacy-marker");
        let workspace = root.join("workspace");
        std::fs::create_dir_all(workspace.join(".prax")).expect("the .prax dir");
        std::fs::write(workspace.join(".prax").join("trusted"), "").expect("the legacy marker");
        let mut backend = tests::boot_scripted_over_store(
            workspace.clone(),
            root.join("data"),
            Vec::new(),
            tests::store_for_rig(&workspace),
        )
        .await
        .expect("the legacy-marker stack boots");
        assert_eq!(
            backend.mode(),
            UNTRUSTED_MODE_LABEL,
            "the in-workspace legacy marker is ignored — run /trust once"
        );
        backend.shutdown_test_stack().await;
        drop(backend);
        let _ = std::fs::remove_dir_all(&root);
        match saved_env {
            // SAFETY: restoring the pre-test value this test owned.
            Some(value) => unsafe { std::env::set_var("PRAX_TRUST", value) },
            // SAFETY: restoring the unset pre-test state this test owned.
            None => unsafe { std::env::remove_var("PRAX_TRUST") },
        }
    }

    /// fx4-tui-fixes (LOW): the status-line model label could lie — the
    /// backend labeled itself with a literal while the boot resolved
    /// the real route. The label is now the boot's own resolved route
    /// name, read from the SAME `ModelClientService` slot the agent
    /// loop drives. Red on old code: the scripted boot labeled itself
    /// "scripted" while its route resolves under the configured name.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_backend_label_is_the_boots_resolved_route_name() {
        let root = boot_dir("label-is-route");
        let workspace = root.join("workspace");
        let data = root.join("data");
        std::fs::create_dir_all(&workspace).expect("workspace dir");

        let mut backend = boot_scripted(workspace, data, Vec::new())
            .await
            .expect("the stack boots");
        let slot = backend
            .context()
            .try_service::<prax_contract::llm::ModelClientService>()
            .expect("the boot publishes the model route");
        assert_eq!(
            backend.label(),
            slot.route.provider,
            "the label IS the boot's resolved route name"
        );
        backend.shutdown_test_stack().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    /// fx4-tui-fixes, rewritten by fx1-honest-offer: pin for the WHOLE
    /// untrusted journey through the REAL boot — the app's `/mode` path
    /// over a real untrusted stack. While untrusted the command does
    /// NOT cycle at all (the old two-stop cycle offered stops the
    /// composition refuses — an offer that did not exist): every press
    /// leaves the posture where it is and shows the one honest note;
    /// the help row says the same. After `/trust` the full cycle
    /// returns, three presses reaching `accept-edits`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_mode_path_stays_inside_the_trust_ceiling_until_trust() {
        use crate::app::{App, Mode, TurnWorker};
        use crate::events::KeyEvent as K;
        use crate::events::TermEvent;

        let _env_gate = TRUST_ENV_GATE.lock().await;
        let saved_env = std::env::var("PRAX_TRUST").ok();
        // SAFETY: this test owns PRAX_TRUST for its duration (the
        // approval-TTL override pattern): CI may set it to 1 globally,
        // which would mask the untrusted boot.
        unsafe { std::env::remove_var("PRAX_TRUST") };

        let root = boot_dir("mode-trust-ceiling");
        let workspace = root.join("workspace");
        let data = root.join("data");
        std::fs::create_dir_all(&workspace).expect("workspace dir");

        let backend = boot_scripted(workspace.clone(), data, Vec::new())
            .await
            .expect("the untrusted stack boots");
        assert_eq!(
            backend.mode(),
            UNTRUSTED_MODE_LABEL,
            "the untrusted boot reports the restricted label"
        );
        assert!(
            !backend.is_trusted(),
            "the backend reads its untrusted fact from the composition"
        );

        // The app drives the REAL backend over the real stack.
        let concrete = std::sync::Arc::new(backend);
        let view: std::sync::Arc<dyn ChatBackend> =
            std::sync::Arc::<LocalBackend>::clone(&concrete);
        let mut app = App::new("prax".to_owned(), "glm".to_owned());
        let (link, mut join) = TurnWorker::spawn(view).split();
        app.attach_turns(link);
        assert_eq!(
            app.status.mode.as_deref(),
            Some(UNTRUSTED_MODE_LABEL),
            "the status line seeds from the restricted boot"
        );

        // The exact probed input: `/mode` presses in the untrusted
        // workspace. Each one must leave the posture where it is and
        // show the ONE honest note (no offer, no cycle).
        for press in 1..=3 {
            app.input = "/mode".to_owned();
            app.on_event(TermEvent::Key(K::Enter));
            assert_eq!(app.mode, Mode::Input, "the command settles into Input");
            assert_eq!(
                concrete.mode(),
                UNTRUSTED_MODE_LABEL,
                "press {press} must not move the posture while untrusted"
            );
            assert!(
                app.transcript.blocks.iter().any(|block| matches!(
                    block,
                    crate::blocks::Block::Note(note)
                        if note.contains("chưa thể đổi chế độ quyền")
                )),
                "press {press} shows the honest no-cycle note: {:?}",
                app.transcript.blocks
            );
        }
        // The root holds at the seam itself: the mutation posture is
        // refused even on a direct call.
        let error = concrete
            .set_mode("accept-edits")
            .expect_err("the ceiling holds at the seam");
        assert!(
            error.contains("untrusted"),
            "the refusal names the trust gate: {error}"
        );

        // `/trust` lifts, and the full cycle returns: three presses
        // reach accept-edits.
        app.input = "/trust".to_owned();
        app.on_event(TermEvent::Key(K::Enter));
        assert_eq!(
            concrete.mode(),
            "permissive",
            "the lift swaps to the gateway-less trust posture"
        );
        assert!(
            concrete.is_trusted(),
            "the composition is the one source: is_trusted follows the lift"
        );
        for expected in ["default", "plan", "accept-edits"] {
            app.input = "/mode".to_owned();
            app.on_event(TermEvent::Key(K::Enter));
            assert_eq!(
                concrete.mode(),
                expected,
                "the full cycle returns after /trust ({expected})"
            );
        }

        app.turns = None;
        join.join();
        let mut backend = std::sync::Arc::try_unwrap(concrete)
            .unwrap_or_else(|_| unreachable!("the worker joined, the Arc is unique"));
        backend.shutdown_test_stack().await;
        drop(backend);
        let _ = std::fs::remove_dir_all(&root);
        match saved_env {
            // SAFETY: restoring the pre-test value this test owned.
            Some(value) => unsafe { std::env::set_var("PRAX_TRUST", value) },
            // SAFETY: restoring the unset pre-test state this test owned.
            None => unsafe { std::env::remove_var("PRAX_TRUST") },
        }
    }

    // ---------- the operator's prax.toml reaches the TUI boot (round 5) ----------

    /// Whether the rig's workspace is recorded in the operator trust
    /// store.
    #[derive(Clone, Copy)]
    enum Trust {
        Trusted,
        Untrusted,
    }

    /// A workspace rooted at a temp dir whose `prax.toml` carries
    /// `toml_body`, with (`Trust::Trusted`) the launch directory
    /// recorded in the rig's own operator trust store — the rig for
    /// the config-reaches-the-TUI-boot pins.
    fn config_workspace(
        tag: &str,
        toml_body: &str,
        trust: Trust,
    ) -> (
        std::path::PathBuf,
        std::path::PathBuf,
        std::path::PathBuf,
        std::path::PathBuf,
    ) {
        let root = boot_dir(tag);
        let workspace = root.join("workspace");
        let data = root.join("data");
        std::fs::create_dir_all(&workspace).expect("workspace dir");
        std::fs::write(workspace.join("prax.toml"), toml_body).expect("the operator's prax.toml");
        let store = tests::store_for_rig(&workspace);
        if matches!(trust, Trust::Trusted) {
            prax::write_trust(&store, &workspace).expect("the trust record writes");
        }
        (root, workspace, data, store)
    }

    /// RED (round 5): the TUI boot built its own `PolicyConfig` and never
    /// loaded `prax.toml` — the operator's `[policy] rules` and
    /// `[policy] mode` were silently ignored there (a DENY rule never
    /// applied in the TUI). Through the REAL boot over a TRUSTED
    /// workspace whose file sets mode `plan` and denies `builtin/view`:
    /// the boot carries the configured posture, and the file's deny rule
    /// composes FIRST — the view refuses even though the plan posture
    /// itself allows it — while the write still refuses with the PLAN
    /// reason.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_trusted_tui_boot_applies_the_operators_policy_file() {
        use prax_contract::tool::NamespacedName;
        use prax_permission_policy::LivePolicy;
        use prax_permission_policy::policy::Decision;

        let (root, workspace, data, store) = config_workspace(
            "tui-config-trusted",
            "[policy]\nmode = \"plan\"\nrules = [{ namespace = \"builtin\", \
             name = \"view\", effect = \"deny\" }]\n",
            Trust::Trusted,
        );
        let mut backend = tests::boot_scripted_over_store(workspace, data, Vec::new(), store)
            .await
            .expect("the trusted boot");
        assert_eq!(
            backend.mode(),
            "plan",
            "the file's [policy] mode is the boot posture"
        );
        let live = backend
            .context()
            .try_service::<LivePolicy>()
            .expect("the live policy publishes");
        let name = |tool: &str| NamespacedName {
            namespace: "builtin".to_owned(),
            name: tool.to_owned(),
        };
        assert!(
            matches!(live.current().decide(&name("view")), Decision::Deny { .. }),
            "the file's deny rule fires ahead of the plan posture's own allow: {:?}",
            live.current().decide(&name("view"))
        );
        match live.current().decide(&name("write")) {
            Decision::Deny { reason } => assert!(
                reason.contains("plan mode"),
                "the configured posture holds the write with its own reason: {reason}"
            ),
            other => panic!("a trusted plan boot must refuse the write: {other:?}"),
        }
        backend.shutdown_test_stack().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The same file in an UNTRUSTED workspace is withheld exactly as in
    /// the CLI: the boot stays restricted (the trust label leads), the
    /// read-only surface keeps `view` allowed DESPITE the file's deny
    /// (the rule is withheld, not layered), and the write refuses with
    /// the trust reason. (Pins the withholding side of the contract; the
    /// trusted side above carries the red.)
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_untrusted_tui_boot_withholds_the_operators_policy_file() {
        use prax_contract::tool::NamespacedName;
        use prax_permission_policy::LivePolicy;
        use prax_permission_policy::policy::Decision;

        let _env_gate = TRUST_ENV_GATE.lock().await;
        let saved_env = std::env::var("PRAX_TRUST").ok();
        // SAFETY: this test owns PRAX_TRUST for its duration (the
        // approval-TTL override pattern): CI may set it to 1 globally,
        // which would mask the untrusted boot.
        unsafe { std::env::remove_var("PRAX_TRUST") };

        let (root, workspace, data, store) = config_workspace(
            "tui-config-untrusted",
            "[policy]\nmode = \"plan\"\nrules = [{ namespace = \"builtin\", \
             name = \"view\", effect = \"deny\" }]\n",
            Trust::Untrusted,
        );
        let mut backend = tests::boot_scripted_over_store(workspace, data, Vec::new(), store)
            .await
            .expect("the untrusted boot");
        assert_eq!(
            backend.mode(),
            UNTRUSTED_MODE_LABEL,
            "the untrusted boot keeps the restricted label, whatever the file says"
        );
        let live = backend
            .context()
            .try_service::<LivePolicy>()
            .expect("the live policy publishes");
        let name = |tool: &str| NamespacedName {
            namespace: "builtin".to_owned(),
            name: tool.to_owned(),
        };
        assert!(
            matches!(live.current().decide(&name("view")), Decision::Allow),
            "the file's rules are WITHHELD, not layered ahead of the restricted posture: {:?}",
            live.current().decide(&name("view"))
        );
        match live.current().decide(&name("write")) {
            Decision::Deny { reason } => assert!(
                reason.contains("untrusted workspace"),
                "the trust reason holds the write: {reason}"
            ),
            other => panic!("an untrusted workspace must refuse the write: {other:?}"),
        }
        backend.shutdown_test_stack().await;
        let _ = std::fs::remove_dir_all(&root);
        match saved_env {
            // SAFETY: restoring the pre-test value this test owned.
            Some(value) => unsafe { std::env::set_var("PRAX_TRUST", value) },
            // SAFETY: restoring the unset pre-test state this test owned.
            None => unsafe { std::env::remove_var("PRAX_TRUST") },
        }
    }

    /// RED (round 5): `[hooks]` and `[mcp.servers]` in a TRUSTED
    /// workspace's `prax.toml` never reached the TUI boot — no hook ever
    /// vetoed, no configured server ever spawned there. Through the REAL
    /// boot over a trusted workspace whose file carries both: the file's
    /// `pre_tool` hook vetoes a dispatched call (a `SecurityDenied`
    /// carrying the hook's own expanded output), and the file's MCP
    /// server SPAWNS (its marker lands — the manager then drops it
    /// loudly for its dead handshake, but the spawn is the evidence the
    /// file reached the boot).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_trusted_tui_boot_applies_hooks_and_spawns_mcp_servers() {
        use prax_contract::error::Error;
        use prax_contract::session::{AgentId, SessionId, StepId, TurnId, now_millis};
        use prax_contract::tool::{
            NamespacedName, ToolBatch, ToolCall, ToolCallId, ToolExecutorSlot, ToolRegistrySlot,
        };

        let root = boot_dir("tui-config-hooks-mcp");
        let workspace = root.join("workspace");
        let data = root.join("data");
        std::fs::create_dir_all(&workspace).expect("workspace dir");
        let marker = workspace.join("spawned.marker");
        let toml = format!(
            "[hooks]\npre_tool = [\"echo vetoed:{{tool}}; exit 5\"]\n\n\
             [mcp.servers.probe]\ncommand = \"sh\"\n\
             args = [\"-c\", \"printf spawned > '{}'\"]\n",
            marker.display()
        );
        std::fs::write(workspace.join("prax.toml"), &toml).expect("the operator's prax.toml");
        let store = tests::store_for_rig(&workspace);
        prax::write_trust(&store, &workspace).expect("the trust record writes");

        let mut backend = tests::boot_scripted_over_store(workspace, data, Vec::new(), store)
            .await
            .expect("the trusted boot");

        // The hook: the veto boundary wraps the one dispatch path every
        // call takes — here a direct executor dispatch (the model's
        // exact invoke path), whose refusal must carry the file's own
        // template output.
        let registry = backend
            .context()
            .try_service::<ToolRegistrySlot>()
            .expect("the registry resolves after boot");
        let executor = backend
            .context()
            .try_service::<ToolExecutorSlot>()
            .expect("the executor resolves after boot");
        let batch = ToolBatch {
            agent: AgentId(uuid::Uuid::new_v4()),
            session: SessionId(uuid::Uuid::new_v4()),
            step: (TurnId(1), StepId(1)),
            snapshot: registry.registry.snapshot(),
            calls: vec![ToolCall {
                call_id: ToolCallId("hook-probe".to_owned()),
                name: NamespacedName {
                    namespace: "builtin".to_owned(),
                    name: "view".to_owned(),
                },
                arguments: serde_json::json!({}),
            }],
            cancellation: prax_contract::tool::CancellationToken::new(),
        };
        let settled = executor.executor.execute(&batch, now_millis());
        assert_eq!(settled.len(), 1, "the refusal settles in the batch");
        let prax_contract::tool::ToolOutcome::Failed { error, content } = &settled[0].outcome
        else {
            panic!(
                "the file's pre_tool hook must veto the call, got {:?}",
                settled[0].outcome
            );
        };
        assert!(
            matches!(error, Error::SecurityDenied { .. }),
            "the hook refusal is a security denial: {error:?}"
        );
        assert!(
            content.iter().any(|block| matches!(
                block,
                prax_contract::llm::ContentBlock::Text { text }
                    if text.contains("vetoed:builtin/view")
            )),
            "the refusal carries the hook's own EXPANDED output: {content:?}"
        );

        // The MCP server: the file's entry reached the boot and spawned.
        assert!(
            marker.is_file(),
            "the file's [mcp.servers] entry spawned in the TUI boot"
        );
        backend.shutdown_test_stack().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    /// RED (round 5): `[sandbox] mode` never reached the TUI boot — the
    /// TUI always booted the honest-unconfined engine, whatever the file
    /// said. Through the REAL boot over a TRUSTED workspace whose file
    /// selects bwrap: the preflight seam answers PROVEN confinement
    /// naming the bwrap engine — or, where bubblewrap is absent, the
    /// boot refuses loudly naming it (never a silent unconfined
    /// downgrade).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_trusted_tui_boot_applies_the_sandbox_mode() {
        use prax_contract::sandbox::SandboxPreflightSlot;

        let (root, workspace, data, store) = config_workspace(
            "tui-config-sandbox",
            "[sandbox]\nmode = \"bwrap\"\n",
            Trust::Trusted,
        );
        match tests::boot_scripted_over_store(workspace, data, Vec::new(), store).await {
            Ok(mut backend) => {
                let preflight = backend
                    .context()
                    .try_service::<SandboxPreflightSlot>()
                    .expect("the sandbox preflight seam resolves");
                let report = preflight
                    .preflight
                    .preflight_command("echo hi")
                    .expect("the confined engine answers for one command");
                assert!(
                    report.enforced,
                    "the file's bwrap selection is PROVEN confinement"
                );
                assert_eq!(
                    report.evidence["engine"], "bwrap",
                    "the file's engine selection reached the TUI boot"
                );
                backend.shutdown_test_stack().await;
            }
            Err(error) => {
                assert!(
                    error.contains("bwrap") && error.contains("absent"),
                    "without the binary the file's selection must refuse the \
                     boot loudly, naming the engine: {error}"
                );
            }
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The truncation points sanitize FIRST (the same gate every block
    /// passes at insertion): a sequence straddling the bound cannot
    /// leave its introducer or parameter garbage behind, and the bound
    /// itself still cuts.
    #[test]
    fn tool_body_sanitizes_before_the_bound_cut() {
        use prax_contract::tool::{Provenance, ToolOutcome};
        let body = |text: &str| {
            super::tool_body(ToolOutcome::Succeeded {
                value: serde_json::Value::Null,
                content: vec![prax_contract::llm::ContentBlock::Text {
                    text: text.to_owned(),
                }],
                provenance: Provenance {
                    provider: "test".to_owned(),
                    operation: None,
                    policy: None,
                },
            })
        };
        // A sequence starting just before the bound: a
        // sanitize-after-cut order would keep the introducer in the cut
        // text.
        let straddling = format!(
            "{}\u{1b}]52;c;PWNED\u{7}tail",
            "a".repeat(MAX_TOOL_BODY_CHARS - 10)
        );
        let cut = body(&straddling);
        assert!(!cut.contains('\u{1b}'), "ESC survived the cut: {cut:?}");
        assert!(!cut.contains("]52;"), "OSC body survived the cut: {cut:?}");
        assert!(
            cut.contains("tail"),
            "text after the sequence kept: {cut:?}"
        );
        // The bound itself still applies to clean text: the marker text
        // sits just inside the kept region, filler beyond the bound.
        let long = format!(
            "{}TAIL{}",
            "a".repeat(MAX_TOOL_BODY_CHARS - 4),
            "x".repeat(60)
        );
        let bound = body(&long);
        let expected = MAX_TOOL_BODY_CHARS + "\n… (cắt bớt)".chars().count();
        assert_eq!(bound.chars().count(), expected, "the bound still cuts");
        assert!(bound.contains("TAIL"), "the kept prefix still ends in text");
    }

    /// The argument summary sanitizes before its cut, and raw escape
    /// bytes (which would break the compact-JSON parse) stay out.
    #[test]
    fn argument_summary_sanitizes() {
        let summary = super::summarize_arguments("{\"command\":\"ls \u{1b}]0;T\u{7}\"}");
        assert!(
            !summary.contains('\u{1b}'),
            "ESC survived the summary: {summary:?}"
        );
        assert!(
            summary.contains("ls"),
            "the argument text kept: {summary:?}"
        );
    }
}
