//! DSH-style wire format for session events (one JSON object per log line).
//!
//! Every [`SessionEventData`] variant maps to a stable wire tag (the
//! `crate::session::tags` constants, e.g. `turn/start`). A line
//! looks like:
//!
//! ```json
//! {"seq":0,"time":1700000000000,"event":"turn/start","data":{"turn":1}}
//! ```
//!
//! Message-carrying variants hoist their surface intent to a `surface` key
//! on the line. Nested families (`operation/*`, `approval/*`, …) keep the
//! variant payload in `data` in its natural serde shape. An unrecognized tag
//! deserializes into [`SessionEventData::Unknown`] and keeps its payload
//! losslessly, so a log written by a newer build still replays; whether an
//! unknown event may be skipped is the reader's decision via `ignorable`.

use crate::session::tags as tag;
use crate::session::{AttemptId, SessionSeq, StepId, TurnId};
use crate::session::{SessionEvent, SessionEventData};

use crate::session::WireError;

/// Tag for a variant this build does not know: the line reads back as an
/// `Unknown` event instead of failing the whole log.
pub const UNKNOWN_VARIANT_TAG: &str = "prax/unknown-variant";

/// Serialize one committed event as a single JSONL line (no trailing
/// newline).
///
/// # Errors
///
/// Returns [`WireError::NotSerializable`] when the payload cannot be
/// represented as JSON (the contract types guard against this, so it
/// signals a contract violation).
pub fn to_line(event: &SessionEvent) -> Result<String, WireError> {
    let mut line = serde_json::json!({
        "seq": event.seq.0,
        "time": event.time.0,
        "event": tag_of(&event.data),
        "data": payload_of(&event.data)?,
    });
    if let Some(surface) = surface_of(&event.data)? {
        line["surface"] = surface;
    }
    serde_json::to_string(&line).map_err(|error| not_serializable(&error))
}

/// Deserialize one JSONL line back into an event. Unknown tags become
/// [`SessionEventData::Unknown`] with `ignorable: true` (the writer of such
/// a line opted out of mandatory reconstruction).
///
/// # Errors
///
/// Returns [`WireError::BadWire`] when the line is not valid JSON or not
/// a well-formed event envelope.
pub fn from_line(line: &str) -> Result<SessionEvent, WireError> {
    let value: serde_json::Value =
        serde_json::from_str(line).map_err(|error| WireError::BadWire {
            detail: error.to_string(),
        })?;
    let object = value
        .as_object()
        .ok_or_else(|| bad("line is not a JSON object"))?;
    let seq = object
        .get("seq")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| bad("missing `seq`"))?;
    let time = object
        .get("time")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| bad("missing `time`"))?;
    let wire_tag = object
        .get("event")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| bad("missing `event` tag"))?
        .to_owned();
    let data = object
        .get("data")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    let surface = object
        .get("surface")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    Ok(SessionEvent {
        seq: SessionSeq(seq),
        time: crate::session::Timestamp(time),
        data: data_from_wire(&wire_tag, data, surface)?,
    })
}

/// The wire tag of one event variant.
#[must_use]
pub fn tag_of(data: &SessionEventData) -> String {
    match data {
        SessionEventData::TurnStart { .. } => tag::TURN_START,
        SessionEventData::TurnEnd { .. } => tag::TURN_END,
        SessionEventData::StepStart { .. } => tag::STEP_START,
        SessionEventData::StepEnd { .. } => tag::STEP_END,
        SessionEventData::UserMessage { .. } => tag::USER_MESSAGE,
        SessionEventData::SystemMessage { .. } => tag::SYSTEM_MESSAGE,
        SessionEventData::AssistantMessage { .. } => tag::ASSISTANT_MESSAGE,
        SessionEventData::AssistantAttempt { .. } => tag::ASSISTANT_ATTEMPT,
        SessionEventData::ToolCall { .. } => tag::TOOL_CALL,
        SessionEventData::ToolResult { .. } => tag::TOOL_RESULT,
        SessionEventData::Compaction { .. } => tag::COMPACTION,
        SessionEventData::Operation(event) => match event {
            crate::session::OperationEvent::Intent { .. } => tag::OPERATION_INTENT,
            crate::session::OperationEvent::Dispatched { .. } => tag::OPERATION_DISPATCHED,
            crate::session::OperationEvent::Settled { .. } => tag::OPERATION_SETTLED,
        },
        SessionEventData::Approval(event) => match event {
            crate::session::ApprovalEvent::Requested { .. } => tag::APPROVAL_REQUESTED,
            crate::session::ApprovalEvent::Decided { .. } => tag::APPROVAL_DECIDED,
        },
        SessionEventData::Subagent(event) => match event {
            crate::session::SubagentEvent::Activated { .. } => tag::SUBAGENT_ACTIVATED,
            crate::session::SubagentEvent::Settled { .. } => tag::SUBAGENT_SETTLED,
        },
        SessionEventData::Workflow(event) => match event {
            crate::session::WorkflowEvent::Started { .. } => tag::WORKFLOW_STARTED,
            crate::session::WorkflowEvent::NodeSettled { .. } => tag::WORKFLOW_NODE_SETTLED,
            crate::session::WorkflowEvent::Settled { .. } => tag::WORKFLOW_SETTLED,
        },
        SessionEventData::Unknown { tag, .. } => return tag.clone(),
    }
    .to_owned()
}

