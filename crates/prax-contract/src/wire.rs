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
//!
//! An unknown event never serializes under its inner tag: that line would be
//! byte-identical to a genuine event of that tag, and a replay would invent
//! a committed fact from it. It escapes under [`UNKNOWN_VARIANT_TAG`] with
//! `data` `{"tag","payload","ignorable"}` — plus the `surface` key when the
//! unknown variant carried one. Replaying an escape line whose flag is
//! `false` fails with [`WireError::UnknownMandatoryVariant`]; unknown tags
//! in direct form (lines written by older builds) read back as ignorable.
//! Known tags never carry a surface outside the message family today.

use crate::session::tags as tag;
use crate::session::{AttemptId, SessionSeq, StepId, TurnId};
use crate::session::{SessionEvent, SessionEventData};

use crate::session::WireError;

/// Tag for a variant this build does not know: the line reads back as an
/// `Unknown` event instead of failing the whole log.
pub const UNKNOWN_VARIANT_TAG: &str = "prax/unknown-variant";

/// Serialize one committed event as a single JSONL line (no trailing
/// newline). An unknown event escapes under [`UNKNOWN_VARIANT_TAG`] (see
/// the module docs: its inner tag would otherwise spoof a genuine line).
///
/// # Errors
///
/// Returns [`WireError::NotSerializable`] when the payload cannot be
/// represented as JSON (the contract types guard against this, so it
/// signals a contract violation).
pub fn to_line(event: &SessionEvent) -> Result<String, WireError> {
    if let SessionEventData::Unknown {
        tag,
        payload,
        ignorable,
        surface,
    } = &event.data
    {
        let mut line = serde_json::json!({
            "seq": event.seq.0,
            "time": event.time.0,
            "event": UNKNOWN_VARIANT_TAG,
            "data": {
                "tag": tag,
                "payload": payload,
                "ignorable": ignorable,
            },
        });
        if let Some(surface) = surface {
            line["surface"] = surface.clone();
        }
        return serde_json::to_string(&line).map_err(|error| not_serializable(&error));
    }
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
/// [`SessionEventData::Unknown`]: escape lines ([`UNKNOWN_VARIANT_TAG`])
/// carry the inner tag, payload, and mandatory flag, and a mandatory
/// (`ignorable: false`) one is refused; unknown tags in direct form (lines
/// written by older builds, which never recorded a flag) read back as
/// ignorable.
///
/// # Errors
///
/// Returns [`WireError::BadWire`] when the line is not valid JSON or not
/// a well-formed event envelope, and
/// [`WireError::UnknownMandatoryVariant`] when an escape line carries
/// `ignorable: false`.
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
        SessionEventData::Todo(_) => tag::TODO_STATE,
        SessionEventData::Rewound { .. } => tag::FILE_REWOUND,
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
        SessionEventData::Todo(items) => {
            serde_json::to_value(items).map_err(|error| not_serializable(&error))?
        }
        // Externally tagged, like every `Operation` family payload: the
        // family codec (`family_event`) parses the variant key back.
        SessionEventData::Rewound { operation } => serde_json::json!({
            "Rewound": { "operation": operation.0 }
        }),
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
            call: tool_call_id(&data)?,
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
            call: tool_call_id(&data)?,
            outcome: serde_json::from_value(field(&data, "outcome")?.clone())
                .map_err(|error| bad(error.to_string()))?,
            surface: serde_json::from_value(surface).map_err(|error| bad(error.to_string()))?,
        },
        tag::COMPACTION => compaction_event(&data)?,
        tag::TODO_STATE => family_event::<crate::session::TodoList>(
            &data,
            "Todo",
            // The family's documented flat shape: `payload_of` writes the
            // bare `TodoList` (`{"items": [...]}`), and `TodoList` being a
            // struct can never parse the externally-tagged shape an
            // unwrapped key would take — so the flat form is the one
            // recoverable read.
            Some(|data: &serde_json::Value| {
                serde_json::from_value::<crate::session::TodoList>(data.clone()).ok()
            }),
        )?,
        tag::FILE_REWOUND => {
            family_event::<crate::session::OperationEvent>(&data, "Rewound", None)?
        }
        tag::OPERATION_INTENT => {
            family_event::<crate::session::OperationEvent>(&data, "Intent", None)?
        }
        tag::OPERATION_DISPATCHED => family_event::<crate::session::OperationEvent>(
            &data,
            "Dispatched",
            Some(flat_operation_dispatched),
        )?,
        tag::OPERATION_SETTLED => {
            family_event::<crate::session::OperationEvent>(&data, "Settled", None)?
        }
        tag::APPROVAL_REQUESTED => {
            family_event::<crate::session::ApprovalEvent>(&data, "Requested", None)?
        }
        tag::APPROVAL_DECIDED => {
            family_event::<crate::session::ApprovalEvent>(&data, "Decided", None)?
        }
        tag::SUBAGENT_ACTIVATED => {
            family_event::<crate::session::SubagentEvent>(&data, "Activated", None)?
        }
        tag::SUBAGENT_SETTLED => {
            family_event::<crate::session::SubagentEvent>(&data, "Settled", None)?
        }
        tag::WORKFLOW_STARTED => {
            family_event::<crate::session::WorkflowEvent>(&data, "Started", None)?
        }
        tag::WORKFLOW_NODE_SETTLED => {
            family_event::<crate::session::WorkflowEvent>(&data, "NodeSettled", None)?
        }
        tag::WORKFLOW_SETTLED => {
            family_event::<crate::session::WorkflowEvent>(&data, "Settled", None)?
        }
        UNKNOWN_VARIANT_TAG => unknown_event(&data, surface)?,
        other => SessionEventData::Unknown {
            tag: other.to_owned(),
            payload: data,
            ignorable: true,
            surface: nullable_surface(surface),
        },
    })
}

