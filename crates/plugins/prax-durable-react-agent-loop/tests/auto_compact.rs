//! Post-turn auto-compaction at the loop's turn boundary: every
//! surface (TUI, one-shot CLI, child turns, the gateway) gets the
//! compactor consulted once a turn settles normally — no gateway
//! involved. The threshold policy is the compactor's own; a stack
//! without a compactor behaves exactly as before; a failed compaction
//! is named durably and never fails the settled turn.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use cordis_core::Context;
use prax_compaction::compact::{CompactionPolicy, CompactionService};
use prax_contract::llm::{ContentBlock, FinishReason, ModelRoute, TokenUsage};
use prax_contract::prompt::SystemPrompt;
use prax_contract::session::{
    AgentId, CompactionError, CompactionId, Compactor, CompactorSlot, SessionEventData,
    SessionHandle, SessionStore, Summarizer,
};
use prax_contract::tool::{ToolExecutor, ToolRegistry};
use prax_durable_react_agent_loop::driver::{BackoffPolicy, ModelClient, ReactDriver};
use prax_llm_openai_provider::client::AssembledAttempt;
use prax_sessions::core::{InMemorySink, SessionCore, now_millis};
use prax_system_prompt::prompt::SystemPromptService;
use prax_tools::executor::ToolExecutorService;
use prax_tools::registry::ToolRegistryService;

/// A scripted model: pops one attempt per call, then answers "done"
/// with no usage.
struct ScriptedModel {
    responses: Mutex<Vec<AssembledAttempt>>,
}

impl std::fmt::Debug for ScriptedModel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScriptedModel").finish_non_exhaustive()
    }
}

impl ModelClient for ScriptedModel {
    fn complete<'a>(
        &'a self,
        _request: &'a prax_contract::llm::LlmRequest,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<AssembledAttempt, prax_contract::llm::LlmFailure>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            let next = self.responses.lock().expect("script lock poisoned").pop();
            Ok(next.unwrap_or_else(|| text_attempt("done")))
        })
    }
}

/// A settled answer carrying usage — the only input the compactor's
/// threshold reads.
fn answer_with_usage(input: u64, output: u64) -> AssembledAttempt {
    AssembledAttempt {
        content: vec![ContentBlock::Text {
            text: "settled answer".to_owned(),
        }],
        finish: FinishReason::Stop,
        usage: Some(TokenUsage {
            input,
            output,
            ..TokenUsage::default()
        }),
        chunks: Vec::new(),
    }
}

fn text_attempt(text: &str) -> AssembledAttempt {
    AssembledAttempt {
        content: vec![ContentBlock::Text {
            text: text.to_owned(),
        }],
        finish: FinishReason::Stop,
        usage: None,
        chunks: Vec::new(),
    }
}

/// A deterministic summary — the real engine over a scripted seam.
struct ScriptedSummary;

impl Summarizer for ScriptedSummary {
    fn summarize<'a>(
        &'a self,
        _events: &'a [prax_contract::session::SessionEvent],
    ) -> Pin<Box<dyn Future<Output = String> + Send + 'a>> {
        Box::pin(async move {
            "structured summary: goals, work done, decisions, open threads".to_owned()
        })
    }
}

/// A compactor that wants every session and refuses every compaction —
/// the failure shape injected through the CONTRACT slot, the same one
/// the gateway's pinned tests used (the `Summarizer` seam itself is
/// infallible, so an unreachable model degrades to a note there, not
/// to an error).
struct AlwaysFailingCompactor;

impl Compactor for AlwaysFailingCompactor {
    fn should_compact(&self, _session: &SessionHandle) -> bool {
        true
    }

    fn compact<'a>(
        &'a self,
        _session: &'a SessionHandle,
    ) -> Pin<Box<dyn Future<Output = Result<CompactionId, CompactionError>> + Send + 'a>> {
        Box::pin(async move { Err(CompactionError::UnsafeBoundary) })
    }
}

