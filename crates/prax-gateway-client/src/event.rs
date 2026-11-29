//! The event vocabulary of the gateway's session event stream.

use prax_contract::session::AssistantDelta;
use prax_contract::session::SessionEvent;
use prax_contract::wire;

use crate::sse::SseFrame;

/// One frame of a session event stream
/// ([`GatewayClient::subscribe`](crate::GatewayClient::subscribe)).
///
/// The stream carries three real shapes plus a deliberate catch-all:
/// committed ledger events (a tool call, a tool result, a settled turn,
/// the usage of an assistant message, a system or compaction note — all
/// typed by [`prax_contract`]'s wire format, which is exactly what the
/// gateway puts on the wire), transient text deltas, and feed-gap
/// notices. Anything else — a tag written by a newer gateway, a frame
/// this build cannot read — surfaces as [`GatewayEvent::Unknown`] and
/// never breaks the stream.
///
/// Note the two distinct unknowns: a committed event whose *contract*
/// tag is unknown arrives as [`GatewayEvent::Committed`] holding
/// [`prax_contract::session::SessionEventData::Unknown`] (the ledger's
/// lossless unknown), while [`GatewayEvent::Unknown`] means the SSE
/// frame itself was not classifiable at all.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum GatewayEvent {
    /// A committed session event (seq assigned, replayable): the SSE
    /// frame carried an id — the committed seq — and its data parsed as
    /// a contract wire line. This variant covers every ledger fact the
    /// brief's stream carries: a tool call (`SessionEventData::ToolCall`),
    /// a tool result (`ToolResult`), a settled turn (`TurnEnd`), token
    /// usage (`AssistantMessage { usage }`), and system / compaction
    /// notes (`SystemMessage`, `Compaction`).
    Committed(SessionEvent),
    /// A transient text fragment of an answer in flight: lossy, never
    /// replayed, no seq; the committed `assistant/message` is the
    /// authoritative settle.
    Delta(AssistantDelta),
    /// The live feed lagged behind the gateway: `missed` buffered
    /// events were lost, and `resume` is the seq to re-page from (the
    /// durable log still holds them; `resume` 0 means the whole log).
    Gap {
        /// How many buffered events were lost.
        missed: u64,
        /// The seq to re-subscribe after.
        resume: u64,
    },
    /// A frame this build cannot classify — an inner event tag it does
    /// not know, or data that is not JSON. `event` carries the SSE
    /// event name, or the frame's inner `"event"` tag when the SSE
    /// frame itself had none; `data` is the raw text. Never a failure:
    /// an older or newer gateway must not break the client.
    Unknown {
        /// The event name the frame carried, when any.
        event: Option<String>,
        /// The raw frame data.
        data: String,
    },
}

/// A frame the client cannot classify, with whatever event name it
/// carried (the SSE name first, then the frame's inner tag).
fn unclassified(event: Option<String>, data: &str) -> GatewayEvent {
    GatewayEvent::Unknown {
        event,
        data: data.to_owned(),
    }
}

