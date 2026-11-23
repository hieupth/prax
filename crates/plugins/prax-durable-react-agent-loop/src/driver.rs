//! The durable `ReAct` driver: one turn from user message to settled
//! answer, resumable from the log.

use std::sync::Arc;
use std::time::Duration;

use prax_contract::error::{Error, SafeString};
use prax_contract::llm::{
    ContentBlock, FailureKind, FinishReason, LlmRequest, ModelRoute, ProviderRequestId,
    RequestMessage,
};
use prax_contract::prompt::{PromptRequest, SystemPrompt};
use prax_contract::session::{
    AgentId, AssistantSurface, DerivedSurface, SessionEventData, SessionId, StepId, SurfaceOp,
    TurnEndReason, TurnId,
};
use prax_contract::tool::{
    CancellationToken, NamespacedName, SettledCall, ToolBatch, ToolCallId, ToolExecutor,
    ToolOutcome, ToolRegistry,
};
use prax_sessions::core::{SessionCore, SessionError, SessionHandle, now_millis};

/// How the run-keeper paces retries: exponential from `base`, capped at
/// `ceiling`, always respecting a server `retry_after` that is larger.
#[derive(Debug, Clone)]
pub struct BackoffPolicy {
    /// First wait.
    pub base: Duration,
    /// Largest wait.
    pub ceiling: Duration,
    /// Give up after this many attempts of one step (surfaces the error).
    pub max_attempts: u32,
}

impl Default for BackoffPolicy {
    fn default() -> Self {
        Self {
            base: Duration::from_millis(500),
            ceiling: Duration::from_secs(60),
            max_attempts: 8,
        }
    }
}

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
}

/// A hard stop so one runaway turn cannot loop the model forever.
pub const MAX_STEPS_PER_TURN: usize = 32;

/// How one model step can fail: a real model outcome, or the turn's
/// cancellation token firing mid-flight. Private vocabulary — the
/// public [`DriverError`] stays about the model; a cancel is not an
/// error, it is a settle reason (CC-B-13).
enum StepFailure {
    Model(DriverError),
    Cancelled,
}

/// Removes this turn's cancellation token from the registry when the
/// turn ends — every exit path, panic included. Without it the registry
/// would keep a stale "cancellable" and [`ReactDriver::cancel_turn`]
/// would answer `true` for a turn that no longer runs.
struct CancelRegistration<'a> {
    registry: &'a std::sync::Mutex<std::collections::BTreeMap<uuid::Uuid, Vec<CancellationToken>>>,
    agent: AgentId,
    token: CancellationToken,
}

impl Drop for CancelRegistration<'_> {
    fn drop(&mut self) {
        // Remove exactly THIS turn's token — a queued sibling turn for
        // the same agent keeps its own entry cancellable.
        if let Some(tokens) = self
            .registry
            .lock()
            .expect("cancel registry lock poisoned")
            .get_mut(&self.agent.0)
        {
            tokens.retain(|token| token != &self.token);
        }
    }
}

