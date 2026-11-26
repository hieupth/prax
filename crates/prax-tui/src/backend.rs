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
    /// the gate the `/mode` cycle reads: an untrusted workspace must
    /// never be OFFERED a mutation-allowing posture. The default is
    /// trusted: backends without a workspace-trust concept (test rigs,
    /// the scripted binary) run the full cycle, and the boot's own
    /// `ModeComposition` stays the real enforcement behind the seam.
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

    /// Trust this workspace (the `/trust` path): persist the
    /// `.prax/trusted` marker and lift the live policy through the
    /// boot's composition to the trust posture — `default` behind a
    /// gateway, the trusted-local posture in a gateway-less boot (the
    /// operator's explicit `/trust` IS the approval; an ask posture
    /// with no asker would refuse everything closed). The
    /// human-readable confirmation lands in the transcript as a note.
    /// The default refuses honestly: only a backend over a booted
    /// stack with a workspace root can trust one.
    ///
    /// # Errors
    ///
    /// No workspace root in this stack, the marker write refused
    /// (read-only root), or no live policy/composition to lift —
    /// human-readable, and nothing changed.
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
/// gateway, permissive policy unless the workspace is untrusted) and
/// drives turns through the driver.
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
    /// The boot's trust read, lifted by `/trust` — the fact the
    /// `/mode` cycle consults (an untrusted workspace is never offered
    /// a mutation-allowing posture). The boot's `ModeComposition` is
    /// the enforcement behind `set_mode`; this is the same fact for
    /// the UI's cycle choice, so the two cannot disagree: both flip
    /// together on `/trust`'s success. Atomic: the UI thread reads it
    /// while turns run — shared `&self`, interior mutability.
    trusted: std::sync::atomic::AtomicBool,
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
    /// under `data_dir`.
    ///
    /// # Errors
    ///
    /// Any boot failure, human-readable.
    pub async fn boot(
        workspace: std::path::PathBuf,
        data_dir: std::path::PathBuf,
    ) -> Result<Self, String> {
        Self::boot_inner(workspace, data_dir, None).await
    }

    /// The boot behind both entries: production resolves the real
    /// provider, the test rig scripts the model through the real stack
    /// (the boot.rs red-team rig's shape) so the driver, the session
    /// store, and the jsonl sink behave exactly as in production.
    ///
    /// # Errors
    ///
    /// Any boot failure, human-readable.
    async fn boot_inner(
        workspace: std::path::PathBuf,
        data_dir: std::path::PathBuf,
        model: Option<std::sync::Arc<dyn prax_contract::llm::ModelClient>>,
    ) -> Result<Self, String> {
        let config = prax::StackConfig {
            gateway: false,
            permissive: true,
            selector: false,
            workspace: workspace.clone(),
            data_dir,
            port: 0,
            token: None,
        };
        // The trust read decides the boot posture: a workspace without
        // the marker boots RESTRICTED (the shell stays read-only until
        // `/trust`), and the tracked mode label says so.
        let trusted = prax::workspace_trusted(&workspace);
        let builder = prax::BootStackBuilder::new(config).with_policy_config(prax::PolicyConfig {
            trusted,
            ..prax::PolicyConfig::default()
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
            // The TUI boot is the headless posture (`permissive: true`)
            // — unless the workspace is untrusted, in which case the
            // boot's policy is RESTRICTED and the tracked name says so
            // until `/trust` swaps to `default`. `/mode` keeps the name
            // current after every switch.
            mode_name: std::sync::Mutex::new(if trusted {
                "permissive".to_owned()
            } else {
                UNTRUSTED_MODE_LABEL.to_owned()
            }),
            trusted: std::sync::atomic::AtomicBool::new(trusted),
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
            trusted: std::sync::atomic::AtomicBool::new(true),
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
        self.trusted.load(std::sync::atomic::Ordering::SeqCst)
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
        // The composed lift: the boot's mode composition swaps the live
        // policy to the trust posture (default behind a gateway,
        // trusted-local permissive in this gateway-less boot) and the
        // marker write second is the commit point: once it lands, every
        // NEXT boot reads the workspace as trusted. A failed write is
        // the operator's visible error.
        let posture = prax::trust_session(&self.ctx, &self.workspace)?;
        posture.clone_into(&mut self.mode_name.lock().expect("mode-name lock poisoned"));
        // Same fact, UI side: the `/mode` cycle reads this to return the
        // full offer. It flips exactly when the composition's gate
        // lifts — the swap above is that commit.
        self.trusted
            .store(true, std::sync::atomic::Ordering::SeqCst);
        Ok(format!(
            "đã tin cậy workspace này — chế độ quyền: {posture}"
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
    let compact = match serde_json::from_str::<serde_json::Value>(raw) {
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
        AssembledAttempt, ContentBlock, FinishReason, ModelClient, ModelRoute,
    };
    use prax_contract::orchestration::ChildTurnRunner;
    use prax_contract::prompt::SystemPrompt;
    use prax_contract::session::{
        CompactionError, CompactionId, Compactor, SessionHandle, SessionStore,
    };
    use prax_contract::tool::{ToolExecutor, ToolRegistry};
    use prax_durable_react_agent_loop::driver::{BackoffPolicy, ReactDriver};
    use prax_sessions::core::{InMemorySink, SessionCore};
    use prax_tools::executor::ToolExecutorService;
    use prax_tools::registry::ToolRegistryService;

    use super::{ChatBackend, LocalBackend, StreamEvent, UNTRUSTED_MODE_LABEL};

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
    /// boot.rs red-team rig's shape. Everything else (driver, session
    /// store, jsonl sink, compaction plugin) is production wiring, so
    /// the reopen path under test behaves exactly as it will in the
    /// binary.
    pub(super) async fn boot_scripted(
        workspace: std::path::PathBuf,
        data_dir: std::path::PathBuf,
        responses: Vec<Result<AssembledAttempt, prax_contract::llm::LlmFailure>>,
    ) -> Result<LocalBackend, String> {
        let config = prax::StackConfig {
            gateway: false,
            permissive: true,
            selector: false,
            workspace: workspace.clone(),
            data_dir,
            port: 0,
            token: None,
        };
        // The production boot_inner wiring: the trust read decides the
        // posture and the tracked label.
        let trusted = prax::workspace_trusted(&workspace);
        let model: Arc<dyn prax_contract::llm::ModelClient> = Arc::new(ScriptedModel {
            responses: Mutex::new(responses),
        });
        let stack = prax::BootStackBuilder::new(config)
            .with_policy_config(prax::PolicyConfig {
                trusted,
                ..prax::PolicyConfig::default()
            })
            .model_client(model)
            .build()
            .await?;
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
        let label = super::route_label(&stack.ctx);
        Ok(LocalBackend {
            conversation: std::sync::Mutex::new(None),
            ctx: stack.ctx,
            workspace,
            driver,
            agents: std::sync::Arc::clone(&agents.registry),
            sessions: std::sync::Arc::clone(&sessions.store),
            mode_name: std::sync::Mutex::new(if trusted {
                "permissive".to_owned()
            } else {
                UNTRUSTED_MODE_LABEL.to_owned()
            }),
            trusted: std::sync::atomic::AtomicBool::new(trusted),
            host: Some(stack.host),
            label,
        })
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

    /// RED (pd6-trust, updated by fx1-trust-policy-sec): an untrusted
    /// workspace booted permissive and the TUI had no way to trust it.
    /// The journey, end to end over real boots: an untrusted workspace's
    /// backend reports the restricted label and its live policy refuses
    /// a write with the trust reason; `/trust` (the backend seam)
    /// persists the marker and lifts the live policy to the
    /// TRUSTED-LOCAL posture — gateway-less, so there is no asker behind
    /// the ask postures; the write and the command path ALLOW outright
    /// (an ask with no decider refuses closed, so lifting to `default`
    /// here would leave the stack unable to act). A SECOND boot over the
    /// same workspace reads the marker and is unrestricted again.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn trust_persists_the_marker_and_lifts_the_restriction() {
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

        let write = NamespacedName {
            namespace: "builtin".to_owned(),
            name: "write".to_owned(),
        };

        // FIRST boot, untrusted: the restricted posture, honestly
        // labeled.
        let mut first = boot_scripted(workspace.clone(), data.clone(), Vec::new())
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

        // `/trust`: the marker persists, the live policy lifts to the
        // trusted-local posture (permissive — no asker exists in a
        // gateway-less boot), the label follows the backend's truth.
        let note = first.trust_workspace().expect("the workspace trusts");
        assert!(
            note.contains("permissive"),
            "the confirmation names the lifted posture: {note}"
        );
        assert!(
            workspace.join(".prax").join("trusted").is_file(),
            "the trust marker persists on disk"
        );
        assert_eq!(
            first.mode(),
            "permissive",
            "the tracked mode follows the lifted posture"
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
        assert!(
            prax::workspace_trusted(&workspace),
            "the marker is what a boot reads back"
        );
        first.shutdown_test_stack().await;
        drop(first);
        drop(live);

        // SECOND boot over the same workspace: unrestricted.
        let mut second = LocalBackend::boot(workspace.clone(), data)
            .await
            .expect("the second stack boots");
        assert_eq!(
            second.mode(),
            "permissive",
            "a second boot over a trusted workspace is unrestricted"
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

    /// fx4-tui-fixes (MED): pin for the WHOLE untrusted journey through
    /// the REAL boot — the app's `/mode` path over a real untrusted
    /// stack. The boot's `ModeComposition` (the root) refuses every
    /// switch until `/trust`; the app's restricted cycle never offers a
    /// mutation-allowing posture in the first place; after `/trust` the
    /// full cycle returns, three presses reaching `accept-edits`. (The
    /// root refusal landed with the trust composition — this pins it at
    /// the TUI seam; the UI-layer red lives in app.rs, on the
    /// composition-less rig.)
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

        // The exact bypass input: three `/mode` presses in the
        // untrusted workspace. Every press must leave the posture where
        // it is and explain the ceiling.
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
                    crate::blocks::Block::Note(note) if note.contains("untrusted")
                )),
                "press {press} explains the ceiling in a note: {:?}",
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
}
