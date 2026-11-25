//! Settlement: tool-step settlement (ledger → execute → settle) and
//! the outcome mappings that close a turn's brackets in the log before
//! anything is reported — model death, cancel, natural stop.

use std::sync::Arc;

use prax_contract::error::{Error, SafeString};
use prax_contract::llm::{AssembledAttempt, ContentBlock, LlmFailure, TokenUsage};
use prax_contract::session::{
    AgentId, AssistantSurface, DerivedSurface, OperationEvent, OperationId, SessionEventData,
    SessionSeq, StepId, SubagentEvent, SurfaceOp, TurnEndReason, TurnId, WorkflowEvent,
};
use prax_contract::session::{SessionError, SessionHandle, now_millis};
use prax_contract::tool::{
    CancellationToken, NamespacedName, SettledCall, ToolBatch, ToolCall, ToolCallId, ToolOutcome,
};

use super::{
    DriverError, ReactDriver, TurnEvent, TurnReport, TurnSink, emit_turn_event, session_failure,
};

impl ReactDriver {
    /// Repair a crashed settlement: scan the given turn's ledger for
    /// every `tool_use` the model never got an answer for, and settle
    /// each with an honest `Failed` outcome. Two shapes are orphans
    /// here: a ledgered `ToolCall` with no matching `ToolResult` (the
    /// crash landed between dispatch and the result append), and — the
    /// belt-and-braces diff — a `tool_use` in a committed assistant
    /// message whose `ToolCall` event never landed at all (a crash or a
    /// refused ledgering while the speak half was committing; the
    /// atomic speak append removes that window by construction, the
    /// diff keeps any partial state a non-atomic store could leave
    /// impossible to survive). Without the synthesized
    /// results EVERY later model request for this session would carry
    /// an orphan `tool_call`, a provider protocol violation that no
    /// later turn can fix. The settlement is CASE-HONEST by execution
    /// evidence: a `operation/dispatched` marker or a child lineage
    /// record (`subagent/*`, `workflow/*`) committed after the orphan
    /// was on the log means the effect may have landed, so the text
    /// tells the model to treat it as landed and reconcile — never the
    /// false "interrupted before execution" over a landed effect, which
    /// would invite a double execution. Called by
    /// [`resume`](super::ReactDriver::resume) and by turn admission
    /// (the previous turn's stranded orphans) — the turn may be open OR
    /// closed; the results land as plain ledger events, so the very
    /// next step request projects the legal pair.
    ///
    /// # Errors
    ///
    /// [`DriverError::Session`] when the settlement batch is refused —
    /// the orphans then stay orphaned and the caller sees why.
    pub(super) fn settle_orphan_tool_calls(
        handle: &SessionHandle,
        turn: TurnId,
    ) -> Result<(), DriverError> {
        // One pass over the log, scoped to the given turn: the tool_use
        // ids the assistant messages carry (with each message's seq as
        // the evidence anchor), the calls ledgered as `ToolCall` (with
        // their seqs), the calls that settled, and every execution
        // evidence record with its seq — `operation/dispatched` markers
        // for external effects, plus the CHILD lineage records
        // (`subagent/*`, `workflow/*`): a delegation is not an
        // external-effect dispatch, so a landed child shows up only as
        // its lineage. Settlement always lands in the turn that
        // ledgered the call, so turn-scoped call matching is exact;
        // evidence records are session-scoped, which is why evidence is
        // anchored per orphan below rather than per turn.
        let mut spoken_uses: Vec<(StepId, ToolCallId, SessionSeq)> = Vec::new();
        let mut ledgered: Vec<(StepId, ToolCallId, SessionSeq)> = Vec::new();
        let mut settled: Vec<ToolCallId> = Vec::new();
        let mut dispatched: Vec<(SessionSeq, OperationId)> = Vec::new();
        let mut child_effect: Vec<(SessionSeq, &'static str)> = Vec::new();
        for event in handle.events(None) {
            match &event.data {
                SessionEventData::AssistantMessage {
                    turn: at,
                    step,
                    content,
                    ..
                } if *at == turn => {
                    for block in content {
                        if let ContentBlock::ToolCall { id, .. } = block {
                            spoken_uses.push((*step, ToolCallId(id.0.clone()), event.seq));
                        }
                    }
                }
                SessionEventData::ToolCall {
                    turn: at,
                    step,
                    call,
                    ..
                } if *at == turn => {
                    ledgered.push((*step, call.clone(), event.seq));
                }
                SessionEventData::ToolResult { turn: at, call, .. } if *at == turn => {
                    settled.push(call.clone());
                }
                SessionEventData::Operation(OperationEvent::Dispatched { operation }) => {
                    dispatched.push((event.seq, operation.clone()));
                }
                SessionEventData::Subagent(
                    SubagentEvent::Activated { .. } | SubagentEvent::Settled { .. },
                ) => {
                    child_effect.push((event.seq, "a subagent"));
                }
                SessionEventData::Workflow(
                    WorkflowEvent::Started { .. }
                    | WorkflowEvent::NodeSettled { .. }
                    | WorkflowEvent::Settled { .. },
                ) => {
                    child_effect.push((event.seq, "a workflow"));
                }
                _ => {}
            }
        }
        // The orphans, in landing order: ledgered calls with no
        // settlement, plus never-ledgered tool_use ids from the
        // messages.
        let mut orphans: Vec<(StepId, ToolCallId, SessionSeq)> = ledgered
            .iter()
            .filter(|(_, call, _)| !settled.contains(call))
            .cloned()
            .collect();
        for spoken in &spoken_uses {
            let never_ledgered = !ledgered
                .iter()
                .any(|(_, ledgered_call, _)| ledgered_call == &spoken.1)
                && !settled.contains(&spoken.1);
            if never_ledgered {
                orphans.push(spoken.clone());
            }
        }
        if orphans.is_empty() {
            return Ok(());
        }
        let results = orphans
            .into_iter()
            .map(|(step, call, anchor)| SessionEventData::ToolResult {
                turn,
                step,
                call,
                outcome: orphan_settlement(&dispatched, &child_effect, anchor),
                surface: DerivedSurface {
                    op: SurfaceOp::Append,
                },
            })
            .collect();
        handle
            .append(results, now_millis())
            .map_err(|error| session_failure(&error))?;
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
            // Not a model death — a store refusal, an open turn, or any
            // category the contract adds later: surface it as-is.
            _ => return Err(error),
        };
        handle
            .append(
                vec![
                    SessionEventData::StepEnd { turn, step },
                    SessionEventData::TurnEnd {
                        turn,
                        reason: TurnEndReason::Error { failure },
                    },
                ],
                now_millis(),
            )
            .map_err(|error| session_failure(&error))?;
        Err(error)
    }

