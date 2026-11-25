//! The turn-driver seam (`prax/agent-driver-factory`): run, resume, and
//! cancel one turn of an agent, and what the turn reports back.
//!
//! The frontends (the gateway, the TUI, the CLI) drive turns through
//! [`TurnDriver`] — never through the concrete driver of one particular
//! plugin — so a second driver implementation can serve a frontend
//! without touching it, and a change inside the driver plugin stays
//! there. The report, event, and error types live here because they
//! cross the seam.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use crate::llm::{LlmFailure, TokenUsage};
use crate::orchestration::ChildTurnRunner;
use crate::session::{AgentId, SessionId, TurnId};
use crate::tool::ToolCallId;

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
    /// The turn attempts' reported token usage, summed (prompt and
    /// completion over every completed attempt). `None` when the
    /// provider sent no usage at all — additive field: reports from
    /// before it existed read as `None` too.
    pub usage: Option<TokenUsage>,
}

/// What a running turn tells a live observer through
/// [`TurnDriver::run_turn_with_sink`], in landing order. A coarse
/// stream by design: whole tool calls and whole assistant messages,
/// never token deltas — the session's transient feed already carries
/// those for frontends that want them.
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
    /// A tool call has executed and its result was committed to the log
    /// — the moment a UI can settle the tool block's output view. Emitted
    /// once per settled call, right after the result's ledger append.
    ToolResult {
        /// The call that settled.
        call: ToolCallId,
        /// A bounded tail (the last ~2 KiB, cut at a character boundary)
        /// of the result's model-visible text; empty when the outcome
        /// carries no text.
        body_tail: String,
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

/// Why a turn did not complete.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum TurnError {
    /// The session store refused an append; `detail` is the store's own
    /// diagnostic.
    #[error("session store: {detail}")]
    Session {
        /// The diagnostic, in the store's own wording.
        detail: String,
    },
    /// The turn's execution infrastructure failed underneath it — a
    /// bridge runtime that could not be built, a panicked tool task, a
    /// blocking bridge used where it would deadlock. Nothing here is the
    /// session store's doing, so it is not reported as a store refusal.
    #[error("turn execution failed: {detail}")]
    Infrastructure {
        /// The diagnostic.
        detail: String,
    },
    /// The model stayed failing past the backoff budget.
    #[error("model kept failing after {attempts} attempts: {last}")]
    ModelExhausted {
        /// Attempts made.
        attempts: u32,
        /// The last failure.
        last: LlmFailure,
    },
    /// The model failed in a way retrying cannot fix.
    #[error("model failed: {0}")]
    ModelFatal(LlmFailure),
    /// A turn is already open in this session — the previous run crashed
    /// or was killed mid-turn, and its `turn/start` never closed. Starting
    /// another turn would nest open brackets and bury the crash. Refused
    /// before anything is admitted: the caller resumes the open turn with
    /// [`TurnDriver::resume`], which repairs and finishes it.
    #[error(
        "turn {turn:?} is still open in this session; resume it (TurnDriver::resume) instead of starting a new turn"
    )]
    TurnOpen {
        /// The turn that is still open.
        turn: TurnId,
    },
}

/// The turn-driver seam: frontends run, resume, and cancel an agent's
/// turns through this interface. The agent-loop plugin implements it
/// over its concrete driver and publishes it as a [`TurnDriverSlot`];
/// a frontend resolves the slot and names no driver crate.
pub trait TurnDriver: Send + Sync {
    /// Run one full turn for a user message: admit → steps → settle.
    ///
    /// # Errors
    ///
    /// [`TurnError::TurnOpen`] when the session already holds an open
    /// turn (nothing is admitted — resume it instead);
    /// [`TurnError::Session`] for a refused append; model failures as
    /// noted on [`TurnError`].
    fn run_turn<'a>(
        &'a self,
        agent: AgentId,
        session: &'a SessionId,
        user_text: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<TurnReport, TurnError>> + Send + 'a>>;

