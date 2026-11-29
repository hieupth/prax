//! The durable `ReAct` driver: one turn from user message to settled
//! answer, resumable from the log.
//!
//! One driver, three subjects (all re-exported here so every
//! `driver::…` path keeps compiling):
//!
//! - [`projection`] — session-event reading: admission, turn
//!   numbering, open-bracket questions
//! - [`settle`] — tool-step settlement and the outcome mappings that
//!   close the log's brackets (model death, cancel, natural stop)
//! - [`turn_loop`] — the step loop, resume, the blocking bridge, the
//!   cancel plumbing, and the run-keeper

mod projection;
mod settle;
mod turn_loop;

pub use settle::parse_tool_name;
pub use turn_loop::{BackoffPolicy, MAX_STEPS_PER_TURN, TRANSIENT_MAX_ATTEMPTS};

/// Seams defined in the CONTRACT layer (plugins must never depend on
/// plugins), re-exported so the driver's public API keeps its names.
pub use prax_contract::llm::{AssembledAttempt, ModelClient};
pub use prax_contract::turn::TurnError as DriverError;
pub use prax_contract::turn::{TurnEvent, TurnReport};

use std::sync::Arc;

use prax_contract::auth::{PrincipalId, WorkspaceId};
use prax_contract::llm::ModelRoute;
use prax_contract::prompt::{SkillSummary, SystemPrompt};
use prax_contract::session::{AgentId, SessionId};
use prax_contract::session::{SessionError, SessionStore};
use prax_contract::tool::{CancellationToken, ToolExecutor, ToolRegistry};
use prax_contract::turn::TurnDriver;

/// The identity a turn's prompt presents: the principal the stack serves
/// and the workspace the agent works in. The composition root wires the
/// real values via [`ReactDriver::with_identity`]; unwired, the prompt
/// renders `unknown` — honest about not knowing — rather than a
/// plausible-looking fake.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptIdentity {
    /// The principal the stack serves.
    pub principal: PrincipalId,
    /// The workspace the agent works in.
    pub workspace: WorkspaceId,
}

impl Default for PromptIdentity {
    fn default() -> Self {
        Self {
            principal: PrincipalId("unknown".to_owned()),
            workspace: WorkspaceId("unknown".to_owned()),
        }
    }
}

/// The optional live-event sink threaded through the internal drive
/// path: `None` is the plain `run_turn` path, where every emission is
/// a no-op. `Send` because the drive future crosses threads (a spawned
/// turn) with the sink on board. Private vocabulary shared by the
/// driver's subjects.
type TurnSink<'a> = Option<&'a mut (dyn FnMut(TurnEvent) + Send)>;

/// Live source of the skill catalogue summary, consulted at EVERY
/// `step_request` so a freshly rescanned catalogue reaches the NEXT
/// request. The composition root adapts the catalogue plugin here
/// (rescan + `summaries()`); the loop itself never names it.
pub type SkillSummarySource = std::sync::Arc<dyn Fn() -> Vec<SkillSummary> + Send + Sync>;

/// Live source of the boot's workspace-trust fact, consulted at EVERY
/// `step_request` so the file-derived prompt inputs (workspace
/// instructions, the skill catalogue) apply only while the workspace
/// is trusted — and appear from the FIRST step after a mid-session
/// `/trust`. The composition root adapts the boot's `ModeComposition`
/// trust flag here; the loop never names it.
pub type PromptTrustSource = std::sync::Arc<dyn Fn() -> bool + Send + Sync>;

/// Emit one event into the live sink, when one is attached.
pub(super) fn emit_turn_event(sink: &mut TurnSink<'_>, event: TurnEvent) {
    if let Some(sink) = sink {
        sink(event);
    }
}

/// Fold a session-store refusal into the contract's turn error. The
/// contract cannot name the session plugin's error type, so the store's
/// own wording travels as the diagnostic.
pub(super) fn session_failure(error: &SessionError) -> DriverError {
    DriverError::Session {
        detail: error.to_string(),
    }
}