/// Seams defined in the CONTRACT layer (plugins must never depend on
/// plugins), re-exported so the driver's public API keeps its names.
pub use prax_contract::llm::{AssembledAttempt, ModelClient};
pub use prax_contract::tool::StepSelector;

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

    /// Cancel the agent's in-flight turn(s): `true` when at least one
    /// turn was running and every one of its tokens now reads cancelled
    /// (a queued sibling turn stops with the running one — the intent
    /// is to stop the agent). The turn is settled BY ITS OWN DRIVE LOOP
    /// — it commits `turn/end{reason:interrupted}` (brackets closed,
    /// any pending approval denied through the asker's normal path);
    /// this method never writes the log (the one-writer rule stays
    /// intact). Between admission and the turn's first step there is an
    /// unavoidable registration window: a cancel landing inside it
    /// returns `false` — the caller retries.
    ///
    /// # Panics
    ///
    /// Panics if the cancellation registry lock is poisoned.
    pub fn cancel_turn(&self, agent: &AgentId) -> bool {
        let tokens = self
            .cancellations
            .lock()
            .expect("cancel registry lock poisoned")
            .remove(&agent.0);
        match tokens {
            Some(tokens) if !tokens.is_empty() => {
                for token in tokens {
                    token.cancel();
                }
                true
            }
            _ => false,
        }
    }

    /// Mount the per-step selector (version B). Unmounted, every step
    /// advertises the full toolset — the frozen version-A behavior.
    #[must_use]
    pub fn with_step_selector(mut self, selector: std::sync::Arc<dyn StepSelector>) -> Self {
        self.step_selector = Some(selector);
        self
    }

    /// Run one full turn for a user message: admit → steps → settle.
    ///
    /// # Errors
    ///
    /// [`DriverError::Session`] for a refused append; model failures as
    /// noted on [`DriverError`].
    ///
    /// # Panics
    ///
    /// Panics if the turn lock is poisoned.
    pub async fn run_turn(
        &self,
        agent: AgentId,
        session: &SessionId,
        user_text: &str,
    ) -> Result<TurnReport, DriverError> {
        let token = self.register_cancel(&agent);
        let _registration = CancelRegistration {
            registry: &self.cancellations,
            agent: agent.clone(),
            token: token.clone(),
        };
        let session_lock = self.lock_for(session);
        let _one_writer_per_session = session_lock.lock().await;
        let handle = self.sessions.open(session)?;
        Self::admit_user_message(&handle, user_text)?;
        let turn = Self::next_turn(&handle);
        handle.append(vec![SessionEventData::TurnStart { turn }], now_millis())?;
        self.drive_turn(agent, &handle, turn, &token).await
    }

    /// The blocking bridge for synchronous executors (subagent children,
    /// workflow nodes): runs [`run_turn`](Self::run_turn) on a fresh
    /// single-threaded runtime. Never call this from inside an async
    /// context — use `run_turn` there.
    ///
    /// # Errors
    ///
    /// Same as [`run_turn`](Self::run_turn). Calling from inside a
    /// CURRENT-THREAD runtime is refused with a clear error instead of
    /// panicking in `block_in_place` (RED-TEAM: `block_in_place` only
    /// works on the multi-threaded flavor — from a current-thread
    /// runtime this panicked the caller's worker outright).
    pub fn run_turn_blocking(
        &self,
        agent: AgentId,
        session: &SessionId,
        user_text: &str,
    ) -> Result<TurnReport, DriverError> {
        let ambient = tokio::runtime::Handle::try_current();
        match ambient {
            // No ambient runtime: a fresh single-threaded runtime is safe.
            Err(_) => {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|error| {
                        DriverError::Session(SessionError::Persistence {
                            detail: format!("bridge runtime: {error}"),
                        })
                    })?;
                runtime.block_on(self.run_turn(agent, session, user_text))
            }
            // Multi-threaded runtime: `block_in_place` parks this worker
            // while a fresh runtime drives the turn.
            Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
                tokio::task::block_in_place(|| {
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .map_err(|error| {
                            DriverError::Session(SessionError::Persistence {
                                detail: format!("bridge runtime: {error}"),
                            })
                        })?;
                    runtime.block_on(self.run_turn(agent, session, user_text))
                })
            }
            // Current-thread runtime: blocking here deadlocks the only
            // worker; refuse instead of panicking it.
            Ok(_) => Err(DriverError::Session(SessionError::Persistence {
                detail: "run_turn_blocking was called from inside a \
                         current-thread runtime, where it would deadlock — \
                         call the async run_turn instead"
                    .to_owned(),
            })),
        }
    }

    /// Resume an open turn after a crash: close any dangling brackets
    /// deterministically, then keep stepping.
    ///
    /// # Errors
    ///
    /// Same as [`run_turn`](Self::run_turn).
    ///
    /// # Panics
    ///
    /// Panics if the turn lock is poisoned.
    pub async fn resume(
        &self,
        agent: AgentId,
        session: &SessionId,
    ) -> Result<Option<TurnReport>, DriverError> {
        let token = self.register_cancel(&agent);
        let _registration = CancelRegistration {
            registry: &self.cancellations,
            agent: agent.clone(),
            token: token.clone(),
        };
        let session_lock = self.lock_for(session);
        let _one_writer_per_session = session_lock.lock().await;
        let handle = self.sessions.open(session)?;
        let Some(turn) = Self::open_turn(&handle) else {
            return Ok(None);
        };
        // Deterministic bracket repair: a StepStart without StepEnd is a
        // step that died mid-flight — close it, then continue.
        if Self::step_is_open(&handle, turn) {
            handle.append(
                vec![SessionEventData::StepEnd {
                    turn,
                    step: Self::last_step(&handle, turn),
                }],
                now_millis(),
            )?;
        }
        self.drive_turn(agent, &handle, turn, &token)
            .await
            .map(Some)
    }

    /// Mint the turn's cancellation token and file it under the agent so
    /// [`cancel_turn`](Self::cancel_turn) can find it. Called BEFORE any
    /// log write so a cancel that wins the race still sees the turn.
    ///
    /// # Panics
    ///
    /// Panics if the cancellation registry lock is poisoned.
    fn register_cancel(&self, agent: &AgentId) -> CancellationToken {
        let token = CancellationToken::new();
        self.cancellations
            .lock()
            .expect("cancel registry lock poisoned")
            .entry(agent.0)
            .or_default()
            .push(token.clone());
        token
    }

    async fn drive_turn(
        &self,
        agent: AgentId,
        handle: &SessionHandle,
        turn: TurnId,
        token: &CancellationToken,
    ) -> Result<TurnReport, DriverError> {
        let final_text = String::new();
        let mut steps = 0_usize;
        loop {
            // STEP BOUNDARY: the one place a cancel converts into an
            // honest settle without an open step to repair — the loop
            // never starts a new step for a cancelled turn.
            if token.is_cancelled() {
                return Self::close_interrupted(handle, turn, None, steps);
            }
            steps += 1;
            if steps > MAX_STEPS_PER_TURN {
                handle.append(
                    vec![SessionEventData::TurnEnd {
                        turn,
                        reason: TurnEndReason::MaxTokens,
                    }],
                    now_millis(),
                )?;
                return Ok(TurnReport {
                    turn,
                    steps: steps - 1,
                    final_text,
                    hit_step_limit: true,
                });
            }
            let step = StepId(u64::try_from(steps).expect("step fits u64"));
            handle.append(
                vec![SessionEventData::StepStart { turn, step }],
                now_millis(),
            )?;

            let (snapshot, request) = self.step_request(AgentId(agent.0), handle, turn, step);

            // Live token forwarding: every streamed text fragment is
            // published on the session's TRANSIENT feed (never the
            // ledger) so frontends can render as tokens land. The
            // committed assistant/message stays the authoritative
            // settle.
            let on_chunk = {
                let handle_delta = crate::driver::DeltaPublisher { handle, turn, step };
                move |chunk: &prax_contract::llm::LlmChunk| handle_delta.publish(chunk)
            };

            // A fatal/exhausted model is a TURN outcome, not a harness
            // panic: the log must close its brackets (a dangling
            // turn/start would read as busy forever). A cancel that
            // landed mid-stream is the same discipline with the honest
            // `interrupted` reason instead of an error.
            let attempt = match self.run_keeper(&request, &on_chunk, token).await {
                Ok(attempt) => attempt,
                Err(StepFailure::Cancelled) => {
                    return Self::close_interrupted(handle, turn, Some(step), steps);
                }
                Err(StepFailure::Model(error)) => {
                    return Self::close_turn_on_model_death(handle, turn, step, error);
                }
            };

            match attempt.finish.clone() {
                FinishReason::ToolCalls => {
                    self.settle_tool_step(
                        AgentId(agent.0),
                        handle,
                        (turn, step),
                        &snapshot,
                        &attempt,
                        token,
                    )
                    .await?;
                    handle.append(vec![SessionEventData::StepEnd { turn, step }], now_millis())?;
                }
                FinishReason::Stop => {
                    return Self::finish_stop(handle, turn, step, steps, &attempt);
                }
                fatal => {
                    handle.append(
                        vec![
                            SessionEventData::AssistantAttempt {
                                turn,
                                step,
                                attempt: prax_contract::session::AttemptId(1),
                            },
                            SessionEventData::StepEnd { turn, step },
                            SessionEventData::TurnEnd {
                                turn,
                                reason: TurnEndReason::Error {
                                    failure: prax_contract::llm::LlmFailure {
                                        message: prax_contract::error::SafeString(format!(
                                            "turn ended on {fatal:?}"
                                        )),
                                        code: prax_contract::error::ProviderFailureCode(
                                            "finish".to_owned(),
                                        ),
                                        kind: FailureKind::Other,
                                        status: None,
                                        provider_request_id: None,
                                        retry_after: None,
                                    },
                                },
                            },
                        ],
                        now_millis(),
                    )?;
                    return Ok(TurnReport {
                        turn,
                        steps,
                        final_text,
                        hit_step_limit: false,
                    });
                }
            }
        }
    }

    /// This session's writer lock (created on first use).
    fn lock_for(&self, session: &SessionId) -> std::sync::Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.turn_locks.lock().expect("turn lock map poisoned");
        std::sync::Arc::clone(
            locks
                .entry(session.0)
                .or_insert_with(|| std::sync::Arc::new(tokio::sync::Mutex::new(()))),
        )
    }

    /// Close the log's brackets for a dying model, THEN surface the
    /// error — the durable log never keeps a dangling turn/start and
    /// the caller still learns the turn failed.
    fn close_turn_on_model_death(
        handle: &SessionHandle,
        turn: TurnId,
        step: StepId,
        error: DriverError,
    ) -> Result<TurnReport, DriverError> {
        let failure = match &error {
            DriverError::ModelFatal(failure)
            | DriverError::ModelExhausted { last: failure, .. } => failure.clone(),
            DriverError::Session(_) => return Err(error),
        };
        handle.append(
            vec![
                SessionEventData::StepEnd { turn, step },
                SessionEventData::TurnEnd {
                    turn,
                    reason: TurnEndReason::Error { failure },
                },
            ],
            now_millis(),
        )?;
        Err(error)
    }

    /// Settle a cancelled turn (CC-F-08 server side, CC-B-13): the
    /// bracket discipline is the model-death one — a step that was open
    /// when the token fired gets its attempt recorded as
    /// `assistant/attempt` (never user-visible history) and its
    /// `step/end`, then the turn closes with the explicit
    /// `interrupted` reason. Any pending approval this turn was blocked
    /// on is denied through the asker's own deny path (bash/aci call
    /// `ApprovalService::decide` once the gateway rejects the ask), so
    /// the ledger shows no approval left hanging. Not an error: the
    /// caller gets a settled report and the log tells the truth.
    fn close_interrupted(
        handle: &SessionHandle,
        turn: TurnId,
        open_step: Option<StepId>,
        steps: usize,
    ) -> Result<TurnReport, DriverError> {
        let mut events = Vec::new();
        if let Some(step) = open_step {
            events.push(SessionEventData::AssistantAttempt {
                turn,
                step,
                attempt: prax_contract::session::AttemptId(1),
            });
            events.push(SessionEventData::StepEnd { turn, step });
        }
        events.push(SessionEventData::TurnEnd {
            turn,
            reason: TurnEndReason::Interrupted,
        });
        handle.append(events, now_millis())?;
        Ok(TurnReport {
            turn,
            steps,
            final_text: String::new(),
            hit_step_limit: false,
        })
    }

    /// The run-keeper: rate/quota failures wait (backoff or the server's
    /// `retry_after`, whichever is longer) and retry the SAME step;
    /// context overflow and fatal kinds surface immediately — compacting
    /// is a later plugin's job, never blind retry. The token rides the
    /// chunk loop: firing mid-stream drops the model future (stop
    /// consuming — the fragments were lossy by design) and the backoff
    /// sleep never outlives a cancel.
    async fn run_keeper(
        &self,
        request: &LlmRequest,
        on_chunk: &(dyn Fn(&prax_contract::llm::LlmChunk) + Send + Sync),
        token: &CancellationToken,
    ) -> Result<AssembledAttempt, StepFailure> {
        let mut wait = self.backoff.base;
        let mut attempt = 1_u32;
        loop {
            if token.is_cancelled() {
                return Err(StepFailure::Cancelled);
            }
            let call = self.model.complete_with(request, on_chunk);
            tokio::select! {
                biased;
                () = token.cancelled() => return Err(StepFailure::Cancelled),
                outcome = call => match outcome {
                    Ok(assembled) => return Ok(assembled),
                    Err(failure) => {
                        let retryable = matches!(
                            failure.kind,
                            FailureKind::RateLimited | FailureKind::Quota | FailureKind::Timeout
                        );
                        if !retryable {
                            return Err(StepFailure::Model(DriverError::ModelFatal(failure)));
                        }
                        if attempt >= self.backoff.max_attempts {
                            return Err(StepFailure::Model(DriverError::ModelExhausted {
                                attempts: attempt,
                                last: failure,
                            }));
                        }
                        let pause = failure
                            .retry_after
                            .filter(|hint| *hint > wait)
                            .unwrap_or(wait);
                        tokio::select! {
                            biased;
                            () = token.cancelled() => return Err(StepFailure::Cancelled),
                            () = tokio_sleep(pause) => {}
                        }
                        wait = std::cmp::min(wait.saturating_mul(2), self.backoff.ceiling);
                        attempt += 1;
                    }
                },
            }
        }
    }

    /// Build one step's model request: frozen snapshot, assembled
    /// prompt, and history taken from the committed projection only.
    /// When a step selector is mounted, BOTH the prompt's tool list and
    /// the request's schemas show the selected subset — filtering only
    /// one side would still leak the other to the model.
    fn step_request(
        &self,
        agent: AgentId,
        handle: &SessionHandle,
        turn: TurnId,
        step: StepId,
    ) -> (prax_contract::tool::ToolSnapshot, LlmRequest) {
        let snapshot = self.registry.snapshot();
        let query = last_user_query(handle);
        let advertised = match &self.step_selector {
            None => snapshot.clone(),
            Some(selector) => match selector.advertise(&query, &snapshot) {
                Ok(schemas) if schemas.is_empty() => {
                    degrade_note("the selector returned nothing");
                    snapshot.clone()
                }
                Ok(schemas) => prax_contract::tool::ToolSnapshot {
                    schemas,
                    ..snapshot.clone()
                },
                Err(reason) => {
                    degrade_note(&reason);
                    snapshot.clone()
                }
            },
        };
        let prompt = self.prompt.assemble(
            &PromptRequest {
                principal: prax_contract::auth::PrincipalId("agent".to_owned()),
                workspace: prax_contract::auth::WorkspaceId("workspace".to_owned()),
                agent,
                extra_instructions: Vec::new(),
            },
            &advertised,
        );
        let mut messages = vec![RequestMessage::System { text: prompt.text }];
        messages.extend(handle.projection().messages);
        let request = LlmRequest {
            model_route: self.route.clone(),
            messages,
            tool_schemas: advertised.schemas.clone(),
            generation: advertised.generation,
            timeout: prax_contract::llm::DEFAULT_TIMEOUT,
            request_id: ProviderRequestId(format!("turn-{turn:?}-step-{step:?}")),
        };
        (snapshot, request)
    }

    /// Commit the terminal answer and close the turn.
    fn finish_stop(
        handle: &SessionHandle,
        turn: TurnId,
        step: StepId,
        steps: usize,
        attempt: &AssembledAttempt,
    ) -> Result<TurnReport, DriverError> {
        let final_text = text_of(&attempt.content);
        handle.append(
            vec![
                SessionEventData::AssistantMessage {
                    turn,
                    step,
                    attempt: prax_contract::session::AttemptId(1),
                    content: attempt.content.clone(),
                    usage: attempt.usage,
                    surface: AssistantSurface {
                        op: SurfaceOp::Append,
                    },
                },
                SessionEventData::StepEnd { turn, step },
                SessionEventData::TurnEnd {
                    turn,
                    reason: TurnEndReason::Completed,
                },
            ],
            now_millis(),
        )?;
        Ok(TurnReport {
            turn,
            steps,
            final_text,
            hit_step_limit: false,
        })
    }

    /// Settle one tool step. Tool execution (which may block for
    /// minutes on a human approval) runs on the blocking pool — never
    /// on a runtime worker, which would starve the whole process.
    #[expect(
        clippy::too_many_lines,
        reason = "one coherent settlement flow: parse, ledger, execute, settle"
    )]
    async fn settle_tool_step(
        &self,
        agent: AgentId,
        handle: &SessionHandle,
        (turn, step): (TurnId, StepId),
        snapshot: &prax_contract::tool::ToolSnapshot,
        attempt: &AssembledAttempt,
        token: &CancellationToken,
    ) -> Result<(), DriverError> {
        // The assistant message with its tool calls becomes history first…
        handle.append(
            vec![SessionEventData::AssistantMessage {
                turn,
                step,
                attempt: prax_contract::session::AttemptId(1),
                content: attempt.content.clone(),
                usage: attempt.usage,
                surface: AssistantSurface {
                    op: SurfaceOp::Append,
                },
            }],
            now_millis(),
        )?;
        // …then each call is ledgered, executed, and settled in order.
        let mut batch_calls = Vec::new();
        for block in &attempt.content {
            if let ContentBlock::ToolCall {
                id,
                name,
                arguments,
            } = block
            {
                handle.append(
                    vec![SessionEventData::ToolCall {
                        turn,
                        step,
                        call: ToolCallId(id.0.clone()),
                        name: name.clone(),
                        arguments: arguments.clone(),
                    }],
                    now_millis(),
                )?;
                // RT-6 (red-team): malformed arguments were skipped
                // AFTER the ToolCall event was ledgered — the call id
                // became an orphan (tool_use with no tool_result, a
                // provider protocol violation). Settle it as failed.
                let parsed = match serde_json::from_str::<serde_json::Value>(arguments) {
                    Ok(value) => value,
                    Err(error) => {
                        let failed = vec![SessionEventData::ToolResult {
                            turn,
                            step,
                            call: ToolCallId(id.0.clone()),
                            outcome: ToolOutcome::Failed {
                                error: Error::InvalidInput {
                                    detail: SafeString(format!(
                                        "model tool arguments were not valid JSON: {error}"
                                    )),
                                },
                                content: vec![ContentBlock::Text {
                                    text: format!(
                                        "tool `{name}` was called with invalid JSON arguments;                                          re-issue the call with well-formed JSON"
                                    ),
                                }],
                            },
                            surface: DerivedSurface {
                                op: SurfaceOp::Append,
                                source_event_seqs: vec![],
                            },
                        }];
                        handle.append(failed, now_millis()).ok();
                        continue;
                    }
                };
                batch_calls.push(prax_contract::tool::ToolCall {
                    call_id: ToolCallId(id.0.clone()),
                    name: parse_tool_name(name),
                    arguments: parsed,
                });
            }
        }
        let batch = ToolBatch {
            agent,
            session: handle.id(),
            step: (turn, step),
            snapshot: snapshot.clone(),
            calls: batch_calls,
            // The TURN's token, not a fresh one: tools that observe it
            // (and the gateway's approval bridge) see the same cancel
            // the drive loop will settle from.
            cancellation: token.clone(),
        };
        let executor = Arc::clone(&self.executor);
        let settled = tokio::task::spawn_blocking(move || executor.execute(&batch, now_millis()))
            .await
            .map_err(|error| {
                DriverError::Session(SessionError::Persistence {
                    detail: format!("tool execution task panicked: {error}"),
                })
            })?;
        let mut result_events = Vec::new();
        for SettledCall { call, outcome } in settled {
            result_events.push(SessionEventData::ToolResult {
                turn,
                step,
                call,
                outcome,
                surface: DerivedSurface {
                    op: SurfaceOp::Append,
                    source_event_seqs: vec![],
                },
            });
        }
        if !result_events.is_empty() {
            handle.append(result_events, now_millis())?;
        }
        Ok(())
    }

    fn admit_user_message(handle: &SessionHandle, user_text: &str) -> Result<(), SessionError> {
        handle
            .append(
                vec![SessionEventData::UserMessage {
                    message: RequestMessage::User {
                        content: vec![ContentBlock::Text {
                            text: user_text.to_owned(),
                        }],
                    },
                    surface: DerivedSurface {
                        op: SurfaceOp::Append,
                        source_event_seqs: vec![],
                    },
                }],
                now_millis(),
            )
            .map(|_| ())
    }

    fn next_turn(handle: &SessionHandle) -> TurnId {
        TurnId(Self::open_turns_seen(handle) + 1)
    }

    fn open_turns_seen(handle: &SessionHandle) -> u64 {
        handle
            .events(None)
            .iter()
            .filter(|event| matches!(event.data, SessionEventData::TurnStart { .. }))
            .map(|_| 1_u64)
            .sum::<u64>()
    }

    fn open_turn(handle: &SessionHandle) -> Option<TurnId> {
        let events = handle.events(None);
        let mut open: Option<TurnId> = None;
        for event in &events {
            match event.data {
                SessionEventData::TurnStart { turn } => open = Some(turn),
                SessionEventData::TurnEnd { .. } => open = None,
                _ => {}
            }
        }
        open
    }

    fn step_is_open(handle: &SessionHandle, turn: TurnId) -> bool {
        let mut open = false;
        for event in handle.events(None) {
            match event.data {
                SessionEventData::StepStart { turn: at, .. } if at == turn => open = true,
                SessionEventData::StepEnd { turn: at, .. } if at == turn => open = false,
                _ => {}
            }
        }
        open
    }

    fn last_step(handle: &SessionHandle, turn: TurnId) -> StepId {
        handle
            .events(None)
            .iter()
            .filter_map(|event| match event.data {
                SessionEventData::StepStart { turn: at, step } if at == turn => Some(step),
                _ => None,
            })
            .next_back()
            .unwrap_or(StepId(1))
    }
}