fn payload_of(data: &SessionEventData) -> Result<serde_json::Value, WireError> {
    Ok(match data {
        SessionEventData::TurnStart { turn } => serde_json::json!({ "turn": turn.0 }),
        SessionEventData::TurnEnd { turn, reason } => serde_json::json!({
            "turn": turn.0,
            "reason": serde_json::to_value(reason).map_err(|error| not_serializable(&error))?,
        }),
        SessionEventData::StepStart { turn, step } | SessionEventData::StepEnd { turn, step } => {
            serde_json::json!({ "turn": turn.0, "step": step.0 })
        }
        SessionEventData::UserMessage { message, .. } => {
            serde_json::to_value(message).map_err(|error| not_serializable(&error))?
        }
        SessionEventData::SystemMessage { message, .. } => {
            serde_json::json!({ "message": message })
        }
        SessionEventData::AssistantMessage {
            turn,
            step,
            attempt,
            content,
            usage,
            ..
        } => serde_json::json!({
            "turn": turn.0,
            "step": step.0,
            "attempt": attempt.0,
            "content": serde_json::to_value(content).map_err(|error| not_serializable(&error))?,
            "usage": usage,
        }),
        SessionEventData::AssistantAttempt {
            turn,
            step,
            attempt,
        } => serde_json::json!({ "turn": turn.0, "step": step.0, "attempt": attempt.0 }),
        SessionEventData::ToolCall {
            turn,
            step,
            call,
            name,
            arguments,
        } => serde_json::json!({
            "turn": turn.0,
            "step": step.0,
            "call": call.0,
            "name": name,
            "arguments": arguments,
        }),
        SessionEventData::ToolResult {
            turn,
            step,
            call,
            outcome,
            ..
        } => serde_json::json!({
            "turn": turn.0,
            "step": step.0,
            "call": call.0,
            "outcome": serde_json::to_value(outcome).map_err(|error| not_serializable(&error))?,
        }),
        SessionEventData::Operation(event) => {
            serde_json::to_value(event).map_err(|error| not_serializable(&error))?
        }
        SessionEventData::Approval(event) => {
            serde_json::to_value(event).map_err(|error| not_serializable(&error))?
        }
        SessionEventData::Subagent(event) => {
            serde_json::to_value(event).map_err(|error| not_serializable(&error))?
        }
        SessionEventData::Workflow(event) => {
            serde_json::to_value(event).map_err(|error| not_serializable(&error))?
        }
        SessionEventData::Unknown { payload, .. } => payload.clone(),
        SessionEventData::Compaction {
            compaction,
            through_seq,
            summary,
        } => serde_json::json!({
            "compaction": compaction.0,
            "through_seq": through_seq.0,
            "summary": summary,
        }),
    })
}

fn surface_of(data: &SessionEventData) -> Result<Option<serde_json::Value>, WireError> {
    let surface = match data {
        SessionEventData::UserMessage { surface, .. }
        | SessionEventData::SystemMessage { surface, .. }
        | SessionEventData::ToolResult { surface, .. } => {
            serde_json::to_value(surface).map_err(|error| not_serializable(&error))?
        }
        SessionEventData::AssistantMessage { surface, .. } => {
            serde_json::to_value(surface).map_err(|error| not_serializable(&error))?
        }
        _ => return Ok(None),
    };
    Ok(Some(surface))
}

