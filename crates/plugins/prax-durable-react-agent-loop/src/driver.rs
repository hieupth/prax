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
pub use turn_loop::{BackoffPolicy, MAX_STEPS_PER_TURN};

/// Seams defined in the CONTRACT layer (plugins must never depend on
/// plugins), re-exported so the driver's public API keeps its names.
pub use prax_contract::llm::{AssembledAttempt, ModelClient};
pub use prax_contract::tool::StepSelector;

use std::sync::Arc;

use prax_contract::llm::ModelRoute;
use prax_contract::prompt::SystemPrompt;
use prax_contract::session::{AgentId, SessionId, TurnId};
use prax_contract::tool::{CancellationToken, ToolExecutor, ToolRegistry};
use prax_sessions::core::{SessionCore, SessionError};

/// What one finished turn looks like to the caller.
#[derive(Debug, Clone, PartialEq)]
pub struct TurnReport {
    /// The turn that just completed.
    pub turn: TurnId,
    /// How many steps it took.
    pub steps: usize,
    /// The final assistant text ("" when the turn ended without one).
    pub final_text: String,
    /// True when the step budget ended the turn (not a natural stop) —
    /// delegation maps this to a step-limit stop, not "completed".
    pub hit_step_limit: bool,
}

/// What a running turn tells a live observer through
/// `ReactDriver::run_turn_with_sink`, in landing order. A
/// coarse stream by design: whole tool calls and whole assistant
/// messages, never token deltas — the session's transient feed already
/// carries those for frontends that want them.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum TurnEvent {
    /// A model-issued tool call has been LEDGERED and is about to
    /// execute — the moment a UI should show the tool block (mid-turn,
    /// not after settlement).
    ToolCall {
        /// The tool name as the model issued it (e.g. `builtin/run`).
        name: String,
        /// A bounded one-line summary of the call's arguments (compact
        /// JSON when they parse, trimmed raw text otherwise).
        summary: String,
    },
    /// An assistant message carrying text has been committed to the
    /// log (the terminal answer, or text spoken alongside tool calls).
    AssistantText {
        /// The message's text (its text blocks joined).
        text: String,
    },
    /// The turn settled — the last event of a successful turn. A turn
    /// that dies on a model failure ends on the error instead; no
    /// `Settled` is emitted.
    Settled,
}

/// The optional live-event sink threaded through the internal drive
/// path: `None` is the plain `run_turn` path, where every emission is
/// a no-op. `Send` because the drive future crosses threads (a spawned
/// turn) with the sink on board. Private vocabulary shared by the
/// driver's subjects.
type TurnSink<'a> = Option<&'a mut (dyn FnMut(TurnEvent) + Send)>;

/// Emit one event into the live sink, when one is attached.
pub(super) fn emit_turn_event(sink: &mut TurnSink<'_>, event: TurnEvent) {
    if let Some(sink) = sink {
        sink(event);
    }
}

/// Driver failure.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum DriverError {
    /// The session store refused an append.
    #[error("session store: {0}")]
    Session(#[from] SessionError),
    /// The model stayed failing past the backoff budget.
    #[error("model kept failing after {attempts} attempts: {last}")]
    ModelExhausted {
        /// Attempts made.
        attempts: u32,
        /// The last failure.
        last: prax_contract::llm::LlmFailure,
    },
    /// The model failed in a way retrying cannot fix.
    #[error("model failed: {0}")]
    ModelFatal(prax_contract::llm::LlmFailure),
    /// A turn is already open in this session — the previous run crashed
    /// or was killed mid-turn, and its `turn/start` never closed. Starting
    /// another turn would nest open brackets and bury the crash. Refused
    /// before anything is admitted: the caller resumes the open turn with
    /// [`ReactDriver::resume`], which repairs and finishes it.
    #[error(
        "turn {turn:?} is still open in this session; resume it (ReactDriver::resume) instead of starting a new turn"
    )]
    TurnOpen {
        /// The turn that is still open.
        turn: TurnId,
    },
}

/// The durable `ReAct` driver (`prax/agent-driver` service payload).
/// Its tool and prompt dependencies arrive as the CONTRACT seams
/// ([`ToolRegistry`], [`ToolExecutor`], [`SystemPrompt`]) — the loop
/// names no plugin crate; the assembling plugin resolves the slots.
pub struct ReactDriver {
    sessions: Arc<SessionCore>,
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
    /// Optional per-step tool selector (None = the full set always —
    /// the version-A behavior, byte-identical requests).
    step_selector: Option<std::sync::Arc<dyn StepSelector>>,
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
    /// Assemble the driver over its services: the session store
    /// (concrete — the handle machinery is still session-plugin-owned)
    /// plus the contract seams for registry, executor, prompt, model.
    #[must_use]
    pub fn new(
        sessions: Arc<SessionCore>,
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
            step_selector: None,
            cancellations: std::sync::Mutex::new(std::collections::BTreeMap::new()),
        }
    }

    /// Mount the per-step selector (version B). Unmounted, every step
    /// advertises the full toolset — the frozen version-A behavior.
    #[must_use]
    pub fn with_step_selector(mut self, selector: std::sync::Arc<dyn StepSelector>) -> Self {
        self.step_selector = Some(selector);
        self
    }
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
    ) -> Result<prax_contract::orchestration::ChildTurnReport, String> {
        self.run_turn_blocking(agent, session, task)
            .map(|report| prax_contract::orchestration::ChildTurnReport {
                final_text: report.final_text,
                hit_step_limit: report.hit_step_limit,
            })
            .map_err(|error| error.to_string())
    }
}
