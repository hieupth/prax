//! Settlement: tool-step settlement (ledger → execute → settle) and
//! the outcome mappings that close a turn's brackets in the log before
//! anything is reported — model death, cancel, natural stop.

use std::sync::Arc;

use prax_contract::error::{Error, SafeString};
use prax_contract::llm::{AssembledAttempt, ContentBlock, LlmFailure};
use prax_contract::session::{
    AgentId, AssistantSurface, DerivedSurface, SessionEventData, StepId, SurfaceOp, TurnEndReason,
    TurnId,
};
use prax_contract::tool::{
    CancellationToken, NamespacedName, SettledCall, ToolBatch, ToolCallId, ToolOutcome,
};
use prax_sessions::core::{SessionError, SessionHandle, now_millis};

use super::{DriverError, ReactDriver, TurnEvent, TurnReport, TurnSink, emit_turn_event};

impl ReactDriver {
    /// Repair a crash mid-tool-step: scan the open turn's ledger for
    /// `ToolCall` events with no matching `ToolResult` and settle each
    /// with an honest `Failed` outcome. The assistant message already
    /// carries `tool_use` — without the synthesized results EVERY later
    /// model request for this session would carry an orphan `tool_call`,
    /// a provider protocol violation that no later turn can fix. Called
    /// by [`resume`](super::ReactDriver::resume) after the dangling step
    /// bracket is closed; the results land as plain ledger events, so
    /// the very next step request projects the legal pair.
    ///
    /// # Errors
    ///
    /// [`DriverError::Session`] when the settlement batch is refused —
    /// the orphans then stay orphaned and the caller sees why.
    pub(super) fn settle_orphan_tool_calls(
        handle: &SessionHandle,
        turn: TurnId,
    ) -> Result<(), DriverError> {
        // Calls ledgered in THIS turn, oldest first, minus the ones that
        // settled — what remains after a crash are the orphans. Matching
        // is scoped to the turn: settlement always lands in the turn
        // that ledgered the call.
        let mut open: Vec<(StepId, prax_contract::tool::ToolCallId)> = Vec::new();
        for event in handle.events(None) {
            match &event.data {
                SessionEventData::ToolCall {
                    turn: at,
                    step,
                    call,
                    ..
                } if *at == turn => {
                    open.push((*step, call.clone()));
                }
                SessionEventData::ToolResult { turn: at, call, .. } if *at == turn => {
                    if let Some(position) = open.iter().position(|(_, open_call)| open_call == call)
                    {
                        open.remove(position);
                    }
                }
                _ => {}
            }
        }
        if open.is_empty() {
            return Ok(());
        }
        let results = open
            .into_iter()
            .map(|(step, call)| SessionEventData::ToolResult {
                turn,
                step,
                call,
                outcome: ToolOutcome::Failed {
                    error: Error::InvalidInput {
                        detail: SafeString(
                            "interrupted by a crash before execution; re-issue the call".to_owned(),
                        ),
                    },
                    content: vec![ContentBlock::Text {
                        text: "the tool call was interrupted by a crash before it executed; \
                               re-issue the call"
                            .to_owned(),
                    }],
                },
                surface: DerivedSurface {
                    op: SurfaceOp::Append,
                    source_event_seqs: vec![],
                },
            })
            .collect();
        handle.append(results, now_millis())?;
        Ok(())
    }