fn data_from_wire(
    wire_tag: &str,
    data: serde_json::Value,
    surface: serde_json::Value,
) -> Result<SessionEventData, WireError> {
    Ok(match wire_tag {
        tag::TURN_START => SessionEventData::TurnStart {
            turn: TurnId(u64_field(&data, "turn")?),
        },
        tag::TURN_END => SessionEventData::TurnEnd {
            turn: TurnId(u64_field(&data, "turn")?),
            reason: serde_json::from_value(field(&data, "reason")?.clone())
                .map_err(|error| bad(error.to_string()))?,
        },
        tag::STEP_START | tag::STEP_END => step_event(wire_tag, &data)?,
        tag::USER_MESSAGE | tag::SYSTEM_MESSAGE => message_event(wire_tag, data, surface)?,
        tag::ASSISTANT_MESSAGE => SessionEventData::AssistantMessage {
            turn: TurnId(u64_field(&data, "turn")?),
            step: StepId(u64_field(&data, "step")?),
            attempt: AttemptId(u64_field(&data, "attempt")?),
            content: serde_json::from_value(field(&data, "content")?.clone())
                .map_err(|error| bad(error.to_string()))?,
            usage: serde_json::from_value(field(&data, "usage")?.clone())
                .map_err(|error| bad(error.to_string()))?,
            surface: serde_json::from_value(surface).map_err(|error| bad(error.to_string()))?,
        },
        tag::ASSISTANT_ATTEMPT => SessionEventData::AssistantAttempt {
            turn: TurnId(u64_field(&data, "turn")?),
            step: StepId(u64_field(&data, "step")?),
            attempt: AttemptId(u64_field(&data, "attempt")?),
        },
        tag::TOOL_CALL => SessionEventData::ToolCall {
            turn: TurnId(u64_field(&data, "turn")?),
            step: StepId(u64_field(&data, "step")?),
            call: crate::tool::ToolCallId(
                field(&data, "call")?
                    .as_str()
                    .ok_or_else(|| bad("`call` must be a string"))?
                    .to_owned(),
            ),
            name: field(&data, "name")?
                .as_str()
                .ok_or_else(|| bad("`name` must be a string"))?
                .to_owned(),
            arguments: field(&data, "arguments")?
                .as_str()
                .ok_or_else(|| bad("`arguments` must be a string"))?
                .to_owned(),
        },
        tag::TOOL_RESULT => SessionEventData::ToolResult {
            turn: TurnId(u64_field(&data, "turn")?),
            step: StepId(u64_field(&data, "step")?),
            call: crate::tool::ToolCallId(
                field(&data, "call")?
                    .as_str()
                    .ok_or_else(|| bad("`call` must be a string"))?
                    .to_owned(),
            ),
            outcome: serde_json::from_value(field(&data, "outcome")?.clone())
                .map_err(|error| bad(error.to_string()))?,
            surface: serde_json::from_value(surface).map_err(|error| bad(error.to_string()))?,
        },
        tag::OPERATION_INTENT => family_event::<crate::session::OperationEvent>(data, "Intent")?,
        tag::OPERATION_DISPATCHED => {
            family_event::<crate::session::OperationEvent>(data, "Dispatched")?
        }
        tag::OPERATION_SETTLED => family_event::<crate::session::OperationEvent>(data, "Settled")?,
        tag::APPROVAL_REQUESTED => {
            family_event::<crate::session::ApprovalEvent>(data, "Requested")?
        }
        tag::APPROVAL_DECIDED => family_event::<crate::session::ApprovalEvent>(data, "Decided")?,
        tag::SUBAGENT_ACTIVATED => {
            family_event::<crate::session::SubagentEvent>(data, "Activated")?
        }
        tag::SUBAGENT_SETTLED => family_event::<crate::session::SubagentEvent>(data, "Settled")?,
        tag::WORKFLOW_STARTED => family_event::<crate::session::WorkflowEvent>(data, "Started")?,
        tag::WORKFLOW_NODE_SETTLED => {
            family_event::<crate::session::WorkflowEvent>(data, "NodeSettled")?
        }
        tag::WORKFLOW_SETTLED => family_event::<crate::session::WorkflowEvent>(data, "Settled")?,
        other => SessionEventData::Unknown {
            tag: other.to_owned(),
            payload: data,
            ignorable: true,
        },
    })
}

/// Deserialize a nested family enum from its `data` payload. `to_line`
/// writes these in their natural externally-tagged shape
/// (`{"Intent":{..}}`); a flat object is wrapped with `variant` so logs
/// written either way read back.
fn family_event<T>(data: serde_json::Value, variant: &str) -> Result<SessionEventData, WireError>
where
    T: serde::de::DeserializeOwned + Into<SessionEventData>,
{
    let value = if data.as_object().is_some_and(|map| map.len() == 1) {
        data
    } else {
        serde_json::json!({ variant: data })
    };
    let event: T = serde_json::from_value(value).map_err(|error| bad(error.to_string()))?;
    Ok(event.into())
}

/// Parse a `user/message` or `system/message` line.
fn message_event(
    wire_tag: &str,
    data: serde_json::Value,
    surface: serde_json::Value,
) -> Result<SessionEventData, WireError> {
    let surface = serde_json::from_value(surface).map_err(|error| bad(error.to_string()))?;
    Ok(if wire_tag == tag::USER_MESSAGE {
        SessionEventData::UserMessage {
            message: serde_json::from_value(data).map_err(|error| bad(error.to_string()))?,
            surface,
        }
    } else {
        SessionEventData::SystemMessage {
            message: field(&data, "message")?
                .as_str()
                .ok_or_else(|| bad("`message` must be a string"))?
                .to_owned(),
            surface,
        }
    })
}