/// Parse an escape line ([`UNKNOWN_VARIANT_TAG`]): the inner tag, payload,
/// and mandatory flag travel inside `data`; the surface, when present,
/// stays on the envelope. A mandatory (`ignorable: false`) unknown event is
/// refused — the reader may not silently reconstruct it.
fn unknown_event(
    data: &serde_json::Value,
    surface: serde_json::Value,
) -> Result<SessionEventData, WireError> {
    let tag = field(data, "tag")?
        .as_str()
        .ok_or_else(|| bad("`tag` must be a string"))?
        .to_owned();
    let payload = field(data, "payload")?.clone();
    // Lines written before the flag existed carry no `ignorable` key;
    // absent means ignorable.
    let ignorable = data
        .get("ignorable")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(true);
    if !ignorable {
        return Err(WireError::UnknownMandatoryVariant(tag));
    }
    Ok(SessionEventData::Unknown {
        tag,
        payload,
        ignorable: true,
        surface: nullable_surface(surface),
    })
}

/// The line's `surface` envelope key, or `None` when it is absent/null.
fn nullable_surface(surface: serde_json::Value) -> Option<serde_json::Value> {
    if surface.is_null() {
        None
    } else {
        Some(surface)
    }
}

/// Deserialize a nested family enum from its `data` payload. `to_line`
/// writes these in their natural externally-tagged shape
/// (`{"Intent":{..}}`); a flat object is wrapped with `variant` so logs
/// written either way read back. The line's TAG owns which family member
/// the line carries: a single-key object parses only when its key IS the
/// expected variant name — a different variant's name is a mismatched
/// line, refused, never silently re-tagged. One documented per-family
/// flat shape (`flat`) may still recover — never a generic guess.
fn family_event<T>(
    data: &serde_json::Value,
    variant: &str,
    flat: Option<fn(&serde_json::Value) -> Option<T>>,
) -> Result<SessionEventData, WireError>
where
    T: serde::de::DeserializeOwned + Into<SessionEventData>,
{
    let single_key = data
        .as_object()
        .filter(|map| map.len() == 1)
        .and_then(|map| map.keys().next())
        .map(String::as_str);
    if let Some(key) = single_key {
        if key == variant {
            return <T as serde::Deserialize>::deserialize(data)
                .map(Into::into)
                .map_err(|error| bad(error.to_string()));
        }
        // The key is not the tag's variant: a field name (`flat` may
        // recover the family's one documented bare shape) or another
        // variant's name — a mismatched line, refused.
        if let Some(event) = flat.and_then(|recover| recover(data)) {
            return Ok(event.into());
        }
        return Err(bad(format!(
            "`{variant}` line carries data variant `{key}`: tag and variant must agree"
        )));
    }
    let wrapped = serde_json::json!({ variant: data });
    serde_json::from_value::<T>(wrapped)
        .map(Into::into)
        .map_err(|error| bad(error.to_string()))
}

