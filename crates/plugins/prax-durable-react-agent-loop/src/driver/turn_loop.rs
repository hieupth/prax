//! The turn loop: admission → the step loop → settlement, plus the
//! cancel plumbing and the run-keeper that paces model retries.

use std::time::Duration;

use prax_contract::auth::WorkspaceId;
use prax_contract::llm::{
    AssembledAttempt, FailureKind, FinishReason, LlmRequest, ProviderRequestId, RequestMessage,
    TokenUsage,
};
use prax_contract::orchestration::ChildTurnLimits;
use prax_contract::prompt::{PromptRequest, SkillSummary};
use prax_contract::session::{AgentId, DerivedSurface, SessionEventData, SessionId, SurfaceOp};
use prax_contract::session::{SessionHandle, now_millis};
use prax_contract::session::{StepId, TurnId};
use prax_contract::tool::{CancellationToken, ToolSnapshot};

use super::{DriverError, ReactDriver, TurnEvent, TurnReport, TurnSink, session_failure};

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

/// A hard stop so one runaway turn cannot loop the model forever.
pub const MAX_STEPS_PER_TURN: usize = 32;

/// The retry budget for transient server/transport failures. The
/// asymmetry with the rate-limit budget is deliberate and documented on
/// [`retry_budget`]: these failures say nothing about how long to wait,
/// so a tight cap keeps a dead endpoint from stalling the turn for the
/// full backoff budget.
pub const TRANSIENT_MAX_ATTEMPTS: u32 = 3;

/// Attempts one failure kind grants before the step surfaces the
/// failure. Rate-limit-shaped failures (`RateLimited`, `Quota`,
/// `Timeout`) spend the configured backoff budget — the server told us
/// to wait and retry, so patience is the right answer. Transient
/// server/transport failures (`Other` — the 5xx class — and
/// `TransportClosed`) retry too, but on the tighter
/// [`TRANSIENT_MAX_ATTEMPTS`]: they can just as easily be persistent
/// breakage, and a turn that stalls minutes on a dead endpoint helps
/// nobody. Everything else is fatal — blind retry cannot repair it
/// (context overflow is compaction's job; protocol violations are
/// deterministic; auth and request errors need a human or a new
/// request).
fn retry_budget(backoff: &BackoffPolicy, kind: FailureKind) -> Option<u32> {
    match kind {
        FailureKind::RateLimited | FailureKind::Quota | FailureKind::Timeout => {
            Some(backoff.max_attempts)
        }
        FailureKind::Other | FailureKind::TransportClosed => Some(TRANSIENT_MAX_ATTEMPTS),
        // `FailureKind` is `#[non_exhaustive]`: anything added later is
        // fatal until it is classified deliberately.
        _ => None,
    }
}

/// The unrestricted child-limits the plain turn paths run under: the
/// driver's own route, every tool advertised, the given step cap.
fn turn_limits(max_steps: usize) -> ChildTurnLimits {
    ChildTurnLimits {
        max_steps: u32::try_from(max_steps).expect("step cap fits u32"),
        route: None,
        allowed_tools: None,
    }
}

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

impl ReactDriver {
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