/// A live context with `compactor` published under the CONTRACT slot —
/// exactly the publication the compaction plugin makes. The seat is
/// inert on drop (withdrawal is the explicit `remove()`), but the
/// caller keeps it alive to make that fact local and visible.
fn context_with(
    compactor: Arc<dyn Compactor>,
) -> (
    Context,
    cordis_core::service::ServicePublication<CompactorSlot>,
) {
    let context = Context::new();
    let seat = context
        .provide(Arc::new(CompactorSlot { compactor }))
        .expect("the compactor seats under the slot");
    (context, seat)
}

/// The driver rig: real store, empty registry (no tool step), scripted
/// prompt, and an optional context — `None` is the hand-built rig the
/// rest of this crate's tests use.
fn driver_with_context(
    model: Arc<dyn ModelClient>,
    context: Option<Context>,
) -> (Arc<dyn SessionStore>, SessionHandle, ReactDriver) {
    let sessions: Arc<dyn SessionStore> = Arc::new(SessionCore::new(Arc::new(InMemorySink::new())));
    let handle = sessions.create(None, now_millis()).expect("session");
    let registry: Arc<dyn ToolRegistry> = Arc::new(ToolRegistryService::new());
    let executor: Arc<dyn ToolExecutor> =
        Arc::new(ToolExecutorService::new(Arc::clone(&registry), 2));
    let prompt: Arc<dyn SystemPrompt> = Arc::new(SystemPromptService::new("Prax".to_owned()));
    let driver = ReactDriver::new(
        Arc::clone(&sessions),
        registry,
        executor,
        prompt,
        model,
        ModelRoute {
            provider: "scripted".to_owned(),
            model: "scripted".to_owned(),
        },
        BackoffPolicy::default(),
    );
    let driver = match context {
        Some(context) => driver.with_context(context),
        None => driver,
    };
    (sessions, handle, driver)
}

/// The log's `Compaction` marker count.
fn compaction_markers(events: &[prax_contract::session::SessionEvent]) -> usize {
    events
        .iter()
        .filter(|event| matches!(event.data, SessionEventData::Compaction { .. }))
        .count()
}

/// The durable `SystemMessage` notes on the log.
fn notes(events: &[prax_contract::session::SessionEvent]) -> Vec<&str> {
    events
        .iter()
        .filter_map(|event| match &event.data {
            SessionEventData::SystemMessage { message, .. } => Some(message.as_str()),
            _ => None,
        })
        .collect()
}

/// THE headline: a session pushed past the threshold, one turn driven
/// through the REAL driver with the REAL compaction engine mounted in
/// the context, and no gateway anywhere — the marker lands at the
/// turn boundary. Red on the old tree: zero markers (only the
/// gateway's post-turn hook ever compacted, and it is not involved
/// here).
#[tokio::test]
async fn a_turn_past_the_threshold_compacts_without_a_gateway() {
    let service = CompactionService::new(
        Arc::new(ScriptedSummary),
        CompactionPolicy {
            threshold_tokens: 100,
            min_events: 2,
        },
    );
    let (context, _seat) = context_with(Arc::new(service));
    let model = Arc::new(ScriptedModel {
        responses: Mutex::new(vec![answer_with_usage(150, 50)]),
    });
    let (sessions, handle, driver) = driver_with_context(model, Some(context));
    let agent = AgentId(uuid::Uuid::new_v4());

    let report = driver
        .run_turn(agent, &handle.id(), "hello")
        .await
        .expect("the turn settles");
    assert_eq!(report.final_text, "settled answer");

    let events = handle.events(None);
    assert_eq!(
        compaction_markers(&events),
        1,
        "exactly one marker committed after the turn — red on the old tree (zero)"
    );
    let _ = sessions;
}