/// Publishes a model stream's text fragments onto a session handle's
/// transient feed. Thin by design: the feed is lossy, lock-free, and
/// never touches the ledger.
struct DeltaPublisher<'h> {
    handle: &'h SessionHandle,
    turn: TurnId,
    step: StepId,
}

impl DeltaPublisher<'_> {
    fn publish(&self, chunk: &prax_contract::llm::LlmChunk) {
        if let prax_contract::llm::LlmChunk::TextDelta { fragment, .. } = chunk {
            self.handle
                .publish_transient(prax_contract::session::AssistantDelta {
                    turn: self.turn,
                    step: self.step,
                    fragment: fragment.clone(),
                });
        }
    }
}

fn text_of(content: &[ContentBlock]) -> String {
    let mut text = String::new();
    for block in content {
        if let ContentBlock::Text { text: part } = block {
            text.push_str(part);
        }
    }
    text
}

/// Sleep seam so tests do not actually wait through backoffs.
async fn tokio_sleep(duration: Duration) {
    tokio::time::sleep(duration).await;
}

/// Lossy `ns/name` parser for model-issued tool names: a name without a
/// namespace lands in `model` so it resolves (and fails) honestly rather
/// than panicking on the model's prose.
#[must_use]
pub fn parse_tool_name(name: &str) -> NamespacedName {
    match name.split_once('/') {
        Some((namespace, name)) => NamespacedName {
            namespace: namespace.to_owned(),
            name: name.to_owned(),
        },
        None => NamespacedName {
            namespace: "model".to_owned(),
            name: name.to_owned(),
        },
    }
}

/// The step's driving query for the selector seam: the last committed
/// USER text (the whole projection, because mid-turn the latest user
/// turn is the ask, while tool-result steps still work toward it).
/// Empty string when nothing user-written committed yet.
#[must_use]
fn last_user_query(handle: &SessionHandle) -> String {
    let mut query = String::new();
    for message in &handle.projection().messages {
        if let RequestMessage::User { content } = message {
            query.clear();
            for block in content {
                if let prax_contract::llm::ContentBlock::Text { text } = block {
                    query.push_str(text);
                }
            }
        }
    }
    query
}

/// Operator-facing degrade note — the contract is degrade-to-full WITH
/// a visible warning, never silent. Stderr is the driver's only
/// operator-facing channel; the workspace's CLI crates own their
/// stdout faces.
#[expect(
    clippy::print_stderr,
    reason = "degrade-to-full must warn, never be silent"
)]
fn degrade_note(reason: &str) {
    eprintln!("step-selector degraded ({reason}); advertising the full set");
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