    /// Close the log's brackets for a dying model, THEN surface the
    /// error — the durable log never keeps a dangling turn/start and
    /// the caller still learns the turn failed.
    pub(super) fn close_turn_on_model_death(
        handle: &SessionHandle,
        turn: TurnId,
        step: StepId,
        error: DriverError,
    ) -> Result<TurnReport, DriverError> {
        let failure = match &error {
            DriverError::ModelFatal(failure)
            | DriverError::ModelExhausted { last: failure, .. } => failure.clone(),
            DriverError::Session(_) | DriverError::TurnOpen { .. } => return Err(error),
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

    /// Close the log's brackets when a tool settlement cannot be
    /// ledgered, THEN surface the error. Continuing past a refused
    /// settlement would drive the next model request with an orphan
    /// `tool_use` (the `ToolCall` is already in the ledger — the RT-6
    /// failure the failed-settlement fix exists to prevent), so the
    /// turn ends here instead. Best-effort closure: if even the bracket
    /// append is refused, the error still names that second refusal.
    pub(super) fn close_turn_on_settlement_death(
        handle: &SessionHandle,
        turn: TurnId,
        step: StepId,
        call: &str,
        failure: &SessionError,
    ) -> DriverError {
        let failure_text = failure.to_string();
        let reason = TurnEndReason::Error {
            failure: LlmFailure {
                message: SafeString(format!(
                    "tool settlement for call {call} could not be ledgered: {failure_text}"
                )),
                code: prax_contract::error::ProviderFailureCode("settlement".to_owned()),
                kind: prax_contract::llm::FailureKind::Other,
                status: None,
                provider_request_id: None,
                retry_after: None,
            },
        };
        let closed = handle.append(
            vec![
                SessionEventData::StepEnd { turn, step },
                SessionEventData::TurnEnd { turn, reason },
            ],
            now_millis(),
        );
        let closure = match closed {
            Ok(_) => "the turn was closed to avoid an orphan tool_use".to_owned(),
            Err(closure) => format!("the closing append was refused too ({closure})"),
        };
        DriverError::Session(SessionError::Persistence {
            detail: format!(
                "tool settlement for call {call} could not be ledgered ({failure_text}); {closure}"
            ),
        })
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
    pub(super) fn close_interrupted(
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

    /// Commit the terminal answer and close the turn.
    pub(super) fn finish_stop(
        handle: &SessionHandle,
        turn: TurnId,
        step: StepId,
        steps: usize,
        attempt: &AssembledAttempt,
        sink: &mut TurnSink<'_>,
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
        // The answer has LANDED (committed) — tell the live observer.
        // A turn that ends without text emits nothing here.
        if !final_text.is_empty() {
            emit_turn_event(
                sink,
                TurnEvent::AssistantText {
                    text: final_text.clone(),
                },
            );
        }
        Ok(TurnReport {
            turn,
            steps,
            final_text,
            hit_step_limit: false,
        })
    }

    /// Close the turn on a finish reason the loop cannot drive on
    /// (neither tool calls nor a natural stop): record the attempt as
    /// `assistant/attempt` (never user-visible history), close every
    /// bracket, and settle honestly with an error turn/end.
    pub(super) fn finish_on_unsupported_finish(
        handle: &SessionHandle,
        turn: TurnId,
        step: StepId,
        steps: usize,
        fatal: &prax_contract::llm::FinishReason,
    ) -> Result<TurnReport, DriverError> {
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
                            code: prax_contract::error::ProviderFailureCode("finish".to_owned()),
                            kind: prax_contract::llm::FailureKind::Other,
                            status: None,
                            provider_request_id: None,
                            retry_after: None,
                        },
                    },
                },
            ],
            now_millis(),
        )?;
        Ok(TurnReport {
            turn,
            steps,
            final_text: String::new(),
            hit_step_limit: false,
        })
    }

    /// Settle one tool step's execution half: run the ledgered batch
    /// (which may block for minutes on a human approval — the blocking
    /// pool, never a runtime worker) and append every settled result.
    /// The speak-and-ledger half is [`speak_and_ledger_calls`].
    pub(super) async fn run_tool_batch(
        &self,
        agent: AgentId,
        handle: &SessionHandle,
        (turn, step): (TurnId, StepId),
        snapshot: &prax_contract::tool::ToolSnapshot,
        batch_calls: Vec<prax_contract::tool::ToolCall>,
        token: &CancellationToken,
    ) -> Result<(), DriverError> {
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
}

/// The speak-and-ledger half of a tool step: commit the assistant
/// message, tell the live sink what landed (the message's text first,
/// then each tool call AS IT IS LEDGERED — before execution, so a UI
/// shows the call mid-turn), and collect the executor batch in model
/// order. Malformed arguments settle as their own failed result and
/// never reach the batch (RT-6).
pub(super) fn speak_and_ledger_calls(
    handle: &SessionHandle,
    (turn, step): (TurnId, StepId),
    attempt: &AssembledAttempt,
    sink: &mut TurnSink<'_>,
) -> Result<Vec<prax_contract::tool::ToolCall>, DriverError> {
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
    // Text spoken alongside the calls has landed — tell the live
    // observer before the calls execute.
    let spoken = text_of(&attempt.content);
    if !spoken.is_empty() {
        emit_turn_event(sink, TurnEvent::AssistantText { text: spoken });
    }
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
            // The call has landed (ledgered, not yet executed) —
            // tell the live observer NOW, so a UI shows the tool
            // block mid-turn rather than after settlement.
            emit_turn_event(
                sink,
                TurnEvent::ToolCall {
                    name: name.clone(),
                    summary: summarize_arguments(arguments),
                },
            );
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
                    // The failed settlement is load-bearing: if the store
                    // refuses it, the orphan this fix exists to prevent is
                    // back and the failure must not be swallowed. Close the
                    // turn, then surface the refusal — never continue.
                    if let Err(failure) = handle.append(failed, now_millis()) {
                        return Err(ReactDriver::close_turn_on_settlement_death(
                            handle, turn, step, &id.0, &failure,
                        ));
                    }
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
    Ok(batch_calls)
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

/// A bounded one-line summary of a tool call's raw arguments for live
/// observers: compact JSON when they parse, the trimmed raw text
/// otherwise (the model's prose), hard-cut so a huge payload cannot
/// flood a UI line.
#[must_use]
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