    /// [`run_turn`](Self::run_turn) with a live observer: every tool
    /// call and assistant text reaches `sink` AS IT LANDS (see
    /// [`TurnEvent`]). Same admission, same steps, same ledger — only
    /// the observations are added. The turn ends with a
    /// [`TurnEvent::Settled`] when it settles successfully; a turn that
    /// dies on a model failure ends on that error instead.
    ///
    /// # Errors
    ///
    /// Same as [`run_turn`](Self::run_turn).
    fn run_turn_with_sink<'a>(
        &'a self,
        agent: AgentId,
        session: &'a SessionId,
        user_text: &'a str,
        sink: &'a mut (dyn FnMut(TurnEvent) + Send),
    ) -> Pin<Box<dyn Future<Output = Result<TurnReport, TurnError>> + Send + 'a>>;

    /// Resume an open turn after a crash: close any dangling brackets
    /// deterministically, settle any tool calls the crash orphaned, then
    /// keep stepping. `None` when the session holds no open turn.
    ///
    /// # Errors
    ///
    /// Same as [`run_turn`](Self::run_turn).
    fn resume<'a>(
        &'a self,
        agent: AgentId,
        session: &'a SessionId,
    ) -> Pin<Box<dyn Future<Output = Result<Option<TurnReport>, TurnError>> + Send + 'a>>;

    /// Cancel the agent's in-flight turn(s): `true` when at least one
    /// turn was running and is now told to stop. The turn is settled by
    /// its own drive loop; this never writes the log. Between a turn's
    /// admission and its first step there is an unavoidable window in
    /// which a cancel answers `false` — the caller retries.
    fn cancel_turn(&self, agent: &AgentId) -> bool;
}

/// The publishable wrapper for a [`TurnDriver`] under the
/// `prax/agent-driver-factory` slot (a trait object cannot carry the
/// cordis `Service::NAME`; this newtype does). The driver plugin
/// publishes it once with both views of its driver: frontends resolve
/// it for [`driver`](Self::driver), the composition root hands
/// [`runner`](Self::runner) to orchestration — neither side names the
/// driver plugin.
pub struct TurnDriverSlot {
    /// The driver as frontends drive whole turns through it.
    pub driver: Arc<dyn TurnDriver>,
    /// The same driver as the CONTRACT child-turn seam — orchestration
    /// consumes THIS, never the concrete driver (audit V-09).
    pub runner: Arc<dyn ChildTurnRunner>,
}

impl std::fmt::Debug for TurnDriverSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TurnDriverSlot").finish_non_exhaustive()
    }
}

impl cordis_core::Service for TurnDriverSlot {
    const NAME: &'static str = <crate::service::AgentDriverFactory as cordis_core::Service>::NAME;
}

#[cfg(test)]
mod seam_tests {
    use super::*;

    /// One call the scripted driver observed, in order.
    #[derive(Debug, Clone, PartialEq, Eq)]
    enum Call {
        Run { text: String },
        Resume,
        Cancel,
    }

    /// A scripted driver: proves ANY type satisfying [`TurnDriver`]
    /// wraps into the publication slot and a consumer drives it through
    /// the trait alone — the consumer names no driver plugin. It starts
    /// with an open turn, refuses the first run on it, then settles
    /// every later one.
    struct ScriptedDriver {
        calls: std::sync::Mutex<Vec<Call>>,
        /// Set while the session "holds" an open turn; the first run
        /// refuses on it and clears it.
        open: std::sync::atomic::AtomicBool,
    }

