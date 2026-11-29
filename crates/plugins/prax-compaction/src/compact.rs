//! The compaction engine: thresholds, markers, safe boundaries.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use prax_contract::session::CompactionId;
use prax_contract::session::SessionHandle;
use prax_contract::session::Summarizer;
use prax_contract::session::{SessionEventData, Timestamp, now_millis};

/// The failure taxonomy is contract-owned (the compactor seam carries
/// the refusal); re-exported so existing paths keep working.
pub use prax_contract::session::CompactionError;

/// When compaction triggers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompactionPolicy {
    /// Compact when the accumulated token usage crosses this.
    pub threshold_tokens: u64,
    /// Never compact a log shorter than this many events.
    pub min_events: usize,
}

impl Default for CompactionPolicy {
    fn default() -> Self {
        Self {
            threshold_tokens: 24_576, // ~25k tokens
            min_events: 8,
        }
    }
}

/// The compaction service.
pub struct CompactionService {
    summarizer: Arc<dyn Summarizer>,
    policy: CompactionPolicy,
}

impl std::fmt::Debug for CompactionService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CompactionService")
            .field("policy", &self.policy)
            .finish_non_exhaustive()
    }
}

impl CompactionService {
    /// Build over the session store with a summarizer and policy.
    #[must_use]
    pub fn new(summarizer: Arc<dyn Summarizer>, policy: CompactionPolicy) -> Self {
        Self { summarizer, policy }
    }

    /// Whether the session has crossed the token threshold. The
    /// estimate reads the MODEL-VISIBLE surface — the same view the
    /// projection fold builds — so a committed marker retires the
    /// tokens it summarized instead of re-triggering every turn.
    ///
    /// # Panics
    ///
    /// Panics if the session lock is poisoned.
    #[must_use]
    pub fn should_compact(&self, session: &SessionHandle) -> bool {
        let events = session.events(None);
        if events.len() < self.policy.min_events {
            return false;
        }
        visible_tokens(&events) >= self.policy.threshold_tokens
    }

    /// Compact now: verify the boundary is safe, produce the summary,
    /// commit the marker. The log is **never** rewritten — the marker
    /// is an event. The summary is awaited on the caller's executor
    /// (the [`Summarizer`] seam is async, mirroring the model client).
    ///
    /// # Errors
    ///
    /// [`CompactionError::UnsafeBoundary`] mid-step; [`CompactionError::TooShort`]
    /// for a short log; [`CompactionError::SummaryFailed`] when no summary
    /// could be produced (nothing is committed); the session store's
    /// refusal.
    pub async fn compact(&self, session: &SessionHandle) -> Result<CompactionId, CompactionError> {
        let events = session.events(None);
        if events.len() < self.policy.min_events {
            return Err(CompactionError::TooShort);
        }
        if !at_safe_boundary(&events) {
            return Err(CompactionError::UnsafeBoundary);
        }
        let through_seq = events
            .last()
            .map_or(prax_contract::session::SessionSeq(0), |event| {
                prax_contract::session::SessionSeq(event.seq.0)
            });
        // A failed summary stops the compaction here: the marker below
        // retires every summarised turn from the model's view, so a
        // placeholder summary would lose them with nothing in their
        // place. Nothing is appended on this path.
        let summary = self.summarizer.summarize(&events).await?;
        let compaction = CompactionId(uuid::Uuid::new_v4());
        session.append(
            vec![SessionEventData::Compaction {
                compaction: CompactionId(compaction.0),
                through_seq,
                summary,
            }],
            now_millis(),
        )?;
        Ok(compaction)
    }
}

/// The same engine through the CONTRACT seam: the agent loop's
/// turn-boundary maintenance (and a frontend's manual `/compact`)
/// checks and compacts through `Compactor` and never names this
/// crate. Both methods forward to their inherent siblings (inherent
/// methods win name resolution, so the forwarding cannot recurse).
impl prax_contract::session::Compactor for CompactionService {
    fn should_compact(&self, session: &SessionHandle) -> bool {
        self.should_compact(session)
    }

    fn compact<'a>(
        &'a self,
        session: &'a SessionHandle,
    ) -> Pin<Box<dyn Future<Output = Result<CompactionId, CompactionError>> + Send + 'a>> {
        Box::pin(async move { CompactionService::compact(self, session).await })
    }
}

/// Whether the log ends at a step boundary (no open `ToolCall` awaiting
/// its `ToolResult`).
fn at_safe_boundary(events: &[prax_contract::session::SessionEvent]) -> bool {
    use prax_contract::session::SessionEventData;
    let mut open_calls = std::collections::BTreeSet::new();
    for event in events {
        match &event.data {
            SessionEventData::ToolCall { call, .. } => {
                open_calls.insert(call.0.clone());
            }
            SessionEventData::ToolResult { call, .. } => {
                open_calls.remove(&call.0);
            }
            _ => {}
        }
    }
    open_calls.is_empty()
}

/// Rough token weight of one summary byte-string (≈4 bytes per token
/// of English prose). The fold replaces the whole summarized prefix
/// with the marker's summary, so the summary rides the visible
/// estimate — this is an estimate, not a tokenizer, and errs are
/// bounded to one early or one late compaction.
const BYTES_PER_ESTIMATED_TOKEN: u64 = 4;

/// The token estimate over the model-visible surface, mirroring
/// `prax-sessions::projection::fold`: usage-bearing assistant events
/// after the latest [`SessionEventData::Compaction`] marker's
/// `through_seq`, plus the marker's summary (the message that replaces
/// the summarized prefix). Summing the whole durable log instead made
/// every post-marker pass re-compact: the marker never shrank the sum,
/// so the session paid one summarizer call per turn for its whole life.
fn visible_tokens(events: &[prax_contract::session::SessionEvent]) -> u64 {
    use prax_contract::session::SessionEventData;
    // The LATEST marker wins: the fold clears earlier surfaces, so the
    // cutoff that matters is the last one committed.
    let marker = events.iter().rev().find_map(|event| match &event.data {
        SessionEventData::Compaction {
            through_seq,
            summary,
            ..
        } => Some((through_seq.0, summary.len())),
        _ => None,
    });
    let mut tokens: u64 = events
        .iter()
        .filter_map(|event| match &event.data {
            SessionEventData::AssistantMessage {
                usage: Some(usage), ..
            } if marker.is_none_or(|(cutoff, _)| event.seq.0 > cutoff) => {
                Some(
                    // Cache-read tokens ARE context tokens: a caching
                    // provider reports them separately from `input`, and
                    // ignoring them made the threshold unreachable.
                    usage.input + usage.output + usage.cache_read.unwrap_or(0),
                )
            }
            _ => None,
        })
        .sum();
    if let Some((_, summary_bytes)) = marker {
        tokens += u64::try_from(summary_bytes).unwrap_or(u64::MAX) / BYTES_PER_ESTIMATED_TOKEN;
    }
    tokens
}

/// The timestamp helper re-exported for callers.
#[must_use]
pub fn timestamp() -> Timestamp {
    now_millis()
}