    /// Close the log's brackets when a tool settlement cannot be
    /// ledgered, THEN surface the error. Both settlement halves route
    /// here: the SPEAK half's failed settlement of malformed arguments
    /// and the EXECUTE half's result append after dispatch (there the
    /// effects have landed — an open turn would make the resume self-heal
    /// write a false "crash before it executed" over them). Continuing
    /// past a refused settlement would drive the next model request with
    /// an orphan `tool_use` (the `ToolCall` is already in the ledger —
    /// the RT-6 failure the failed-settlement fix exists to prevent), so
    /// the turn ends here instead. The closure leaves the call
    /// UNANSWERED until the evidence-aware repair runs — the next
    /// `resume` or turn admission settles it — and the diagnostic says
    /// exactly that. Best-effort closure: if even the bracket append is
    /// refused, the error still names that second refusal and the turn
    /// stays open for the same repair scan.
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
            Ok(_) => "the turn was closed with that tool call unanswered — the next resume or \
                      turn settles the stranded orphan from the ledger"
                .to_owned(),
            Err(closure) => format!("the closing append was refused too ({closure})"),
        };
        session_failure(&SessionError::Persistence {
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
        usage: Option<TokenUsage>,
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
        handle
            .append(events, now_millis())
            .map_err(|error| session_failure(&error))?;
        Ok(TurnReport {
            turn,
            steps,
            final_text: String::new(),
            hit_step_limit: false,
            usage,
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
        usage: Option<TokenUsage>,
    ) -> Result<TurnReport, DriverError> {
        let final_text = text_of(&attempt.content);
        handle
            .append(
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
            )
            .map_err(|error| session_failure(&error))?;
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
            usage,
        })
    }

    /// Close the turn when the step budget is spent: the loop cannot
    /// start another step, so the log closes with the explicit
    /// `max_tokens` reason and the report says the budget — not a
    /// natural stop — ended the turn.
    pub(super) fn close_step_budget(
        handle: &SessionHandle,
        turn: TurnId,
        steps: usize,
        usage: Option<TokenUsage>,
    ) -> Result<TurnReport, DriverError> {
        handle
            .append(
                vec![SessionEventData::TurnEnd {
                    turn,
                    reason: TurnEndReason::MaxTokens,
                }],
                now_millis(),
            )
            .map_err(|error| session_failure(&error))?;
        Ok(TurnReport {
            turn,
            steps,
            final_text: String::new(),
            hit_step_limit: true,
            usage,
        })
    }

    /// Close the turn on a finish reason the loop cannot drive on
    /// (neither tool calls nor a natural stop): record the attempt as
    /// `assistant/attempt` (never user-visible history), close every
    /// bracket, and settle honestly with an error turn/end.
    pub(super) fn close_on_unexpected_finish(
        handle: &SessionHandle,
        turn: TurnId,
        step: StepId,
        steps: usize,
        fatal: &prax_contract::llm::FinishReason,
        usage: Option<TokenUsage>,
    ) -> Result<TurnReport, DriverError> {
        handle
            .append(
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
                                kind: prax_contract::llm::FailureKind::Other,
                                status: None,
                                provider_request_id: None,
                                retry_after: None,
                            },
                        },
                    },
                ],
                now_millis(),
            )
            .map_err(|error| session_failure(&error))?;
        Ok(TurnReport {
            turn,
            steps,
            final_text: String::new(),
            hit_step_limit: false,
            usage,
        })
    }

    /// Settle one tool step's execution half: run the ledgered batch
    /// (which may block for minutes on a human approval — the blocking
    /// pool, never a runtime worker), append every settled result, then
    /// tell the live sink what settled — one [`TurnEvent::ToolResult`]
    /// per call, AFTER its ledger append (the log is the truth; the
    /// stream follows it). The speak-and-ledger half is
    /// [`speak_and_ledger_calls`].
    #[expect(
        clippy::too_many_arguments,
        reason = "each parameter is a distinct settlement input (agent, session handle, \
                  turn/step, snapshot, ledgered calls, cancel token, live sink); grouping \
                  them would hide the ToolBatch assembly"
    )]
    pub(super) async fn run_tool_batch(
        &self,
        agent: AgentId,
        handle: &SessionHandle,
        (turn, step): (TurnId, StepId),
        snapshot: &prax_contract::tool::ToolSnapshot,
        batch_calls: Vec<prax_contract::tool::ToolCall>,
        token: &CancellationToken,
        sink: &mut TurnSink<'_>,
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
            .map_err(|error| DriverError::Infrastructure {
                detail: format!("tool execution task panicked: {error}"),
            })?;
        let mut result_events = Vec::new();
        let mut settled_tails: Vec<(ToolCallId, String)> = Vec::new();
        let mut call_ids: Vec<String> = Vec::new();
        for SettledCall { call, outcome } in settled {
            call_ids.push(call.0.clone());
            settled_tails.push((call.clone(), result_body_tail(&outcome)));
            result_events.push(SessionEventData::ToolResult {
                turn,
                step,
                call,
                outcome,
                surface: DerivedSurface {
                    op: SurfaceOp::Append,
                },
            });
        }
        if result_events.is_empty() {
            return Ok(());
        }
        if let Err(failure) = handle.append(result_events, now_millis()) {
            // EXECUTE-half settlement death: the executor already
            // returned, so every effect dispatched — this is not a
            // "crash before it executed" situation. Leaving the turn
            // open would send the TurnOpen self-heal here, and the
            // orphan scan would write exactly that false story over
            // landed effects; a model that believes it re-issues and
            // doubles the effect. Close the turn like the speak half
            // does, then surface the refusal. If the closing append
            // is refused too, the error names it and the turn stays
            // open — the evidence-aware resume scan then settles the
            // orphans honestly once the store recovers.
            return Err(ReactDriver::close_turn_on_settlement_death(
                handle,
                turn,
                step,
                &call_ids.join(", "),
                &failure,
            ));
        }
        // Landed (committed) — tell the live observer in landing order,
        // one event per settled call. The ledger append came first: a
        // stream that shows a result the log refuses would lie.
        for (call, body_tail) in settled_tails {
            emit_turn_event(sink, TurnEvent::ToolResult { call, body_tail });
        }
        Ok(())
    }
}