/// Below the threshold, the same boundary asks and declines: no
/// marker, no note — the policy (not the loop) decides.
#[tokio::test]
async fn below_the_threshold_no_marker_and_no_note() {
    let service = CompactionService::new(
        Arc::new(ScriptedSummary),
        CompactionPolicy {
            threshold_tokens: 100,
            min_events: 2,
        },
    );
    let (context, _seat) = context_with(Arc::new(service));
    // 40 tokens — under the 100 threshold.
    let model = Arc::new(ScriptedModel {
        responses: Mutex::new(vec![answer_with_usage(30, 10)]),
    });
    let (_sessions, handle, driver) = driver_with_context(model, Some(context));

    driver
        .run_turn(AgentId(uuid::Uuid::new_v4()), &handle.id(), "hello")
        .await
        .expect("the turn settles");

    let events = handle.events(None);
    assert_eq!(
        compaction_markers(&events),
        0,
        "under the threshold: no marker"
    );
    assert!(
        notes(&events).is_empty(),
        "under the threshold: no note either — {:?}",
        notes(&events)
    );
}

/// No compactor in the stack — a hand-built driver with no context at
/// all, and one wired to a context that never got the slot — behaves
/// exactly as before: the turn settles with its report, no error, no
/// marker, no note. The test harnesses without compaction stay
/// untouched.
#[tokio::test]
async fn without_a_compactor_the_turn_reports_exactly_as_before() {
    let scripted = Arc::new(ScriptedModel {
        responses: Mutex::new(vec![answer_with_usage(150, 50)]),
    });
    let model: Arc<dyn ModelClient> = scripted;
    // (a) no context at all (every pre-existing rig's shape).
    let (_sessions, handle, driver) = driver_with_context(model, None);
    let report = driver
        .run_turn(AgentId(uuid::Uuid::new_v4()), &handle.id(), "hello")
        .await
        .expect("the turn settles");
    assert_eq!(report.final_text, "settled answer");
    let events = handle.events(None);
    assert_eq!(compaction_markers(&events), 0);
    assert_eq!(notes(&events), Vec::<&str>::new(), "no note expected");

    // (b) a live context whose posture names no compactor — with its
    // own scripted answer (the model is stateful per call).
    let empty_context = Context::new();
    let second: Arc<dyn ModelClient> = Arc::new(ScriptedModel {
        responses: Mutex::new(vec![answer_with_usage(150, 50)]),
    });
    let (_sessions, handle, driver) = driver_with_context(second, Some(empty_context));
    let report = driver
        .run_turn(AgentId(uuid::Uuid::new_v4()), &handle.id(), "hello")
        .await
        .expect("the turn still settles without the slot");
    assert_eq!(report.final_text, "settled answer");
    let events = handle.events(None);
    assert_eq!(compaction_markers(&events), 0);
    assert_eq!(notes(&events), Vec::<&str>::new(), "no note expected");
}

/// A failing compaction (the refusing compactor through the CONTRACT
/// slot, the shape the gateway's pinned test injected) is named
/// durably and never fails the turn that just succeeded: the report
/// comes back settled, no marker commits, and the note carries the
/// failure verbatim — with no turn-failed note beside it.
#[tokio::test]
async fn a_failing_compaction_names_the_failure_and_still_settles() {
    let (context, _seat) = context_with(Arc::new(AlwaysFailingCompactor));
    let model = Arc::new(ScriptedModel {
        responses: Mutex::new(vec![answer_with_usage(150, 50)]),
    });
    let (_sessions, handle, driver) = driver_with_context(model, Some(context));

    let report = driver
        .run_turn(AgentId(uuid::Uuid::new_v4()), &handle.id(), "hello")
        .await
        .expect("the settled turn is NOT failed by its compaction");
    assert_eq!(report.final_text, "settled answer");

    let events = handle.events(None);
    assert_eq!(
        compaction_markers(&events),
        0,
        "a failed compaction commits no marker"
    );
    let note = notes(&events)
        .into_iter()
        .find(|note| note.contains("compaction failed"))
        .expect("the failed compaction must be named in the session — red on the old tree");
    assert_eq!(
        note,
        format!("compaction failed: {}", CompactionError::UnsafeBoundary),
        "the note carries the compactor's refusal verbatim"
    );
    assert!(
        !notes(&events)
            .iter()
            .any(|note| note.contains("turn failed")),
        "the note is the compactor's, not a turn failure: {:?}",
        notes(&events)
    );
}