    /// Run one full turn for a user message: admit → steps → settle.
    ///
    /// # Errors
    ///
    /// [`DriverError::Session`] for a refused append; model failures as
    /// noted on [`DriverError`]; [`DriverError::TurnOpen`] when the
    /// session already holds an open turn (a previous crash) — nothing
    /// is admitted then, and the caller resumes with
    /// [`resume`](Self::resume) instead.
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
        self.run_turn_inner(
            agent,
            session,
            user_text,
            &mut None,
            turn_limits(MAX_STEPS_PER_TURN),
        )
        .await
    }

    /// Run one full turn capped at `max_steps` steps (the child-turn
    /// budget path): once spent, the turn settles
    /// `turn/end{reason:max_tokens}` with `hit_step_limit` set — never a
    /// step past the budget.
    ///
    /// # Errors
    ///
    /// Same as [`run_turn`](Self::run_turn).
    ///
    /// # Panics
    ///
    /// Panics if the turn lock is poisoned.
    pub async fn run_turn_with_step_limit(
        &self,
        agent: AgentId,
        session: &SessionId,
        user_text: &str,
        max_steps: usize,
    ) -> Result<TurnReport, DriverError> {
        self.run_turn_inner(agent, session, user_text, &mut None, turn_limits(max_steps))
            .await
    }

    /// Run one full turn for a user message, telling a live observer
    /// about every tool call and assistant text AS IT LANDS through
    /// `sink` (see [`TurnEvent`]). The drive path is
    /// [`run_turn`](Self::run_turn)'s own — same admission, same
    /// steps, same ledger; only the observations are added. The turn
    /// ends with a [`TurnEvent::Settled`] when it settles successfully;
    /// a turn that dies on a model failure ends on that error instead.
    ///
    /// # Errors
    ///
    /// Same as [`run_turn`](Self::run_turn).
    ///
    /// # Panics
    ///
    /// Panics if the turn lock is poisoned.
    pub async fn run_turn_with_sink(
        &self,
        agent: AgentId,
        session: &SessionId,
        user_text: &str,
        sink: &mut (dyn FnMut(TurnEvent) + Send),
    ) -> Result<TurnReport, DriverError> {
        let mut sink = Some(sink);
        let outcome = self
            .run_turn_inner(
                agent,
                session,
                user_text,
                &mut sink,
                turn_limits(MAX_STEPS_PER_TURN),
            )
            .await;
        if outcome.is_ok()
            && let Some(sink) = sink
        {
            sink(TurnEvent::Settled);
        }
        outcome
    }

    /// The shared admission-and-drive path under `run_turn` /
    /// `run_turn_with_sink` / the child-turn bridges: a `None` sink
    /// behaves exactly like the plain turn (emissions compile to
    /// nothing). `limits` carries the child-turn overrides — step
    /// budget, model route, allowed tools — and is the plain turn's
    /// `turn_limits(MAX_STEPS_PER_TURN)` when unrestricted.
    async fn run_turn_inner(
        &self,
        agent: AgentId,
        session: &SessionId,
        user_text: &str,
        sink: &mut TurnSink<'_>,
        limits: ChildTurnLimits,
    ) -> Result<TurnReport, DriverError> {
        let token = self.register_cancel(&agent);
        let _registration = CancelRegistration {
            registry: &self.cancellations,
            agent: agent.clone(),
            token: token.clone(),
        };
        let session_lock = self.lock_for(session);
        let _one_writer_per_session = session_lock.lock().await;
        let handle = self
            .sessions
            .open(session)
            .map_err(|error| session_failure(&error))?;
        // Fail-closed admission: a still-open turn means the previous
        // run died mid-turn — nesting a new turn over it would bury the
        // crash and break the bracket discipline. Refuse BEFORE anything
        // is admitted, so a retried message is never ledgered twice.
        if let Some(open) = Self::open_turn(&handle) {
            return Err(DriverError::TurnOpen { turn: open });
        }
        // The previous turn may have died AFTER its tool calls executed
        // but BEFORE their results settled (a settlement death closes
        // the turn with the calls unanswered). Admitting over a stranded
        // orphan would drive a provider-illegal request forever, so the
        // evidence-aware repair runs on the CLOSED turn first.
        if let Some(past) = Self::last_turn(&handle) {
            Self::settle_orphan_tool_calls(&handle, past)?;
        }
        Self::admit_user_message(&handle, user_text).map_err(|error| session_failure(&error))?;
        let turn = Self::next_turn(&handle);
        handle
            .append(vec![SessionEventData::TurnStart { turn }], now_millis())
            .map_err(|error| session_failure(&error))?;
        self.drive_turn(agent, &handle, turn, &token, sink, limits)
            .await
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
        self.run_turn_blocking_with_limits(
            agent,
            session,
            user_text,
            turn_limits(MAX_STEPS_PER_TURN),
        )
    }

    /// [`run_turn_blocking`](Self::run_turn_blocking) under the child
    /// turn's limits: the step budget, the requested route, and the
    /// allowed tool set the delegator granted.
    ///
    /// # Errors
    ///
    /// Same as [`run_turn`](Self::run_turn). Calling from inside a
    /// CURRENT-THREAD runtime is refused with a clear error instead of
    /// panicking in `block_in_place`.
    pub fn run_turn_blocking_with_limits(
        &self,
        agent: AgentId,
        session: &SessionId,
        user_text: &str,
        limits: ChildTurnLimits,
    ) -> Result<TurnReport, DriverError> {
        self.run_turn_blocking_on(agent, session, user_text, limits, None)
    }

    /// The blocking bridge's one body: the ambient-runtime check, the
    /// fresh single-threaded runtime, and the drive — with the caller's
    /// live sink (the progress path) or `None` (the plain bridge).
    ///
    /// # Errors
    ///
    /// Same as [`run_turn`](Self::run_turn). Calling from inside a
    /// CURRENT-THREAD runtime is refused with a clear error instead of
    /// panicking in `block_in_place`.
    pub(super) fn run_turn_blocking_on(
        &self,
        agent: AgentId,
        session: &SessionId,
        user_text: &str,
        limits: ChildTurnLimits,
        mut sink: TurnSink<'_>,
    ) -> Result<TurnReport, DriverError> {
        let ambient = tokio::runtime::Handle::try_current();
        match ambient {
            // No ambient runtime: a fresh single-threaded runtime is safe.
            Err(_) => {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|error| DriverError::Infrastructure {
                        detail: format!("the blocking bridge runtime could not be built: {error}"),
                    })?;
                runtime.block_on(self.run_turn_inner(agent, session, user_text, &mut sink, limits))
            }
            // Multi-threaded runtime: `block_in_place` parks this worker
            // while a fresh runtime drives the turn.
            Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
                tokio::task::block_in_place(|| {
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .map_err(|error| DriverError::Infrastructure {
                            detail: format!(
                                "the blocking bridge runtime could not be built: {error}"
                            ),
                        })?;
                    runtime
                        .block_on(self.run_turn_inner(agent, session, user_text, &mut sink, limits))
                })
            }
            // Current-thread runtime: blocking here deadlocks the only
            // worker; refuse instead of panicking it.
            Ok(_) => Err(DriverError::Infrastructure {
                detail: "run_turn_blocking was called from inside a \
                         current-thread runtime, where it would deadlock — \
                         call the async run_turn instead"
                    .to_owned(),
            }),
        }
    }

    /// Resume after a crash: repair the most recent turn's ledger, then
    /// keep stepping if that turn is still open. The repair closes any
    /// dangling step bracket (open turns only), settles every tool call
    /// the crash stranded — whether the turn is open (a mid-flight
    /// crash) or already closed by a settlement death — and never
    /// invents outcomes: each settlement reads the evidence the log
    /// itself holds. `Ok(None)` when there is no turn to repair and
    /// nothing open to drive.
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
        let handle = self
            .sessions
            .open(session)
            .map_err(|error| session_failure(&error))?;
        let Some(turn) = Self::last_turn(&handle) else {
            return Ok(None);
        };
        // Deterministic bracket repair: a StepStart without StepEnd is a
        // step that died mid-flight — close it, then continue. Only an
        // OPEN turn carries a dangling bracket.
        if Self::step_is_open(&handle, turn) {
            handle
                .append(
                    vec![SessionEventData::StepEnd {
                        turn,
                        step: Self::last_step(&handle, turn),
                    }],
                    now_millis(),
                )
                .map_err(|error| session_failure(&error))?;
        }
        // Bracket repair alone is not enough: a crash can land AFTER a
        // ToolCall was ledgered but BEFORE its ToolResult, or between the
        // assistant message and its call ledgerings — either way the
        // history carries `tool_use` with no answer, so every later model
        // request would carry an orphan tool_call (provider-illegal,
        // forever). Settle the orphans honestly — case-honest by
        // dispatch/child evidence — before driving on. A CLOSED turn is
        // repaired too: a settlement death closes the turn with its
        // calls unanswered, and leaving them stranded would poison every
        // later request.
        Self::settle_orphan_tool_calls(&handle, turn)?;
        if Self::open_turn(&handle).is_none() {
            // Nothing to drive — the repair was the whole job.
            return Ok(None);
        }
        let mut no_sink: TurnSink<'_> = None;
        self.drive_turn(
            agent,
            &handle,
            turn,
            &token,
            &mut no_sink,
            turn_limits(MAX_STEPS_PER_TURN),
        )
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
        sink: &mut TurnSink<'_>,
        limits: ChildTurnLimits,
    ) -> Result<TurnReport, DriverError> {
        let max_steps = usize::try_from(limits.max_steps).expect("step budget fits usize");
        // The turn's reported token usage, summed over every completed
        // attempt (prompt + completion across the whole turn); `None`
        // while the provider has sent nothing.
        let mut usage: Option<TokenUsage> = None;
        // The step counter continues from the ledger: a resumed turn has
        // already ledgered steps, and restarting at 1 would duplicate
        // `step/start{turn, step}` inside one turn. The budget counts the
        // whole turn's steps, pre-crash steps included.
        let mut steps =
            usize::try_from(Self::steps_ledgered(handle, turn)).expect("ledgered steps fit usize");
        loop {
            // STEP BOUNDARY: the one place a cancel converts into an
            // honest settle without an open step to repair — the loop
            // never starts a new step for a cancelled turn.
            if token.is_cancelled() {
                return Self::close_interrupted(handle, turn, None, steps, usage);
            }
            steps += 1;
            if steps > max_steps {
                // The budget, not the model, ends the turn — close on it
                // from the settle vocabulary.
                return Self::close_step_budget(handle, turn, steps - 1, usage);
            }
            let step = StepId(u64::try_from(steps).expect("step fits u64"));
            handle
                .append(
                    vec![SessionEventData::StepStart { turn, step }],
                    now_millis(),
                )
                .map_err(|error| session_failure(&error))?;

            let (snapshot, request) =
                self.step_request(AgentId(agent.0), handle, turn, step, &limits);

            // Live token forwarding: every streamed text fragment is
            // published on the session's TRANSIENT feed (never the
            // ledger) so frontends can render as tokens land. The
            // committed assistant/message stays the authoritative
            // settle.
            let on_chunk = {
                let handle_delta = DeltaPublisher { handle, turn, step };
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
                    return Self::close_interrupted(handle, turn, Some(step), steps, usage);
                }
                Err(StepFailure::Model(error)) => {
                    return Self::close_turn_on_model_death(handle, turn, step, error);
                }
            };

            // Every completed attempt's usage feeds the turn total before
            // the finish reason routes — all settle paths report it.
            accumulate_usage(&mut usage, attempt.usage);
            match attempt.finish.clone() {
                FinishReason::ToolCalls => {
                    let batch_calls = super::settle::speak_and_ledger_calls(
                        handle,
                        (turn, step),
                        &attempt,
                        sink,
                    )?;
                    // A restricted child turn refuses what leaves its
                    // allowed set BEFORE any dispatch; unrestricted
                    // turns pass through untouched.
                    let batch_calls = super::settle::settle_disallowed_calls(
                        handle,
                        (turn, step),
                        batch_calls,
                        limits.allowed_tools.as_deref(),
                        sink,
                    )?;
                    self.run_tool_batch(
                        AgentId(agent.0),
                        handle,
                        (turn, step),
                        &snapshot,
                        batch_calls,
                        token,
                        sink,
                    )
                    .await?;
                    handle
                        .append(vec![SessionEventData::StepEnd { turn, step }], now_millis())
                        .map_err(|error| session_failure(&error))?;
                }
                FinishReason::Stop => {
                    let report =
                        Self::finish_stop(handle, turn, step, steps, &attempt, sink, usage)?;
                    // The turn settled normally — the boundary where
                    // post-turn context maintenance belongs. Only this
                    // close auto-compacts: an interrupted, step-budget,
                    // or fatal close leaves the session for the
                    // operator to see, not for a summary to replace.
                    self.auto_compact_after_turn(handle).await;
                    return Ok(report);
                }
                fatal => {
                    return Self::close_on_unexpected_finish(
                        handle, turn, step, steps, &fatal, usage,
                    );
                }
            }
        }
    }

    /// Post-turn context maintenance, at the boundary every surface
    /// shares: when the just-settled turn leaves the session past the
    /// configured threshold, the compactor published under the contract
    /// slot (`prax/compactor`) compacts here — BEFORE the turn is
    /// reported, so the TUI, the one-shot CLI, child turns, and the
    /// gateway all see the marker without carrying a trigger of their
    /// own. The threshold policy is the compactor's own (`should_compact`
    /// reads the configured threshold); the loop never names a number.
    /// Absence is inert: no wired context (a hand-built rig) or no
    /// compaction plugin in the posture behaves exactly as before — no
    /// error, no note, no marker. A failed compaction never fails the
    /// turn that just succeeded: it is named durably as a
    /// `SystemMessage` note, so a persistently failing compactor cannot
    /// drive the session into invisible context-length failures.
    async fn auto_compact_after_turn(&self, handle: &SessionHandle) {
        let Some(context) = self.context.as_ref() else {
            return;
        };
        let Ok(slot) = context.try_service::<prax_contract::session::CompactorSlot>() else {
            return;
        };
        let compactor = &slot.compactor;
        if !compactor.should_compact(handle) {
            return;
        }
        if let Err(error) = compactor.compact(handle).await {
            ledger_compaction_note(handle, &format!("compaction failed: {error}"));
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

    /// The run-keeper: rate/quota failures wait (backoff or the server's
    /// `retry_after`, whichever is longer) and retry the SAME step;
    /// server errors (`Other`) and transport closes retry too, on the
    /// tighter [`TRANSIENT_MAX_ATTEMPTS`] budget (see
    /// [`retry_budget`] for the asymmetry); context overflow and fatal
    /// kinds surface immediately — never blind retry (compaction runs
    /// at the turn boundary, not inside this retry loop). The token
    /// rides the chunk loop: firing
    /// mid-stream drops the model future (stop consuming — the
    /// fragments were lossy by design) and the backoff sleep never
    /// outlives a cancel.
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
                        let budget = retry_budget(&self.backoff, failure.kind);
                        let Some(budget) = budget else {
                            return Err(StepFailure::Model(DriverError::ModelFatal(failure)));
                        };
                        if attempt >= budget {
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
    /// A child turn's `allowed_tools` restriction cuts the snapshot —
    /// the restriction bounds everything downstream (prompt list,
    /// request schemas, and the dispatch snapshot this returns),
    /// so no disallowed tool leaks to the model on either side. The
    /// request routes to the child turn's override when one was
    /// granted, else the driver's own route.
    fn step_request(
        &self,
        agent: AgentId,
        handle: &SessionHandle,
        turn: TurnId,
        step: StepId,
        limits: &ChildTurnLimits,
    ) -> (ToolSnapshot, LlmRequest) {
        let snapshot =
            restrict_to_allowed(self.registry.snapshot(), limits.allowed_tools.as_deref());
        // Prompt-input injection order is part of the seam contract
        // (documented on `PromptRequest`): the assembled system prompt
        // first, then the workspace instructions among the extra
        // instructions, then the skill catalogue section. Both blocks
        // are deterministic per step; absent inputs render nothing.
        // Both blocks are file-derived prompt input, so the trust gate
        // consults the boot's trust fact PER STEP: while the workspace
        // is untrusted, neither block is read or sent.
        let mut extra_instructions = Vec::new();
        if self.prompt_inputs_trusted()
            && let Some(instructions) = self.workspace_instructions()
        {
            extra_instructions.push(format!("Workspace instructions:\n{instructions}"));
        }
        // The prompt presents the REAL identity the composition root
        // wired (principal + workspace): the rendered Context section
        // reaches the model, so a fake value here would be a lie the
        // model reads as truth. Unwired, `unknown` renders — honest
        // about not knowing.
        let prompt = self.prompt.assemble(
            &PromptRequest {
                principal: self.identity.principal.clone(),
                workspace: self.identity.workspace.clone(),
                agent,
                extra_instructions,
                available_skills: self.available_skill_summaries(),
            },
            &snapshot,
        );
        let mut messages = vec![RequestMessage::System { text: prompt.text }];
        messages.extend(handle.projection().messages);
        let request = LlmRequest {
            model_route: limits.route.clone().unwrap_or_else(|| self.route.clone()),
            messages,
            tool_schemas: snapshot.schemas.clone(),
            generation: snapshot.generation,
            timeout: prax_contract::llm::DEFAULT_TIMEOUT,
            request_id: ProviderRequestId(format!("turn-{turn:?}-step-{step:?}")),
        };
        (snapshot, request)
    }

    /// The workspace instructions, read ONCE per driver at the first
    /// TRUSTED step and cached; `None` = no file found, no block. The
    /// trust gate never calls this while untrusted, so an untrusted
    /// session reads nothing from the workspace.
    fn workspace_instructions(&self) -> Option<String> {
        self.workspace_instructions
            .get_or_init(|| read_workspace_instructions(&self.identity.workspace))
            .clone()
    }

    /// Whether file-derived prompt inputs may apply THIS step: the
    /// boot's trust fact, re-evaluated per step so the workspace
    /// instructions and the skill catalogue appear from the FIRST step
    /// after a mid-session `/trust`. Unwired (test rigs), they apply —
    /// the pre-trust-gate behavior.
    fn prompt_inputs_trusted(&self) -> bool {
        self.prompt_trust.as_ref().is_none_or(|source| source())
    }

    /// This step's skill-catalogue summary — empty while the workspace
    /// is untrusted (the skill bodies are workspace text too); an
    /// unwired source means an empty catalogue — no section renders.
    fn available_skill_summaries(&self) -> Vec<SkillSummary> {
        if !self.prompt_inputs_trusted() {
            return Vec::new();
        }
        match &self.available_skills {
            Some(source) => source(),
            None => Vec::new(),
        }
    }
}

/// Ledger one durable `SystemMessage` note on the session
/// (best-effort): the note names a failed auto-compaction to the
/// operator on EVERY surface — the log is the truth, and every
/// frontend replays it — never a turn failure.
fn ledger_compaction_note(handle: &SessionHandle, message: &str) {
    let note = SessionEventData::SystemMessage {
        message: message.to_owned(),
        surface: DerivedSurface {
            op: SurfaceOp::Append,
        },
    };
    if let Err(failure) = handle.append(vec![note], now_millis()) {
        compaction_note_warning(&format!(
            "agent-loop: cannot ledger the compaction-failure note: {failure}"
        ));
    }
}

/// Operator-facing warning when even the note is refused: an
/// unnameable compaction failure must not also be silent.
#[expect(
    clippy::print_stderr,
    reason = "an unnameable compaction failure must warn, never be silent"
)]
fn compaction_note_warning(message: &str) {
    eprintln!("{message}");
}