/// Refuse, BEFORE any dispatch, the calls that leave the child turn's
/// allowed tool set, settle each with an honest `Forbidden` result the
/// model reads on the next request, and return the dispatchable
/// remainder in model order. `None` allows everything — the
/// unrestricted default passes the batch through untouched,
/// byte-identical to the pre-restriction behavior. Each refusal also
/// tells the live sink ([`TurnEvent::ToolResult`]) once its ledger
/// append lands — the call's `ToolCall` already streamed, so the block
/// must settle too.
///
/// # Errors
///
/// [`DriverError::Session`] when the refusal batch is refused — the
/// caller sees why and the turn closes on that failure.
pub(super) fn settle_disallowed_calls(
    handle: &SessionHandle,
    (turn, step): (TurnId, StepId),
    batch_calls: Vec<ToolCall>,
    allowed: Option<&[String]>,
    sink: &mut TurnSink<'_>,
) -> Result<Vec<ToolCall>, DriverError> {
    let Some(allowed) = allowed else {
        return Ok(batch_calls);
    };
    let (dispatchable, refused): (Vec<_>, Vec<_>) = batch_calls
        .into_iter()
        .partition(|call| allowed.iter().any(|name| *name == call.name.to_string()));
    if refused.is_empty() {
        return Ok(dispatchable);
    }
    let mut refusals = Vec::new();
    let mut refusal_tails: Vec<(ToolCallId, String)> = Vec::new();
    for call in refused {
        let name = call.name.to_string();
        let refusal = format!("tool `{name}` is not allowed for this child turn");
        let outcome = ToolOutcome::Failed {
            error: Error::Forbidden {
                scope: prax_contract::error::Scope(refusal.clone()),
            },
            content: vec![ContentBlock::Text { text: refusal }],
        };
        refusal_tails.push((call.call_id.clone(), result_body_tail(&outcome)));
        refusals.push(SessionEventData::ToolResult {
            turn,
            step,
            call: call.call_id,
            outcome,
            surface: DerivedSurface {
                op: SurfaceOp::Append,
            },
        });
    }
    handle
        .append(refusals, now_millis())
        .map_err(|error| session_failure(&error))?;
    // Landed (committed) — settle the streamed blocks in landing order.
    for (call, body_tail) in refusal_tails {
        emit_turn_event(sink, TurnEvent::ToolResult { call, body_tail });
    }
    Ok(dispatchable)
}