/// The durable `ReAct` driver (`prax/agent-driver-factory` service
/// payload, published as the contract [`TurnDriver`]).
/// Its tool and prompt dependencies arrive as the CONTRACT seams
/// ([`ToolRegistry`], [`ToolExecutor`], [`SystemPrompt`]) — the loop
/// names no plugin crate; the assembling plugin resolves the slots.
pub struct ReactDriver {
    sessions: Arc<dyn SessionStore>,
    registry: Arc<dyn ToolRegistry>,
    executor: Arc<dyn ToolExecutor>,
    prompt: Arc<dyn SystemPrompt>,
    model: Arc<dyn ModelClient>,
    route: ModelRoute,
    /// One writer per SESSION — the single-writer rule scopes to one
    /// event log. A process-wide lock would deadlock delegation: a
    /// parent turn (holding its session's lock) spawns a child turn on
    /// a different session through this same driver.
    turn_locks: std::sync::Mutex<
        std::collections::BTreeMap<uuid::Uuid, std::sync::Arc<tokio::sync::Mutex<()>>>,
    >,
    backoff: BackoffPolicy,
    /// The identity every step's prompt presents (real values wired by
    /// the composition root; `unknown` until then).
    identity: PromptIdentity,
    /// In-flight turns by agent: `cancel_turn` flips the agent's
    /// tokens, the drive loops observe them at step boundaries and
    /// between streamed chunks (CC-F-08 server side). A token exists
    /// ONLY while its turn runs — a Drop guard removes it on every
    /// exit, so a cancel between turns answers honestly `false`. A Vec
    /// because a queued turn co-exists with the running one (same
    /// agent, serialized by the session lock); cancelling stops ALL of
    /// them — the user's intent is to stop the agent, not one turn of
    /// several.
    cancellations: std::sync::Mutex<std::collections::BTreeMap<uuid::Uuid, Vec<CancellationToken>>>,
    /// The live skill-catalogue source (see [`SkillSummarySource`]);
    /// `None` = unwired, and then no skill section ever renders.
    available_skills: Option<SkillSummarySource>,
    /// The live trust fact (see [`PromptTrustSource`]); `None` =
    /// unwired — rigs keep the pre-trust-gate behavior and every
    /// file-derived prompt input applies.
    prompt_trust: Option<PromptTrustSource>,
    /// The workspace instructions file, read ONCE per driver at the
    /// first TRUSTED `step_request` and cached; `None` = no file
    /// found, no block. Lazy because the real workspace path arrives
    /// through `with_identity`, which runs after `new` — and the gate
    /// consults it only while trusted, so an untrusted session reads
    /// nothing from the workspace at all.
    workspace_instructions: std::sync::OnceLock<Option<String>>,
    /// The Cordis context the turn boundary resolves the OPTIONAL
    /// post-turn compactor through (`prax/compactor`, the contract
    /// [`CompactorSlot`]). Resolved at the boundary, not here — a
    /// compaction plugin that applies after the loop still resolves.
    /// `None` = a rig built by hand (`new` alone): the turn boundary
    /// never consults a compactor and behaves exactly as before.
    context: Option<cordis_core::Context>,
}

impl std::fmt::Debug for ReactDriver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReactDriver")
            .field("route", &self.route)
            .field("backoff", &self.backoff)
            .finish_non_exhaustive()
    }
}

impl ReactDriver {
    /// Assemble the driver over its services: the session store plus
    /// registry, executor, prompt, and model, every one through its
    /// contract seam.
    #[must_use]
    pub fn new(
        sessions: Arc<dyn SessionStore>,
        registry: Arc<dyn ToolRegistry>,
        executor: Arc<dyn ToolExecutor>,
        prompt: Arc<dyn SystemPrompt>,
        model: Arc<dyn ModelClient>,
        route: ModelRoute,
        backoff: BackoffPolicy,
    ) -> Self {
        Self {
            sessions,
            registry,
            executor,
            prompt,
            model,
            route,
            turn_locks: std::sync::Mutex::new(std::collections::BTreeMap::new()),
            backoff,
            identity: PromptIdentity::default(),
            cancellations: std::sync::Mutex::new(std::collections::BTreeMap::new()),
            available_skills: None,
            prompt_trust: None,
            workspace_instructions: std::sync::OnceLock::new(),
            context: None,
        }
    }

    /// Wire the REAL identity the turn's prompt presents — the
    /// principal the stack serves and the workspace the agent works in.
    /// Every production composition root calls this; the `unknown`
    /// default is for rigs that assert nothing about identity.
    #[must_use]
    pub fn with_identity(mut self, principal: PrincipalId, workspace: WorkspaceId) -> Self {
        self.identity = PromptIdentity {
            principal,
            workspace,
        };
        self
    }

    /// Wire the live skill-catalogue source the prompt seam carries
    /// (the composition root adapts the catalogue plugin: rescan, then
    /// `summaries()`). Unwired, the model never sees a skill section.
    #[must_use]
    pub fn with_available_skills(mut self, source: SkillSummarySource) -> Self {
        self.available_skills = Some(source);
        self
    }

