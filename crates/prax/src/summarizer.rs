//! The LLM-backed compaction summarizer: the gateway's compaction seam
//! over the same model route the agent loop rides.

use std::future::Future;
use std::pin::Pin;

use cordis_core::Context;
use prax_contract::llm::ModelClientService;
use prax_contract::session::Summarizer;

/// The largest byte offset `<= i` that is a char boundary of `s` (`i`
/// itself when it already is one). Compaction cuts a transcript at a
/// byte budget; a raw cut panics whenever it lands mid-character, so
/// the budget floors to the nearest boundary (the kept tail then runs a
/// few bytes over the budget, never under).
fn floor_char_boundary(s: &str, mut i: usize) -> usize {
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// The LLM-backed compaction summarizer: flattens the model-visible
/// transcript (bounded), asks the same route the loop uses, and
/// degrades to a deterministic note when the model cannot be reached.
pub(crate) struct LlmSummarizer {
    /// The live rendezvous; the model seam resolves at summarize time.
    pub(crate) ctx: Context,
    /// The route summaries ride.
    pub(crate) route: prax_contract::llm::ModelRoute,
}

impl Summarizer for LlmSummarizer {
    fn summarize<'a>(
        &'a self,
        events: &'a [prax_contract::session::SessionEvent],
    ) -> Pin<Box<dyn Future<Output = String> + Send + 'a>> {
        Box::pin(async move {
            use prax_contract::llm::{ContentBlock, RequestMessage};
            use prax_contract::session::SessionEventData;

            let mut transcript = String::new();
            for event in events {
                match &event.data {
                    SessionEventData::UserMessage {
                        message: RequestMessage::User { content },
                        ..
                    } => {
                        for block in content {
                            if let ContentBlock::Text { text } = block {
                                transcript.push_str("USER: ");
                                transcript.push_str(text);
                                transcript.push('\n');
                            }
                        }
                    }
                    SessionEventData::AssistantMessage { content, .. } => {
                        for block in content {
                            if let ContentBlock::Text { text } = block {
                                transcript.push_str("ASSISTANT: ");
                                transcript.push_str(text);
                                transcript.push('\n');
                            }
                        }
                    }
                    _ => {}
                }
            }
            let bound = 12_000;
            if transcript.len() > bound {
                // Cut at a char boundary: `drain` on a raw `len - bound`
                // byte offset panics inside a multibyte transcript
                // (Vietnamese, CJK), which kills the spawned compaction
                // turn and leaves the session uncompactable.
                let cut = floor_char_boundary(&transcript, transcript.len() - bound);
                transcript.drain(..cut);
            }

            let request = prax_contract::llm::LlmRequest {
                model_route: self.route.clone(),
                messages: vec![
                    RequestMessage::System {
                        text: "Summarize the conversation so far for future context. Keep key \
                               facts, decisions, file paths, and any codes or numbers verbatim."
                            .to_owned(),
                    },
                    RequestMessage::User {
                        content: vec![ContentBlock::Text { text: transcript }],
                    },
                ],
                tool_schemas: Vec::new(),
                generation: prax_contract::tool::Generation(0),
                timeout: prax_contract::llm::DEFAULT_TIMEOUT,
                request_id: prax_contract::llm::ProviderRequestId(format!(
                    "compaction-{}",
                    uuid::Uuid::new_v4()
                )),
            };
            // The seam is async (mirroring ModelClient): the model call
            // is awaited on the caller's executor. No block_in_place
            // (which exists only on a multi-thread runtime) and no
            // runtime sniffing — a current-thread runtime reaches the
            // model exactly like the gateway's multi-thread one.
            let summary = match self.ctx.try_service::<ModelClientService>() {
                Ok(service) => match service.model.complete(&request).await {
                    Ok(attempt) => {
                        let mut text = String::new();
                        for block in &attempt.content {
                            if let ContentBlock::Text { text: fragment } = block {
                                text.push_str(fragment);
                            }
                        }
                        Some(text)
                    }
                    Err(_) => None,
                },
                Err(_) => None,
            };
            match summary {
                Some(text) if !text.trim().is_empty() => text,
                _ => "(compaction summary unavailable: the model could not be reached)".to_owned(),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::route_config;
    use std::sync::Arc;

    struct ScriptedSummaryModel;

    impl prax_contract::llm::ModelClient for ScriptedSummaryModel {
        fn complete<'a>(
            &'a self,
            _request: &'a prax_contract::llm::LlmRequest,
        ) -> Pin<
            Box<
                dyn Future<
                        Output = Result<
                            prax_contract::llm::AssembledAttempt,
                            prax_contract::llm::LlmFailure,
                        >,
                    > + Send
                    + 'a,
            >,
        > {
            Box::pin(async move {
                Ok(prax_contract::llm::AssembledAttempt {
                    content: vec![prax_contract::llm::ContentBlock::Text {
                        text: "scripted compaction summary".to_owned(),
                    }],
                    finish: prax_contract::llm::FinishReason::Stop,
                    usage: None,
                    chunks: Vec::new(),
                })
            })
        }
    }

    #[test]
    fn summarizer_without_a_model_degrades_instead_of_panicking() {
        // Empty context: no prax/model-client service registered. The
        // summarizer must degrade to the deterministic note, not panic
        // — and deciding that needs no runtime drivers.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("current-thread runtime");
        let summarizer = LlmSummarizer {
            ctx: Context::new(),
            route: route_config().model_route(),
        };
        let summary = runtime.block_on(Summarizer::summarize(&summarizer, &[]));
        assert!(
            summary.contains("compaction summary unavailable"),
            "degrades to the deterministic note: {summary}"
        );
    }

    #[test]
    fn summarizer_calls_the_model_on_a_current_thread_runtime() {
        // Regression: the sync Summarizer forced block_in_place, which
        // exists ONLY on a multi-thread runtime — on a current-thread
        // runtime the old code sniffed the flavor and degraded even
        // though the model answers. The async seam awaits the model on
        // the caller's executor instead.
        let ctx = Context::new();
        let _seat = ctx
            .provide(Arc::new(ModelClientService {
                model: Arc::new(ScriptedSummaryModel),
                route: route_config().model_route(),
            }))
            .expect("provides the model");
        let summarizer = LlmSummarizer {
            ctx,
            route: route_config().model_route(),
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("current-thread runtime");
        let summary = runtime.block_on(Summarizer::summarize(&summarizer, &[]));
        assert_eq!(
            summary, "scripted compaction summary",
            "the model's summary reaches the marker verbatim"
        );
    }

    #[test]
    fn multibyte_transcript_truncates_without_panicking() {
        // Regression: the compaction cut ran at the RAW BYTE offset
        // `len - 12_000`, which lands mid-character whenever the
        // transcript tail is multibyte (Vietnamese, CJK) — `drain`
        // panicked on its char-boundary assertion, killing the spawned
        // compaction turn and leaving the session uncompactable. The
        // cut floors to a boundary and the summary still answers.
        let ctx = Context::new();
        let _seat = ctx
            .provide(Arc::new(ModelClientService {
                model: Arc::new(ScriptedSummaryModel),
                route: route_config().model_route(),
            }))
            .expect("provides the model");
        let summarizer = LlmSummarizer {
            ctx,
            route: route_config().model_route(),
        };
        // One user turn whose text is a run of two-byte characters: the
        // flattened transcript is "USER: " (6 bytes) + 16_000 bytes of
        // two-byte chars + "\n", so the raw `len - 12_000` offset (an
        // odd byte inside the run) splits a character — exactly the
        // shape that panicked the old cut.
        let word = "à".repeat(8_000);
        let events = vec![prax_contract::session::SessionEvent {
            seq: prax_contract::session::SessionSeq(0),
            time: prax_contract::session::Timestamp(0),
            data: prax_contract::session::SessionEventData::UserMessage {
                message: prax_contract::llm::RequestMessage::User {
                    content: vec![prax_contract::llm::ContentBlock::Text { text: word }],
                },
                surface: prax_contract::session::DerivedSurface {
                    op: prax_contract::session::SurfaceOp::Append,
                    source_event_seqs: vec![],
                },
            },
        }];
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("current-thread runtime");
        let summary = runtime.block_on(Summarizer::summarize(&summarizer, &events));
        assert_eq!(
            summary, "scripted compaction summary",
            "a multibyte transcript summarizes instead of panicking"
        );
    }
}