/// The CASE-HONEST settlement for one orphan tool call: execution
/// evidence committed after `anchor` (the seq the call landed at) means
/// the effect MAY have landed — "interrupted before execution" would be
/// false, and a re-issue could double the effect. Dispatch markers name
/// an external-effect operation; child lineage records (`subagent/*`,
/// `workflow/*`) name a delegation that went out — a landed child, whose
/// settlement died parent-side. Attribution is deliberately
/// conservative: a parallel sibling's evidence can sit after this call's
/// ledgering, so evidence here reads "treat as landed and reconcile"
/// (the safe direction), never proof this exact call ran.
fn orphan_settlement(
    dispatched: &[(SessionSeq, OperationId)],
    child_effect: &[(SessionSeq, &'static str)],
    anchor: SessionSeq,
) -> ToolOutcome {
    let landed_text = "the tool call was dispatched before the interruption; its effect may \
                       have landed, but its settlement could not be recorded — treat the \
                       effect as landed and reconcile before re-issuing";
    if let Some((_, operation)) = dispatched.iter().find(|(at, _)| at > &anchor) {
        return ToolOutcome::Failed {
            error: Error::UnknownEffect {
                operation: operation.clone(),
                last_observed: None,
            },
            content: vec![ContentBlock::Text {
                text: landed_text.to_owned(),
            }],
        };
    }
    if let Some((_, what)) = child_effect.iter().find(|(at, _)| at > &anchor) {
        return ToolOutcome::Failed {
            error: Error::Conflict {
                reason: SafeString(format!(
                    "{what} record committed after this call was ledgered, and its settlement \
                     was lost to the crash"
                )),
            },
            content: vec![ContentBlock::Text {
                text: landed_text.to_owned(),
            }],
        };
    }
    ToolOutcome::Failed {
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
    }
}

/// The speak-and-ledger half of a tool step: commit the assistant
/// message AND every `ToolCall` it carries in ONE atomic append (the
/// store path is all-or-nothing: validate the whole batch, persist,
/// then commit — a crash or a refusal can no longer land between the
/// message and its call ledgerings and leave a `tool_use` with no
/// `ToolCall` event), then tell the live sink what landed (the
/// message's text first, then each tool call — before execution, so a
/// UI shows the call mid-turn), and collect the executor batch in model
/// order. Malformed arguments settle as their own failed result and
/// never reach the batch (RT-6).
pub(super) fn speak_and_ledger_calls(
    handle: &SessionHandle,
    (turn, step): (TurnId, StepId),
    attempt: &AssembledAttempt,
    sink: &mut TurnSink<'_>,
) -> Result<Vec<prax_contract::tool::ToolCall>, DriverError> {
    // The assistant message with its tool calls becomes history in one
    // commit — no window between "message landed" and "calls ledgered".
    let mut ledger = vec![SessionEventData::AssistantMessage {
        turn,
        step,
        attempt: prax_contract::session::AttemptId(1),
        content: attempt.content.clone(),
        usage: attempt.usage,
        surface: AssistantSurface {
            op: SurfaceOp::Append,
        },
    }];
    for block in &attempt.content {
        if let ContentBlock::ToolCall {
            id,
            name,
            arguments,
        } = block
        {
            ledger.push(SessionEventData::ToolCall {
                turn,
                step,
                call: ToolCallId(id.0.clone()),
                name: name.clone(),
                arguments: arguments.clone(),
            });
        }
    }
    handle
        .append(ledger, now_millis())
        .map_err(|error| session_failure(&error))?;
    // Landed (committed) — tell the live observer in landing order: the
    // spoken text first, then each call AS IT IS LEDGERED (before
    // execution, so a UI shows the tool block mid-turn rather than
    // after settlement).
    let spoken = text_of(&attempt.content);
    if !spoken.is_empty() {
        emit_turn_event(sink, TurnEvent::AssistantText { text: spoken });
    }
    // Each call is then executed and settled in order.
    let mut batch_calls = Vec::new();
    for block in &attempt.content {
        if let ContentBlock::ToolCall {
            id,
            name,
            arguments,
        } = block
        {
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
                    let outcome = ToolOutcome::Failed {
                        error: Error::InvalidInput {
                            detail: SafeString(format!(
                                "model tool arguments were not valid JSON: {error}"
                            )),
                        },
                        content: vec![ContentBlock::Text {
                            text: format!(
                                "tool `{name}` was called with invalid JSON arguments; \
                                 re-issue the call with well-formed JSON"
                            ),
                        }],
                    };
                    let body_tail = result_body_tail(&outcome);
                    let failed = vec![SessionEventData::ToolResult {
                        turn,
                        step,
                        call: ToolCallId(id.0.clone()),
                        outcome,
                        surface: DerivedSurface {
                            op: SurfaceOp::Append,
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
                    // Landed (committed) — the streamed block settles too.
                    emit_turn_event(
                        sink,
                        TurnEvent::ToolResult {
                            call: ToolCallId(id.0.clone()),
                            body_tail,
                        },
                    );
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

/// The byte cap of a streamed tool result's body tail: a huge output
/// must not flood the live stream, so only the tail travels (the full
/// body stays in the ledger).
const TOOL_RESULT_TAIL_BYTES: usize = 2 * 1024;

/// Cut `text` to at most `cap` trailing bytes without splitting a
/// UTF-8 character (a boundary exists at 0, so the scan always
/// terminates).
pub(super) fn char_safe_tail(text: &str, cap: usize) -> &str {
    if text.len() <= cap {
        return text;
    }
    let mut start = text.len() - cap;
    while !text.is_char_boundary(start) {
        start -= 1;
    }
    &text[start..]
}

/// The streamed tail of one settled outcome's model-visible body: its
/// text blocks joined, cut to [`TOOL_RESULT_TAIL_BYTES`] at a character
/// boundary; empty when the outcome carries no text.
fn result_body_tail(outcome: &ToolOutcome) -> String {
    let body = match outcome {
        ToolOutcome::Succeeded { content, .. } | ToolOutcome::Failed { content, .. } => {
            text_of(content)
        }
        // `NotStarted`, `UnknownEffect`, and anything the
        // `#[non_exhaustive]` outcome set adds later carry no
        // model-visible body to stream.
        _ => String::new(),
    };
    char_safe_tail(&body, TOOL_RESULT_TAIL_BYTES).to_owned()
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