/// Parse a `step/start` or `step/end` line (both share the same fields).
fn step_event(wire_tag: &str, data: &serde_json::Value) -> Result<SessionEventData, WireError> {
    let turn = TurnId(u64_field(data, "turn")?);
    let step = StepId(u64_field(data, "step")?);
    Ok(if wire_tag == tag::STEP_START {
        SessionEventData::StepStart { turn, step }
    } else {
        SessionEventData::StepEnd { turn, step }
    })
}

fn u64_field(data: &serde_json::Value, name: &str) -> Result<u64, WireError> {
    field(data, name)?
        .as_u64()
        .ok_or_else(|| bad(format!("`{name}` must be a number")))
}

fn field<'a>(data: &'a serde_json::Value, name: &str) -> Result<&'a serde_json::Value, WireError> {
    data.get(name)
        .ok_or_else(|| bad(format!("missing `{name}`")))
}

fn not_serializable(error: &serde_json::Error) -> WireError {
    WireError::NotSerializable {
        detail: error.to_string(),
    }
}

fn bad(detail: impl Into<String>) -> WireError {
    WireError::BadWire {
        detail: detail.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::{ContentBlock, ContentBlocks, RequestMessage};
    use crate::session::{DerivedSurface, SurfaceOp};

    #[test]
    fn turn_start_line_has_dsh_tag() {
        let event = SessionEvent {
            seq: SessionSeq(0),
            time: crate::session::Timestamp(7),
            data: SessionEventData::TurnStart { turn: TurnId(1) },
        };
        let line = to_line(&event).expect("serializes");
        assert_eq!(
            line, // serde_json emits object keys in sorted order; the golden line pins that
            // exact deterministic output.
            r#"{"data":{"turn":1},"event":"turn/start","seq":0,"time":7}"#,
            "golden line format"
        );
        assert_eq!(from_line(&line).expect("reads back"), event);
    }

    #[test]
    fn user_message_carries_surface_at_line_level() {
        let event = SessionEvent {
            seq: SessionSeq(1),
            time: crate::session::Timestamp(9),
            data: SessionEventData::UserMessage {
                message: RequestMessage::User {
                    content: ContentBlocks::from(vec![ContentBlock::Text {
                        text: "hello".to_owned(),
                    }]),
                },
                surface: DerivedSurface {
                    op: SurfaceOp::Append,
                    source_event_seqs: vec![],
                },
            },
        };
        let line = to_line(&event).expect("serializes");
        let back = from_line(&line).expect("reads back");
        assert_eq!(back, event, "line was {line}");
    }

    #[test]
    fn unknown_tag_round_trips_losslessly() {
        let line = r#"{"seq":5,"time":1,"event":"plugin/telemetry","data":{"v":2},"surface":null}"#;
        let event = from_line(line).expect("reads back");
        assert!(matches!(
            &event.data,
            SessionEventData::Unknown { tag, payload, ignorable: true }
                if tag == "plugin/telemetry" && payload == &serde_json::json!({"v": 2})
        ));
        let written = to_line(&event).expect("serializes");
        assert_eq!(from_line(&written).expect("reads back"), event);
    }

    #[test]
    fn tool_call_and_operation_round_trip() {
        use crate::auth::PrincipalId;
        use crate::error::PolicyRef;
        use crate::session::{AgentId, OperationId};
        let events = vec![
            SessionEventData::ToolCall {
                turn: TurnId(1),
                step: StepId(1),
                call: crate::tool::ToolCallId("call_1".to_owned()),
                name: "tool-shell/bash".to_owned(),
                arguments: "{\"cmd\":\"ls\"}".to_owned(),
            },
            SessionEventData::Operation(crate::session::OperationEvent::Intent {
                operation: OperationId(uuid::Uuid::new_v4()),
                input_hash: "deadbeef".to_owned(),
                actor: PrincipalId("alice".to_owned()),
                policy: PolicyRef("policy:1".to_owned()),
                parent: (
                    AgentId(uuid::Uuid::new_v4()),
                    crate::session::SessionId(uuid::Uuid::new_v4()),
                ),
            }),
        ];
        for (seq, data) in events.into_iter().enumerate() {
            let event = SessionEvent {
                seq: SessionSeq(u64::try_from(seq).expect("enumerate index fits u64")),
                time: crate::session::Timestamp(1),
                data,
            };
            let line = to_line(&event).expect("serializes");
            assert_eq!(
                from_line(&line).expect("reads back"),
                event,
                "line was {line}"
            );
        }
    }
}