    /// Wire the live trust fact the prompt inputs gate on (the
    /// composition root adapts the boot's `ModeComposition` trust
    /// flag). Unwired, the file-derived prompt inputs apply as they
    /// always did — the test rigs' behavior.
    #[must_use]
    pub fn with_prompt_trust(mut self, source: PromptTrustSource) -> Self {
        self.prompt_trust = Some(source);
        self
    }

    /// Wire the Cordis context the turn boundary resolves the OPTIONAL
    /// post-turn compactor through. The assembling plugin passes its
    /// own apply context; hand-built rigs skip this and keep the
    /// pre-compaction behavior at the boundary — no slot lookup, no
    /// marker, no note.
    #[must_use]
    pub fn with_context(mut self, context: cordis_core::Context) -> Self {
        self.context = Some(context);
        self
    }
}

/// The byte cap of a progress note's spoken-text tail: a note is a
/// compact progress line, never a transcript.
const CHILD_NOTE_TAIL_BYTES: usize = 200;

/// Fold a blocking-bridge turn outcome into the child-turn seam's
/// report-or-diagnostic shape.
fn child_turn_report(
    outcome: Result<TurnReport, DriverError>,
) -> Result<prax_contract::orchestration::ChildTurnReport, String> {
    outcome
        .map(|report| prax_contract::orchestration::ChildTurnReport {
            final_text: report.final_text,
            hit_step_limit: report.hit_step_limit,
        })
        .map_err(|error| error.to_string())
}

/// The driver as a CHILD-TURN runner: orchestration drives delegation
/// through this CONTRACT seam, never through the concrete driver (audit
/// V-09). `run_turn_blocking` already blocks (a current-thread runtime
/// under `block_in_place`), which is exactly the sync contract here.
impl prax_contract::orchestration::ChildTurnRunner for ReactDriver {
    fn run_child_turn(
        &self,
        agent: AgentId,
        session: &SessionId,
        task: &str,
        limits: prax_contract::orchestration::ChildTurnLimits,
    ) -> Result<prax_contract::orchestration::ChildTurnReport, String> {
        child_turn_report(self.run_turn_blocking_with_limits(agent, session, task, limits))
    }

    fn run_child_turn_with_progress(
        &self,
        agent: AgentId,
        session: &SessionId,
        task: &str,
        limits: prax_contract::orchestration::ChildTurnLimits,
        progress: &mut (dyn FnMut(String) + Send),
    ) -> Result<prax_contract::orchestration::ChildTurnReport, String> {
        // The live stream becomes compact `con:` notes — spoken text and
        // calls about to execute; the settled result, the settle marker,
        // and anything the `#[non_exhaustive]` event set adds later
        // change nothing a delegating parent needs mid-flight.
        let mut forward = |event: TurnEvent| {
            let note = match event {
                TurnEvent::AssistantText { text } => {
                    format!(
                        "con: {}",
                        settle::char_safe_tail(&text, CHILD_NOTE_TAIL_BYTES)
                    )
                }
                TurnEvent::ToolCall { name, .. } => format!("con tool: {name}"),
                _ => return,
            };
            progress(note);
        };
        child_turn_report(self.run_turn_blocking_on(
            agent,
            session,
            task,
            limits,
            Some(&mut forward),
        ))
    }
}

/// The driver as the FRONTEND seam: the gateway, the TUI, and the CLI
/// drive turns through this CONTRACT trait, never through the concrete
/// driver — every method forwards to the inherent one above.
impl TurnDriver for ReactDriver {
    fn run_turn<'a>(
        &'a self,
        agent: AgentId,
        session: &'a SessionId,
        user_text: &'a str,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<TurnReport, DriverError>> + Send + 'a>,
    > {
        Box::pin(ReactDriver::run_turn(self, agent, session, user_text))
    }

    fn run_turn_with_sink<'a>(
        &'a self,
        agent: AgentId,
        session: &'a SessionId,
        user_text: &'a str,
        sink: &'a mut (dyn FnMut(TurnEvent) + Send),
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<TurnReport, DriverError>> + Send + 'a>,
    > {
        Box::pin(ReactDriver::run_turn_with_sink(
            self, agent, session, user_text, sink,
        ))
    }

    fn resume<'a>(
        &'a self,
        agent: AgentId,
        session: &'a SessionId,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Option<TurnReport>, DriverError>> + Send + 'a>,
    > {
        Box::pin(ReactDriver::resume(self, agent, session))
    }

    fn cancel_turn(&self, agent: &AgentId) -> bool {
        ReactDriver::cancel_turn(self, agent)
    }
}