/// Cut a registry snapshot down to the delegation's allowed tool names
/// (model-facing namespaced names, `builtin/run` style). `None` keeps
/// the snapshot whole — the unrestricted default, byte-identical to the
/// pre-restriction behavior. Both sides the model reads filter here
/// (prompt list and request schemas); dispatch refuses what is not in
/// the set ([`super::settle::settle_disallowed_calls`]), so no side
/// leaks a disallowed tool to a restricted child.
fn restrict_to_allowed(snapshot: ToolSnapshot, allowed: Option<&[String]>) -> ToolSnapshot {
    let Some(allowed) = allowed else {
        return snapshot;
    };
    ToolSnapshot {
        schemas: snapshot
            .schemas
            .into_iter()
            .filter(|schema| allowed.iter().any(|name| *name == schema.name.to_string()))
            .collect(),
        ..snapshot
    }
}

/// Fold one attempt's reported usage into the turn total: prompt and
/// completion (and the optional provider fields where reported) sum
/// across attempts; a `None` attempt changes nothing, and the total
/// stays `None` until some attempt reports usage.
fn accumulate_usage(total: &mut Option<TokenUsage>, next: Option<TokenUsage>) {
    let Some(next) = next else { return };
    let Some(t) = total.as_mut() else {
        *total = Some(next);
        return;
    };
    t.input += next.input;
    t.output += next.output;
    add_optional_field(&mut t.cache_read, next.cache_read);
    add_optional_field(&mut t.cache_write, next.cache_write);
    add_optional_field(&mut t.reasoning, next.reasoning);
}