/// Classify one parsed SSE frame. The discriminator is the gateway's
/// own: committed frames carry the seq as the SSE id and a contract
/// wire envelope (`seq` + `time`) as data; the transient delta and the
/// gap are id-less JSON objects tagged by their inner `"event"` field.
pub(crate) fn classify(frame: SseFrame) -> GatewayEvent {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&frame.data) else {
        return unclassified(frame.event, &frame.data);
    };
    let Some(object) = value.as_object() else {
        return unclassified(frame.event, &frame.data);
    };
    // A committed wire envelope: `wire::to_line` always writes a numeric
    // `seq` and a `time` (prax-contract wire.rs). Parse it through the
    // contract so an unknown contract tag degrades to the ledger's
    // lossless `SessionEventData::Unknown`, never to a failure.
    let is_envelope =
        value.get("seq").is_some_and(serde_json::Value::is_u64) && object.contains_key("time");
    if is_envelope {
        return match wire::from_line(&frame.data) {
            Ok(event) => GatewayEvent::Committed(event),
            Err(_) => unclassified(frame.event, &frame.data),
        };
    }
    match value.get("event").and_then(serde_json::Value::as_str) {
        Some("assistant/delta") => {
            match serde_json::from_value::<AssistantDelta>(value["data"].clone()) {
                Ok(delta) => GatewayEvent::Delta(delta),
                Err(_) => unclassified(frame.event, &frame.data),
            }
        }
        Some("events/gap") => GatewayEvent::Gap {
            missed: value
                .get("missed")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0),
            resume: value
                .get("resume")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0),
        },
        other => unclassified(other.map(str::to_owned).or(frame.event), &frame.data),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sse::SseDecoder;
    use prax_contract::session::SessionEventData;
    use prax_contract::session::SessionSeq;
    use prax_contract::session::Timestamp;
    use prax_contract::session::TurnId;

    /// One committed frame, built the way the gateway builds it: the
    /// wire line as data, the seq as the SSE id.
    fn committed_frame(seq: u64) -> SseFrame {
        let event = SessionEvent {
            seq: SessionSeq(seq),
            time: Timestamp(7),
            data: SessionEventData::TurnStart { turn: TurnId(1) },
        };
        let line = wire::to_line(&event).expect("turn/start serializes");
        SseFrame {
            event: None,
            id: Some(seq.to_string()),
            data: line,
        }
    }

    fn decode(body: &str) -> Vec<SseFrame> {
        let mut decoder = SseDecoder::default();
        decoder.push(body.as_bytes()).expect("valid UTF-8")
    }

    /// A committed wire line classifies as the committed event itself,
    /// with the ledger's seq, not as an unknown.
    #[test]
    fn a_committed_wire_line_classifies_as_committed() {
        let event = classify(committed_frame(3));
        let GatewayEvent::Committed(event) = event else {
            panic!("a wire envelope is a committed event, got {event:?}");
        };
        assert_eq!(event.seq, SessionSeq(3), "the SSE id is the seq");
        assert_eq!(event.time, Timestamp(7), "the envelope time is carried");
        assert!(
            matches!(event.data, SessionEventData::TurnStart { turn: TurnId(1) }),
            "the typed payload survives, got {:?}",
            event.data
        );
    }

    /// A contract tag this build does not know still arrives committed —
    /// the ledger's lossless `Unknown`, never `GatewayEvent::Unknown`.
    #[test]
    fn an_unknown_contract_tag_is_still_committed() {
        let frame = SseFrame {
            event: None,
            id: Some("9".to_owned()),
            data: r#"{"seq":9,"time":1,"event":"plugin/telemetry","data":{"v":2}}"#.to_owned(),
        };
        let event = classify(frame);
        let GatewayEvent::Committed(event) = event else {
            panic!("an unknown contract tag is a committed unknown, got {event:?}");
        };
        let SessionEventData::Unknown { tag, ignorable, .. } = event.data else {
            panic!("the contract keeps it losslessly, got {:?}", event.data);
        };
        assert_eq!(tag, "plugin/telemetry", "the inner tag is preserved");
        assert!(ignorable, "a direct unknown tag reads back ignorable");
    }

    /// A transient delta frame classifies with its turn, step, fragment.
    #[test]
    fn a_transient_delta_classifies() {
        let frame = SseFrame {
            event: None,
            id: None,
            data: r#"{"event":"assistant/delta","data":{"turn":1,"step":2,"fragment":"Hel"}}"#
                .to_owned(),
        };
        let event = classify(frame);
        let GatewayEvent::Delta(delta) = event else {
            panic!("an assistant/delta frame is a delta, got {event:?}");
        };
        assert_eq!(delta.turn, TurnId(1), "the owning turn is carried");
        assert_eq!(
            delta.step,
            prax_contract::session::StepId(2),
            "the step too"
        );
        assert_eq!(delta.fragment, "Hel", "the text fragment is carried");
    }

    /// The gap frame carries missed count and resume cursor.
    #[test]
    fn a_gap_frame_classifies_with_missed_and_resume() {
        let frame = SseFrame {
            event: None,
            id: None,
            data: r#"{"event":"events/gap","missed":3,"resume":41}"#.to_owned(),
        };
        assert_eq!(
            classify(frame),
            GatewayEvent::Gap {
                missed: 3,
                resume: 41
            },
            "the gap names the loss and the resume cursor"
        );
    }

    /// An inner event tag this build does not know is surfaced as
    /// `Unknown` carrying the tag — never a hard failure.
    #[test]
    fn an_unknown_inner_tag_is_unknown() {
        let frame = SseFrame {
            event: None,
            id: None,
            data: r#"{"event":"mode/changed","mode":"plan"}"#.to_owned(),
        };
        let event = classify(frame);
        assert_eq!(
            event,
            GatewayEvent::Unknown {
                event: Some("mode/changed".to_owned()),
                data: r#"{"event":"mode/changed","mode":"plan"}"#.to_owned(),
            },
            "an unknown tag is surfaced with its name and raw data"
        );
    }

    /// Non-JSON data is unknown, with the SSE event name when the frame
    /// carried one.
    #[test]
    fn non_json_data_is_unknown() {
        let frame = SseFrame {
            event: Some("surprise".to_owned()),
            id: None,
            data: "not json at all".to_owned(),
        };
        assert_eq!(
            classify(frame),
            GatewayEvent::Unknown {
                event: Some("surprise".to_owned()),
                data: "not json at all".to_owned(),
            },
            "unparseable data never breaks the stream"
        );
    }

    /// A mandatory unknown escape (`ignorable: false`) refuses the
    /// contract parse and surfaces as `Unknown` — the stream survives a
    /// line the ledger would refuse.
    #[test]
    fn a_mandatory_unknown_escape_surfaces_as_unknown() {
        let frame = SseFrame {
            event: None,
            id: Some("4".to_owned()),
            data: r#"{"seq":4,"time":0,"event":"prax/unknown-variant","data":{"tag":"plugin/urgent","payload":{"v":1},"ignorable":false}}"#.to_owned(),
        };
        assert!(
            matches!(classify(frame), GatewayEvent::Unknown { .. }),
            "an unparseable envelope degrades to Unknown, never an error"
        );
    }

    /// The whole decoder + classifier path agrees whether a frame
    /// arrives in one push or across chunk boundaries.
    #[test]
    fn split_and_whole_stream_classify_alike() {
        let line = match classify(committed_frame(3)) {
            GatewayEvent::Committed(event) => wire::to_line(&event).expect("serializes"),
            other => panic!("expected a committed event, got {other:?}"),
        };
        let whole = format!("id: 3\ndata: {line}\n\n");
        let from_whole: Vec<GatewayEvent> = decode(&whole).into_iter().map(classify).collect();
        let mut from_split = SseDecoder::default();
        let (a, b) = whole.split_at(whole.len() / 3);
        let (b, c) = b.split_at(b.len() / 2);
        let mut frames = Vec::new();
        for chunk in [a, b, c] {
            frames.extend(from_split.push(chunk.as_bytes()).expect("valid UTF-8"));
        }
        frames.extend(from_split.finish().expect("finish"));
        let from_split: Vec<GatewayEvent> = frames.into_iter().map(classify).collect();
        assert_eq!(
            from_split, from_whole,
            "chunking must not change the events"
        );
        assert_eq!(
            from_split,
            vec![GatewayEvent::Committed(SessionEvent {
                seq: SessionSeq(3),
                time: Timestamp(7),
                data: SessionEventData::TurnStart { turn: TurnId(1) },
            })],
            "both paths yield the one committed event"
        );
    }
}
