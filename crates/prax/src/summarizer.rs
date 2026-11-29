//! The LLM-backed compaction summarizer: the compaction seam over the
//! same model route the agent loop rides.

use std::future::Future;
use std::pin::Pin;

use cordis_core::Context;
use prax_contract::llm::ModelClientService;
use prax_contract::session::{CompactionError, Summarizer};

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
    ) -> Pin<Box<dyn Future<Output = Result<String, CompactionError>> + Send + 'a>> {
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
            //
            // Every failure is REFUSED, never degraded: compaction
            // retires the summarised turns under whatever this returns,
            // so a placeholder here would lose them with nothing in
            // their place. The provider's own message travels to the
            // operator verbatim.
            let refusal = |detail: String| CompactionError::SummaryFailed { detail };
            let summary = match self.ctx.try_service::<ModelClientService>() {
                Ok(service) => match service.model.complete(&request).await {
                    Ok(attempt) => {
                        let mut text = String::new();
                        for block in &attempt.content {
                            if let ContentBlock::Text { text: fragment } = block {
                                text.push_str(fragment);
                            }
                        }
                        if text.trim().is_empty() {
                            Err("the model answered nothing".to_owned())
                        } else {
                            Ok(text)
                        }
                    }
                    Err(failure) => Err(format!(
                        "the model could not be reached: {} ({})",
                        failure.message, failure.code.0
                    )),
                },
                Err(_) => Err("no model client is mounted".to_owned()),
            };
            summary.map_err(refusal)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::route_config;
    use prax_compaction::compact::{CompactionPolicy, CompactionService};
    use prax_contract::error::{ProviderFailureCode, SafeString};
    use prax_contract::llm::{AssembledAttempt, FailureKind, FinishReason, LlmFailure, TokenUsage};
    use prax_contract::prompt::SystemPrompt;
    use prax_contract::session::{AgentId, CompactionError, CompactorSlot, SessionStore};
    use prax_contract::tool::{ToolExecutor, ToolRegistry};
    use prax_durable_react_agent_loop::driver::{BackoffPolicy, ModelClient, ReactDriver};
    use prax_sessions::core::{InMemorySink, SessionCore, now_millis};
    use prax_sessions::projection;
    use prax_system_prompt::prompt::SystemPromptService;
    use prax_tools::executor::ToolExecutorService;
    use prax_tools::registry::ToolRegistryService;
    use std::sync::Arc;

    struct ScriptedSummaryModel;

    impl ModelClient for ScriptedSummaryModel {
        fn complete<'a>(
            &'a self,
            _request: &'a prax_contract::llm::LlmRequest,
        ) -> Pin<Box<dyn Future<Output = Result<AssembledAttempt, LlmFailure>> + Send + 'a>>
        {
            Box::pin(async move {
                Ok(AssembledAttempt {
                    content: vec![prax_contract::llm::ContentBlock::Text {
                        text: "scripted compaction summary".to_owned(),
                    }],
                    finish: FinishReason::Stop,
                    usage: None,
                    chunks: Vec::new(),
                })
            })
        }
    }

    /// A model that refuses every request with one fixed failure — the
    /// unreachable-model shapes (revoked key, dead transport) the
    /// production summarizer must report instead of papering over.
    struct FailingModel {
        kind: FailureKind,
        status: Option<u16>,
        code: &'static str,
        message: &'static str,
    }

    impl ModelClient for FailingModel {
        fn complete<'a>(
            &'a self,
            _request: &'a prax_contract::llm::LlmRequest,
        ) -> Pin<Box<dyn Future<Output = Result<AssembledAttempt, LlmFailure>> + Send + 'a>>
        {
            let failure = LlmFailure {
                message: SafeString(self.message.to_owned()),
                code: ProviderFailureCode(self.code.to_owned()),
                kind: self.kind,
                status: self.status,
                provider_request_id: None,
                retry_after: None,
            };
            Box::pin(async move { Err(failure) })
        }
    }

    /// A model that answers every request with one fixed text — the
    /// degenerate-answer shapes (empty, whitespace-only) nothing useful
    /// can be retired under.
    struct AnswerModel(&'static str);

    impl ModelClient for AnswerModel {
        fn complete<'a>(
            &'a self,
            _request: &'a prax_contract::llm::LlmRequest,
        ) -> Pin<Box<dyn Future<Output = Result<AssembledAttempt, LlmFailure>> + Send + 'a>>
        {
            let attempt = AssembledAttempt {
                content: vec![prax_contract::llm::ContentBlock::Text {
                    text: self.0.to_owned(),
                }],
                finish: FinishReason::Stop,
                usage: None,
                chunks: Vec::new(),
            };
            Box::pin(async move { Ok(attempt) })
        }
    }

    fn summarizer_over(model: Arc<dyn ModelClient>) -> LlmSummarizer {
        let ctx = Context::new();
        let _seat = ctx
            .provide(Arc::new(ModelClientService {
                model,
                route: route_config().model_route(),
            }))
            .expect("provides the model");
        LlmSummarizer {
            ctx,
            route: route_config().model_route(),
        }
    }

    fn summarize_on_current_thread(
        summarizer: &LlmSummarizer,
        events: &[prax_contract::session::SessionEvent],
    ) -> Result<String, CompactionError> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("current-thread runtime");
        runtime.block_on(Summarizer::summarize(summarizer, events))
    }

    #[test]
    fn summarizer_without_a_model_fails_instead_of_degrading() {
        // Empty context: no prax/model-client service registered. The
        // old summarizer degraded to a placeholder sentence, compaction
        // treated it as a valid summary, and the real turns were
        // retired under it. The seam is fallible now: no model, no
        // summary — RED while the placeholder existed.
        let summarizer = LlmSummarizer {
            ctx: Context::new(),
            route: route_config().model_route(),
        };
        let error =
            summarize_on_current_thread(&summarizer, &[]).expect_err("no model, no summary");
        assert!(
            matches!(error, CompactionError::SummaryFailed { .. }),
            "the failure is the named summary refusal: {error:?}"
        );
    }

    #[test]
    fn an_unreachable_model_fails_the_summary() {
        // A revoked key mid-session: the compaction request dies with
        // 401. The summary must fail — never degrade to a placeholder
        // the marker would retire the real turns under. RED while the
        // placeholder existed.
        let summarizer = summarizer_over(Arc::new(FailingModel {
            kind: FailureKind::Unauthorized,
            status: Some(401),
            code: "invalid_api_key",
            message: "invalid api key",
        }));
        let error = summarize_on_current_thread(&summarizer, &[]).expect_err("401 is no summary");
        let CompactionError::SummaryFailed { detail } = error else {
            panic!("the named summary refusal: {error:?}");
        };
        assert!(
            detail.contains("invalid api key"),
            "the provider refusal travels to the operator: {detail}"
        );
    }

    #[test]
    fn a_transport_failure_fails_the_summary() {
        // The transport died mid-request: same verdict as a 401 — the
        // summary fails, nothing is committed. RED while the placeholder
        // existed.
        let summarizer = summarizer_over(Arc::new(FailingModel {
            kind: FailureKind::TransportClosed,
            status: None,
            code: "transport_closed",
            message: "connection closed before the terminal frame",
        }));
        let error = summarize_on_current_thread(&summarizer, &[])
            .expect_err("a dead transport is no summary");
        assert!(
            matches!(error, CompactionError::SummaryFailed { .. }),
            "the named summary refusal: {error:?}"
        );
    }

    #[test]
    fn an_empty_answer_fails_the_summary() {
        // The model answered NOTHING: an empty summary would retire the
        // real turns under a blank marker — a failure, not a summary.
        let summarizer = summarizer_over(Arc::new(AnswerModel("")));
        let error = summarize_on_current_thread(&summarizer, &[]).expect_err("an empty answer");
        assert!(
            matches!(error, CompactionError::SummaryFailed { .. }),
            "the named summary refusal: {error:?}"
        );
    }

    #[test]
    fn a_whitespace_only_answer_fails_the_summary() {
        // Whitespace is emptiness with padding: same verdict.
        let summarizer = summarizer_over(Arc::new(AnswerModel("   \n\t  ")));
        let error =
            summarize_on_current_thread(&summarizer, &[]).expect_err("a whitespace-only answer");
        assert!(
            matches!(error, CompactionError::SummaryFailed { .. }),
            "the named summary refusal: {error:?}"
        );
    }

    #[test]
    fn summarizer_calls_the_model_on_a_current_thread_runtime() {
        // Regression: the sync Summarizer forced block_in_place, which
        // exists ONLY on a multi-thread runtime — on a current-thread
        // runtime the old code sniffed the flavor and degraded even
        // though the model answers. The async seam awaits the model on
        // the caller's executor instead.
        let summarizer = summarizer_over(Arc::new(ScriptedSummaryModel));
        let summary = summarize_on_current_thread(&summarizer, &[]).expect("the model answers");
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
        let summarizer = summarizer_over(Arc::new(ScriptedSummaryModel));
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
                },
            },
        }];
        let summary = summarize_on_current_thread(&summarizer, &events).expect("the model answers");
        assert_eq!(
            summary, "scripted compaction summary",
            "a multibyte transcript summarizes instead of panicking"
        );
    }

    /// One model for both seams, the way the boot wires it: the turn's
    /// requests answer; the compaction-tagged request (the summarizer's
    /// `compaction-` `request_id` prefix) dies with a revoked-key 401 —
    /// the key expired between the settled turn and the boundary.
    struct TurnAnswersCompactionFails;

    impl ModelClient for TurnAnswersCompactionFails {
        fn complete<'a>(
            &'a self,
            request: &'a prax_contract::llm::LlmRequest,
        ) -> Pin<Box<dyn Future<Output = Result<AssembledAttempt, LlmFailure>> + Send + 'a>>
        {
            if request.request_id.0.starts_with("compaction-") {
                let failure = LlmFailure {
                    message: SafeString("invalid api key".to_owned()),
                    code: ProviderFailureCode("invalid_api_key".to_owned()),
                    kind: FailureKind::Unauthorized,
                    status: Some(401),
                    provider_request_id: None,
                    retry_after: None,
                };
                return Box::pin(async move { Err(failure) });
            }
            let attempt = AssembledAttempt {
                content: vec![prax_contract::llm::ContentBlock::Text {
                    text: "settled answer".to_owned(),
                }],
                finish: FinishReason::Stop,
                usage: Some(TokenUsage {
                    input: 150,
                    output: 50,
                    ..TokenUsage::default()
                }),
                chunks: Vec::new(),
            };
            Box::pin(async move { Ok(attempt) })
        }
    }

    /// THE honest end-to-end: a turn settles, crosses the threshold,
    /// and the REAL `LlmSummarizer` over the REAL `CompactionService`
    /// through the REAL turn boundary hits a model that refuses the
    /// compaction request. The settled turn still succeeds, the failure
    /// is named durably on the session, NO marker commits, and the
    /// projection still serves the turn's messages. RED on the
    /// placeholder tree: the marker committed under "(compaction
    /// summary unavailable: …)", the real turns were retired under it,
    /// and no note appeared.
    #[tokio::test]
    async fn a_compaction_model_refusal_never_retires_the_turns() {
        let model: Arc<dyn ModelClient> = Arc::new(TurnAnswersCompactionFails);
        let sessions: Arc<dyn SessionStore> =
            Arc::new(SessionCore::new(Arc::new(InMemorySink::new())));
        let handle = sessions.create(None, now_millis()).expect("session");
        let registry: Arc<dyn ToolRegistry> = Arc::new(ToolRegistryService::new());
        let executor: Arc<dyn ToolExecutor> =
            Arc::new(ToolExecutorService::new(Arc::clone(&registry), 2));
        let prompt: Arc<dyn SystemPrompt> = Arc::new(SystemPromptService::new("Prax".to_owned()));

        let context = Context::new();
        let _model_seat = context
            .provide(Arc::new(ModelClientService {
                model: Arc::clone(&model),
                route: route_config().model_route(),
            }))
            .expect("the summarizer's model seam seats");
        let summarizer = LlmSummarizer {
            ctx: context.clone(),
            route: route_config().model_route(),
        };
        let service = CompactionService::new(
            Arc::new(summarizer),
            CompactionPolicy {
                threshold_tokens: 100,
                min_events: 2,
            },
        );
        let _compactor_seat = context
            .provide(Arc::new(CompactorSlot {
                compactor: Arc::new(service),
            }))
            .expect("the compactor seats under the contract slot");

        let driver = ReactDriver::new(
            Arc::clone(&sessions),
            registry,
            executor,
            prompt,
            model,
            route_config().model_route(),
            BackoffPolicy::default(),
        )
        .with_context(context);

        let report = driver
            .run_turn(AgentId(uuid::Uuid::new_v4()), &handle.id(), "hello")
            .await
            .expect("the settled turn is NOT failed by its compaction");
        assert_eq!(report.final_text, "settled answer");

        let events = handle.events(None);
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(
                    event.data,
                    prax_contract::session::SessionEventData::Compaction { .. }
                ))
                .count(),
            0,
            "a refused summary commits no marker"
        );
        let note = events
            .iter()
            .filter_map(|event| match &event.data {
                prax_contract::session::SessionEventData::SystemMessage { message, .. } => {
                    Some(message.as_str())
                }
                _ => None,
            })
            .find(|note| note.contains("compaction failed"))
            .expect("the model refusal must be named durably on the session");
        assert!(
            note.contains("summary failed"),
            "the failure is the summarizer's, named for the operator: {note}"
        );
        assert!(
            note.contains("invalid api key"),
            "the provider's refusal travels verbatim: {note}"
        );
        let folded = projection::fold(&events);
        let rendered = format!("{:?}", folded.messages);
        assert!(
            rendered.contains("hello") && rendered.contains("settled answer"),
            "the turn's messages stay in the projection, retired by nothing: {rendered}"
        );
    }
}