/// Sum one optional usage field: every reported value adds up; the
/// field stays `None` only while no attempt ever reported it.
fn add_optional_field(total: &mut Option<u64>, next: Option<u64>) {
    *total = match (*total, next) {
        (Some(sum), Some(value)) => Some(sum + value),
        (Some(sum), None) => Some(sum),
        (None, value) => value,
    };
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

/// Sleep seam so tests do not actually wait through backoffs.
async fn tokio_sleep(duration: Duration) {
    tokio::time::sleep(duration).await;
}

/// The workspace instructions file (the CLAUDE.md-equivalent this
/// workspace carries for its agents).
const WORKSPACE_INSTRUCTIONS_FILE: &str = "WORKSPACE_INSTRUCTIONS.md";

/// The instructions cap: a huge file must not bloat EVERY model
/// request, so content is cut to this many bytes (at a char boundary).
const WORKSPACE_INSTRUCTIONS_CAP_BYTES: usize = 8 * 1024;

/// Read the workspace instructions ONCE per driver: the wired
/// identity's workspace directory first — the composition root wires
/// the real directory string there — falling back to the process cwd
/// file when the identity is unwired or carries no such file. Absent
/// everywhere ⇒ `None` ⇒ no block; a present-but-unreadable file
/// degrades with a visible note, never a turn failure.
fn read_workspace_instructions(workspace: &WorkspaceId) -> Option<String> {
    let from_identity = std::path::Path::new(&workspace.0).join(WORKSPACE_INSTRUCTIONS_FILE);
    match std::fs::read_to_string(&from_identity) {
        Ok(text) => {
            return Some(cap_utf8(&text, WORKSPACE_INSTRUCTIONS_CAP_BYTES).to_owned());
        }
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            instructions_note(&format!("{} unreadable: {error}", from_identity.display()));
        }
        Err(_) => {}
    }
    match std::fs::read_to_string(WORKSPACE_INSTRUCTIONS_FILE) {
        Ok(text) => Some(cap_utf8(&text, WORKSPACE_INSTRUCTIONS_CAP_BYTES).to_owned()),
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            instructions_note(&format!(
                "cwd {WORKSPACE_INSTRUCTIONS_FILE} unreadable: {error}"
            ));
            None
        }
        Err(_) => None,
    }
}

/// Cut to at most `cap` bytes without splitting a UTF-8 character (a
/// boundary exists at 0, so the scan always terminates).
fn cap_utf8(text: &str, cap: usize) -> &str {
    if text.len() <= cap {
        return text;
    }
    let mut end = cap;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// Operator-facing note when an instructions file exists but cannot be
/// read: degrade to no block, never silently.
#[expect(
    clippy::print_stderr,
    reason = "an unreadable instructions file must warn, never be silent"
)]
fn instructions_note(reason: &str) {
    eprintln!("workspace-instructions degraded ({reason}); no block is sent");
}