    impl ScriptedDriver {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                calls: std::sync::Mutex::new(Vec::new()),
                open: std::sync::atomic::AtomicBool::new(true),
            })
        }

        fn record(&self, call: Call) {
            self.calls.lock().expect("call log lock").push(call);
        }

        fn settle(&self, text: &str) -> Result<TurnReport, TurnError> {
            self.record(Call::Run {
                text: text.to_owned(),
            });
            if self.open.swap(false, std::sync::atomic::Ordering::SeqCst) {
                return Err(TurnError::TurnOpen { turn: TurnId(7) });
            }
            Ok(TurnReport {
                turn: TurnId(8),
                steps: 1,
                final_text: format!("answered: {text}"),
                hit_step_limit: false,
                usage: None,
            })
        }
    }

    impl TurnDriver for ScriptedDriver {
        fn run_turn<'a>(
            &'a self,
            _agent: AgentId,
            _session: &'a SessionId,
            user_text: &'a str,
        ) -> Pin<Box<dyn Future<Output = Result<TurnReport, TurnError>> + Send + 'a>> {
            Box::pin(async move { self.settle(user_text) })
        }

        fn run_turn_with_sink<'a>(
            &'a self,
            _agent: AgentId,
            _session: &'a SessionId,
            user_text: &'a str,
            sink: &'a mut (dyn FnMut(TurnEvent) + Send),
        ) -> Pin<Box<dyn Future<Output = Result<TurnReport, TurnError>> + Send + 'a>> {
            Box::pin(async move {
                let outcome = self.settle(user_text);
                if outcome.is_ok() {
                    sink(TurnEvent::AssistantText {
                        text: user_text.to_owned(),
                    });
                    sink(TurnEvent::Settled);
                }
                outcome
            })
        }

        fn resume<'a>(
            &'a self,
            _agent: AgentId,
            _session: &'a SessionId,
        ) -> Pin<Box<dyn Future<Output = Result<Option<TurnReport>, TurnError>> + Send + 'a>>
        {
            Box::pin(async move {
                self.record(Call::Resume);
                Ok(None)
            })
        }

        fn cancel_turn(&self, _agent: &AgentId) -> bool {
            self.record(Call::Cancel);
            true
        }
    }

    /// No child turns in this rig — the slot needs a runner to publish.
    struct NoChildren;

    impl ChildTurnRunner for NoChildren {
        fn run_child_turn(
            &self,
            _agent: AgentId,
            _session: &SessionId,
            _task: &str,
            _limits: crate::orchestration::ChildTurnLimits,
        ) -> Result<crate::orchestration::ChildTurnReport, String> {
            Err("no child turns in the seam rig".to_owned())
        }
    }

    /// The consumer side of the seam: everything below resolves the
    /// slot and drives the turn through `dyn TurnDriver` — the
    /// self-heal a frontend performs on an open turn (resume, then run
    /// again) reads the contract error, never a driver plugin's type.
    #[tokio::test]
    async fn a_fake_driver_satisfies_the_seam_and_drives_through_the_slot() {
        // The rig keeps the typed fake for its assertions; the slot
        // itself carries only the trait object.
        let scripted = ScriptedDriver::new();
        let typed: Arc<ScriptedDriver> = Arc::clone(&scripted);
        let slot = TurnDriverSlot {
            driver: typed,
            runner: Arc::new(NoChildren),
        };
        let agent = AgentId(uuid::Uuid::new_v4());
        let session = SessionId(uuid::Uuid::new_v4());

        let outcome = slot.driver.run_turn(agent.clone(), &session, "ping").await;
        let Err(TurnError::TurnOpen { turn: TurnId(7) }) = outcome else {
            panic!("the open turn must surface as the contract error: {outcome:?}");
        };
        slot.driver
            .resume(agent.clone(), &session)
            .await
            .expect("resume repairs the open turn");
        let report = slot
            .driver
            .run_turn(agent.clone(), &session, "ping")
            .await
            .expect("the retried message runs as its own turn");
        assert_eq!(report.final_text, "answered: ping");

        let mut events = Vec::new();
        let report = slot
            .driver
            .run_turn_with_sink(agent.clone(), &session, "stream", &mut |event| {
                events.push(event);
            })
            .await
            .expect("the streaming entry settles too");
        assert_eq!(report.final_text, "answered: stream");
        assert_eq!(
            events,
            vec![
                TurnEvent::AssistantText {
                    text: "stream".to_owned()
                },
                TurnEvent::Settled,
            ],
            "the sink saw the landing order"
        );

        assert!(
            slot.driver.cancel_turn(&agent),
            "a running turn is told to stop through the seam"
        );
        assert_eq!(
            *scripted.calls.lock().expect("call log lock"),
            vec![
                Call::Run {
                    text: "ping".to_owned()
                },
                Call::Resume,
                Call::Run {
                    text: "ping".to_owned()
                },
                Call::Run {
                    text: "stream".to_owned()
                },
                Call::Cancel,
            ],
            "every call crossed the seam as made"
        );
        assert_eq!(
            <TurnDriverSlot as cordis_core::Service>::NAME,
            <crate::service::AgentDriverFactory as cordis_core::Service>::NAME,
            "the slot publishes under the catalogue's rendezvous name"
        );
    }
}
