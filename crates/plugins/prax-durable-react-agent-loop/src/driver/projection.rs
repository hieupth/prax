//! Session-event projection reading: admission of a user message, turn
//! numbering, and the open-bracket questions [`resume`](super::ReactDriver::resume)
//! needs. Everything here reads the committed log (or appends one
//! admitted message) — never the model, never the tools.

use prax_contract::llm::{ContentBlock, RequestMessage};
use prax_contract::session::{DerivedSurface, SessionEventData, StepId, SurfaceOp, TurnId};
use prax_contract::session::{SessionError, SessionHandle, now_millis};

use super::ReactDriver;

impl ReactDriver {
    pub(super) fn admit_user_message(
        handle: &SessionHandle,
        user_text: &str,
    ) -> Result<(), SessionError> {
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
                    },
                }],
                now_millis(),
            )
            .map(|_| ())
    }

    pub(super) fn next_turn(handle: &SessionHandle) -> TurnId {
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

    pub(super) fn open_turn(handle: &SessionHandle) -> Option<TurnId> {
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

    /// The most recent turn, open or closed — the repair target for the
    /// evidence-aware orphan scan.
    pub(super) fn last_turn(handle: &SessionHandle) -> Option<TurnId> {
        handle
            .events(None)
            .iter()
            .rev()
            .find_map(|event| match event.data {
                SessionEventData::TurnStart { turn } => Some(turn),
                _ => None,
            })
    }

    /// How many steps this turn already ledgered — the counter a resumed
    /// drive continues from, so step numbering stays unique per turn.
    pub(super) fn steps_ledgered(handle: &SessionHandle, turn: TurnId) -> u64 {
        u64::try_from(
            handle
                .events(None)
                .iter()
                .filter(|event| {
                    matches!(&event.data, SessionEventData::StepStart { turn: at, .. } if *at == turn)
                })
                .count(),
        )
        .expect("step count fits u64")
    }

    pub(super) fn step_is_open(handle: &SessionHandle, turn: TurnId) -> bool {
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

    pub(super) fn last_step(handle: &SessionHandle, turn: TurnId) -> StepId {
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

/// The step's driving query for the selector seam: the last committed
/// USER text (the whole projection, because mid-turn the latest user
/// turn is the ask, while tool-result steps still work toward it).
/// Empty string when nothing user-written committed yet.
#[must_use]
pub(super) fn last_user_query(handle: &SessionHandle) -> String {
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