/// The one documented flat shape of the operation family: a bare
/// `{"operation": "<uuid>"}` object is a Dispatched record (the family's
/// only single-field variant, whose field name would otherwise be mistaken
/// for an externally-tagged variant name).
fn flat_operation_dispatched(data: &serde_json::Value) -> Option<crate::session::OperationEvent> {
    let operation = data
        .get("operation")?
        .as_str()?
        .parse::<uuid::Uuid>()
        .ok()?;
    Some(crate::session::OperationEvent::Dispatched {
        operation: crate::session::OperationId(operation),
    })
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

/// Parse a `compaction` line: the marker identity, the summarized-up-to
/// seq, and the summary itself.
fn compaction_event(data: &serde_json::Value) -> Result<SessionEventData, WireError> {
    Ok(SessionEventData::Compaction {
        compaction: crate::session::CompactionId(
            field(data, "compaction")?
                .as_str()
                .ok_or_else(|| bad("`compaction` must be a string"))?
                .parse::<uuid::Uuid>()
                .map_err(|error| bad(format!("`compaction` must be a UUID: {error}")))?,
        ),
        through_seq: SessionSeq(u64_field(data, "through_seq")?),
        summary: field(data, "summary")?
            .as_str()
            .ok_or_else(|| bad("`summary` must be a string"))?
            .to_owned(),
    })
}

/// The `call` field shared by `tool/call` and `tool/result` lines.
fn tool_call_id(data: &serde_json::Value) -> Result<crate::tool::ToolCallId, WireError> {
    Ok(crate::tool::ToolCallId(
        field(data, "call")?
            .as_str()
            .ok_or_else(|| bad("`call` must be a string"))?
            .to_owned(),
    ))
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
            SessionEventData::Unknown { tag, payload, ignorable: true, .. }
                if tag == "plugin/telemetry" && payload == &serde_json::json!({"v": 2})
        ));
        let written = to_line(&event).expect("serializes");
        assert_eq!(from_line(&written).expect("reads back"), event);
    }

    #[test]
    fn round_trip_unknown_preserves_mandatory_flag() {
        // Canonical serde shape; no `surface` key, so a log written before
        // that field existed still loads.
        let event: SessionEvent = serde_json::from_str(
            r#"{"seq":3,"time":0,"data":{"Unknown":{"tag":"plugin/urgent","payload":{"v":1},"ignorable":false}}}"#,
        )
        .expect("canonical unknown deserializes");
        let line = to_line(&event).expect("serializes");
        let encoded: serde_json::Value = serde_json::from_str(&line).expect("line is json");
        assert_eq!(
            encoded["event"],
            serde_json::json!(UNKNOWN_VARIANT_TAG),
            "unknown events escape under the dedicated tag, got {line}"
        );
        assert_eq!(
            encoded["data"]["ignorable"],
            serde_json::json!(false),
            "the mandatory flag travels on the line, got {line}"
        );
        assert_eq!(
            encoded["data"]["tag"],
            serde_json::json!("plugin/urgent"),
            "the inner tag travels inside the escape payload, got {line}"
        );
        // Replay refuses the mandatory unknown event instead of silently
        // reconstructing it as ignorable.
        match from_line(&line) {
            Err(WireError::UnknownMandatoryVariant(tag)) => assert_eq!(tag, "plugin/urgent"),
            other => panic!("mandatory unknown line must be refused on replay, got {other:?}"),
        }
        // An ignorable unknown still round-trips, flag included.
        let ignorable: SessionEvent = serde_json::from_str(
            r#"{"seq":4,"time":0,"data":{"Unknown":{"tag":"plugin/telemetry","payload":{"v":2},"ignorable":true}}}"#,
        )
        .expect("canonical unknown deserializes");
        assert_eq!(
            from_line(&to_line(&ignorable).expect("serializes")).expect("reads back"),
            ignorable,
            "ignorable flag survives the round trip"
        );
    }

    #[test]
    fn mandatory_unknown_line_is_refused_on_replay() {
        let refused = format!(
            r#"{{"seq":4,"time":0,"event":"{UNKNOWN_VARIANT_TAG}","data":{{"tag":"plugin/urgent","payload":{{"v":1}},"ignorable":false}}}}"#
        );
        match from_line(&refused) {
            Err(WireError::UnknownMandatoryVariant(tag)) => assert_eq!(tag, "plugin/urgent"),
            other => panic!("mandatory unknown line must be refused on replay, got {other:?}"),
        }
        // A `true` flag — explicit, or absent as on lines written before
        // the flag existed — still reconstructs.
        let ignorable = format!(
            r#"{{"seq":5,"time":0,"event":"{UNKNOWN_VARIANT_TAG}","data":{{"tag":"plugin/telemetry","payload":{{"v":2}},"ignorable":true}}}}"#
        );
        assert!(matches!(
            from_line(&ignorable).expect("reads back").data,
            SessionEventData::Unknown { tag, ignorable: true, .. } if tag == "plugin/telemetry"
        ));
        let flag_absent = format!(
            r#"{{"seq":6,"time":0,"event":"{UNKNOWN_VARIANT_TAG}","data":{{"tag":"plugin/telemetry","payload":{{"v":2}}}}}}"#
        );
        assert!(matches!(
            from_line(&flag_absent).expect("reads back").data,
            SessionEventData::Unknown { tag, ignorable: true, .. } if tag == "plugin/telemetry"
        ));
    }

    #[test]
    fn flat_operation_dispatched_line_parses() {
        let operation = uuid::Uuid::new_v4();
        // Flat shape: a bare `{"operation": "<uuid>"}` payload, whose field
        // name must not be mistaken for an externally-tagged variant name.
        let flat = format!(
            r#"{{"seq":7,"time":0,"event":"operation/dispatched","data":{{"operation":"{operation}"}}}}"#
        );
        assert!(matches!(
            from_line(&flat).expect("flat dispatched line parses").data,
            SessionEventData::Operation(crate::session::OperationEvent::Dispatched {
                operation: crate::session::OperationId(id)
            }) if id == operation
        ));
        // The natural externally-tagged shape keeps parsing.
        let tagged = format!(
            r#"{{"seq":8,"time":0,"event":"operation/dispatched","data":{{"Dispatched":{{"operation":"{operation}"}}}}}}"#
        );
        assert!(matches!(
            from_line(&tagged)
                .expect("tagged dispatched line parses")
                .data,
            SessionEventData::Operation(crate::session::OperationEvent::Dispatched {
                operation: crate::session::OperationId(id)
            }) if id == operation
        ));
        // And a dispatched event round-trips through the wire.
        let committed = SessionEvent {
            seq: SessionSeq(9),
            time: crate::session::Timestamp(0),
            data: SessionEventData::Operation(crate::session::OperationEvent::Dispatched {
                operation: crate::session::OperationId(operation),
            }),
        };
        assert_eq!(
            from_line(&to_line(&committed).expect("serializes")).expect("reads back"),
            committed,
        );
    }

    /// The todo tag round-trips: the wire's written shape (the bare
    /// `TodoList`, `{"items": [...]}`) reads back as the same event —
    /// the family codec's flat recovery. Red on the old read path: the
    /// single-key check refused the bare shape ("tag and variant must
    /// agree") and the wrapped shape could never deserialize a struct,
    /// so no todo line any writer produced could ever be read.
    #[test]
    fn a_todo_line_round_trips() {
        let todo = SessionEvent {
            seq: SessionSeq(11),
            time: crate::session::Timestamp(0),
            data: SessionEventData::Todo(crate::session::TodoList {
                items: vec![
                    crate::session::TodoItem {
                        content: "một".to_owned(),
                        status: crate::session::TodoStatus::Completed,
                    },
                    crate::session::TodoItem {
                        content: "hai".to_owned(),
                        status: crate::session::TodoStatus::Pending,
                    },
                ],
            }),
        };
        let line = to_line(&todo).expect("serializes");
        assert!(
            line.contains("\"items\""),
            "the written shape is the bare list: {line}"
        );
        assert_eq!(from_line(&line).expect("reads back"), todo);
    }

    #[test]
    fn unknown_with_known_tag_does_not_spoof_the_event() {
        let spoof: SessionEvent = serde_json::from_str(
            r#"{"seq":10,"time":0,"data":{"Unknown":{"tag":"turn/start","payload":{"turn":99},"ignorable":true}}}"#,
        )
        .expect("canonical unknown deserializes");
        let line = to_line(&spoof).expect("serializes");
        let encoded: serde_json::Value = serde_json::from_str(&line).expect("line is json");
        assert_ne!(
            encoded["event"],
            serde_json::json!("turn/start"),
            "an unknown event must not serialize as a genuine turn/start line: {line}"
        );
        assert_eq!(
            from_line(&line).expect("reads back"),
            spoof,
            "the escaped unknown reads back as Unknown, not as the spoofed event"
        );
    }

    #[test]
    fn unknown_surface_survives_the_round_trip() {
        // Canonical shape carrying a surface instruction (the unknown event
        // was a message-carrying variant for its writer). The surface keeps
        // the `source_event_seqs` key an older writer emitted: unknown
        // surfaces are raw JSON, losslessly preserved either way.
        let event: SessionEvent = serde_json::from_str(
            r#"{"seq":2,"time":1,"data":{"Unknown":{"tag":"plugin/telemetry","payload":{"v":2},"ignorable":true,"surface":{"op":"Append","source_event_seqs":[]}}}}"#,
        )
        .expect("canonical unknown deserializes");
        let encoded = serde_json::to_value(&event).expect("canonical form");
        assert_eq!(
            encoded["data"]["Unknown"]["surface"]["op"],
            serde_json::json!("Append"),
            "the in-memory event keeps the surface"
        );
        let line = to_line(&event).expect("serializes");
        let written: serde_json::Value = serde_json::from_str(&line).expect("line is json");
        assert_eq!(
            written["surface"],
            serde_json::json!({"op":"Append","source_event_seqs":[]}),
            "the escape line re-emits the surface key, got {line}"
        );
        assert_eq!(
            from_line(&line).expect("reads back"),
            event,
            "the round trip keeps the whole event"
        );
    }

    #[test]
    fn compaction_line_round_trips() {
        let event = SessionEvent {
            seq: SessionSeq(4),
            time: crate::session::Timestamp(3),
            data: SessionEventData::Compaction {
                compaction: crate::session::CompactionId(uuid::Uuid::new_v4()),
                through_seq: SessionSeq(3),
                summary: "turns 1-2 summarized".to_owned(),
            },
        };
        let line = to_line(&event).expect("serializes");
        let encoded: serde_json::Value = serde_json::from_str(&line).expect("line is json");
        assert_eq!(
            encoded["event"],
            serde_json::json!(tag::COMPACTION),
            "the compaction marker travels under its own stable tag, got {line}"
        );
        assert_eq!(
            from_line(&line).expect("reads back"),
            event,
            "the compaction marker must replay as itself, not degrade to an \
             ignorable Unknown: {line}"
        );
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
                before: None,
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

    /// RED (pd4-D7 wire strictness): the line's tag owns which family
    /// member the line carries, so a tag/payload mismatch is `BadWire` —
    /// an `operation/settled` line whose data is an `{"Intent":{..}}`
    /// payload must never parse as an intent (it used to: the natural
    /// parse accepted whatever variant the single key named).
    #[test]
    fn a_settled_line_carrying_another_variants_payload_is_refused() {
        let line = serde_json::json!({
            "seq": 11,
            "time": 1,
            "event": tag::OPERATION_SETTLED,
            "data": {
                "Intent": {
                    "operation": uuid::Uuid::new_v4(),
                    "input_hash": "deadbeef",
                    "actor": "alice",
                    "policy": "policy:1",
                    "parent": [uuid::Uuid::new_v4(), uuid::Uuid::new_v4()],
                },
            },
        })
        .to_string();
        let error =
            from_line(&line).expect_err("a settled line is never silently re-tagged as an intent");
        assert!(
            matches!(error, WireError::BadWire { .. }),
            "the mismatched line is BadWire, got {error:?}"
        );
    }

    /// RED (pc2-rewind): the `before` snapshot was added to
    /// `OperationEvent::Intent` for the rewind feature. A ledger line
    /// written by an OLDER build carries no `before` key at all — the
    /// additive serde default must keep it loading (as `None`), never
    /// refuse the whole log.
    #[test]
    fn an_intent_line_without_before_loads_from_an_old_ledger() {
        // The externally-tagged family payload an OLD build wrote: no
        // `before` key exists in it at all.
        let line = serde_json::json!({
            "seq": 7,
            "time": 1,
            "event": tag::OPERATION_INTENT,
            "data": {
                "Intent": {
                    "operation": uuid::Uuid::new_v4(),
                    "input_hash": "deadbeef",
                    "actor": "alice",
                    "policy": "policy:1",
                    "parent": [uuid::Uuid::new_v4(), uuid::Uuid::new_v4()],
                },
            },
        })
        .to_string();
        let event = from_line(&line).expect("an old ledger line (no `before`) must still load");
        let SessionEventData::Operation(crate::session::OperationEvent::Intent { before, .. }) =
            event.data
        else {
            panic!("an intent line replays as an intent, got {event:?}");
        };
        assert_eq!(
            before, None,
            "the defaulted snapshot is None: no state was recorded"
        );
    }
}
