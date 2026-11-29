//! End-to-end over the REAL path: a booted stack (gateway on an
//! ephemeral loopback port, bearer token, scripted model through the
//! builder's model seam), the prax-tui gateway client attached over
//! HTTP + SSE — one streamed turn landing in the transcript, the trust
//! lift through the real seam, the session visible to `--continue`,
//! and a SECOND, fully fresh stack over the same data dir continuing
//! that conversation (the leg a real `prax --tui --continue` takes:
//! new process, fresh registry, durable log). This is the proof that
//! stack → gateway → SSE → backend holds together.

use std::future::Future;
use std::path::Path;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use prax::BootStackBuilder;
use prax::StackConfig;
use prax::TrustSeam;
use prax::contract::llm::AssembledAttempt;
use prax::contract::llm::ContentBlock;
use prax::contract::llm::FinishReason;
use prax::contract::llm::LlmFailure;
use prax::contract::llm::LlmRequest;
use prax::contract::llm::ModelClient;
use prax::contract::llm::TokenUsage;
use prax_contract::session::SessionId;
use prax_tui::ChatBackend;
use prax_tui::StreamEvent;
use prax_tui::gateway::GatewayBackend;
use prax_tui::gateway::Resume;

fn boot_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("prax-tui-e2e-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir boot dir");
    dir
}

/// The TUI boot's own shape: gateway on, ask posture, EPHEMERAL
/// loopback port, bearer token.
fn tui_config(dir: &Path) -> StackConfig {
    StackConfig {
        gateway: true,
        permissive: false,
        workspace: dir.to_path_buf(),
        data_dir: dir.join("data"),
        port: 0,
        token: Some("e2e-bearer".to_owned()),
    }
}

/// The boot's trust posture: restricted until the operator store has
/// a record, trusted once it does (what a real second boot reads).
#[derive(Clone, Copy)]
enum BootTrust {
    Restricted,
    Trusted,
}

/// Boot a TUI-shaped stack over `dir` and serve its gateway, in the
/// `trust` posture.
async fn boot_served_stack(
    dir: &Path,
    model: Arc<dyn ModelClient>,
    trust: BootTrust,
) -> (
    prax::core::host::Host,
    tokio::task::JoinHandle<()>,
    std::net::SocketAddr,
) {
    let builder = BootStackBuilder::new(tui_config(dir))
        .model_client(model)
        .with_policy_config(prax::PolicyConfig {
            trusted: matches!(trust, BootTrust::Trusted),
            ..prax::PolicyConfig::default()
        })
        .with_trust_seam(TrustSeam {
            // An isolated operator store: the lift writes HERE, never
            // into the process owner's config home.
            store: dir.join("operator-config/prax/trusted.toml"),
            launch_dir: dir.to_path_buf(),
        });
    let stack = builder.build().await.expect("the stack boots");
    let listener = stack.listener.expect("tui posture binds a listener");
    let app = stack.app.expect("tui posture assembles the gateway");
    let addr = stack.addr.expect("tui posture names its address");
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    // The caller only owns the host (for the shutdown) and the served
    // address; the listener and router moved into the serve task.
    (stack.host, server, addr)
}

/// Stop a served stack: no leftover listener, no leftover task.
async fn stop_served_stack(host: prax::core::host::Host, server: tokio::task::JoinHandle<()>) {
    server.abort();
    let _ = server.await;
    host.shutdown().await.expect("the stack tears down cleanly");
}

/// One streamed turn through `backend`, bounded so a broken pump fails
/// the test instead of hanging it.
async fn run_streamed_turn(
    backend: Arc<GatewayBackend>,
    session: SessionId,
    prompt: &str,
    events: Arc<Mutex<Vec<StreamEvent>>>,
) -> prax_tui::TurnOutcome {
    let prompt = prompt.to_owned();
    tokio::time::timeout(
        Duration::from_secs(60),
        tokio::task::spawn_blocking(move || {
            backend.run_turn_streaming(&session, &prompt, &mut |event| {
                events.lock().expect("sink lock").push(event);
            })
        }),
    )
    .await
    .expect("the turn settles, it does not hang")
    .expect("the turn thread joins")
    .expect("the turn succeeds")
}

/// Whether the stream landed the assistant `text`.
fn landed_assistant(events: &[StreamEvent], text: &str) -> bool {
    events.iter().any(|event| {
        matches!(
            event,
            StreamEvent::Block(prax_tui::blocks::Block::Assistant(landed))
                if landed.as_str() == text
        )
    })
}

/// Whether the stream closed with the settle note.
fn landed_settlement(events: &[StreamEvent]) -> bool {
    events.iter().any(|event| {
        matches!(
            event,
            StreamEvent::Block(prax_tui::blocks::Block::Note(note))
                if note.contains("settled")
        )
    })
}

/// One attempt calling `builtin/todo` (allowed in every shipped mode),
/// then one final answer with usage.
struct TodoThenText;

impl ModelClient for TodoThenText {
    fn complete<'a>(
        &'a self,
        _request: &'a LlmRequest,
    ) -> Pin<Box<dyn Future<Output = Result<AssembledAttempt, LlmFailure>> + Send + 'a>> {
        static CALLS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        Box::pin(async move {
            let call = CALLS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if call == 0 {
                Ok(AssembledAttempt {
                    content: vec![ContentBlock::ToolCall {
                        id: prax::contract::tool::ToolCallId(format!("call-{call}")),
                        name: "builtin/todo".to_owned(),
                        arguments: r#"{"todos":[{"content":"một","status":"completed"},{"content":"hai","status":"pending"}]}"#.to_owned(),
                    }],
                    finish: FinishReason::ToolCalls,
                    usage: None,
                    chunks: Vec::new(),
                })
            } else {
                Ok(AssembledAttempt {
                    content: vec![ContentBlock::Text {
                        text: "việc đã ghi xong".to_owned(),
                    }],
                    finish: FinishReason::Stop,
                    usage: Some(TokenUsage {
                        input: 42,
                        output: 7,
                        ..TokenUsage::default()
                    }),
                    chunks: Vec::new(),
                })
            }
        })
    }
}

/// A model that always answers with one fixed text — the second
/// stack's scripted provider.
struct FinalTextModel {
    text: String,
}

impl ModelClient for FinalTextModel {
    fn complete<'a>(
        &'a self,
        _request: &'a LlmRequest,
    ) -> Pin<Box<dyn Future<Output = Result<AssembledAttempt, LlmFailure>> + Send + 'a>> {
        let text = self.text.clone();
        Box::pin(async move {
            Ok(AssembledAttempt {
                content: vec![ContentBlock::Text { text }],
                finish: FinishReason::Stop,
                usage: None,
                chunks: Vec::new(),
            })
        })
    }
}

/// The whole journey: attach, trust, one streamed turn, then a SECOND
/// stack (fresh process shape: fresh registry, durable log) continuing
/// the conversation through `--continue` semantics.
#[expect(
    clippy::too_many_lines,
    reason = "one linear journey over two real stacks; splitting it would \
              share hidden state or duplicate the rig"
)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_real_stack_serves_the_tui_over_the_gateway() {
    let dir = boot_dir("journey");
    let (host, server, addr) =
        boot_served_stack(&dir, Arc::new(TodoThenText), BootTrust::Restricted).await;

    // Attach: the first frame's status-line facts are the gateway's
    // truth — the REAL restricted posture, untrusted.
    let backend = Arc::new(
        GatewayBackend::connect(addr.port(), Some("e2e-bearer".to_owned()))
            .expect("the backend attaches"),
    );
    assert!(
        !backend.is_trusted(),
        "an untrusted launch directory boots restricted"
    );
    assert_eq!(
        backend.mode(),
        "chưa tin cậy",
        "the restricted posture renders the restricted label"
    );

    // `/trust` through the wire: the REAL seam persists the record and
    // lifts the live policy; the report flips in the same call.
    let note = backend.trust_workspace().expect("the lift lands");
    assert!(note.contains("tin cậy"), "the note confirms the lift");
    assert!(backend.is_trusted(), "the trust fact flipped");
    assert_eq!(backend.mode(), "default", "the posture follows the lift");

    // One streamed turn: tool call + live body + text + settlement,
    // straight through the gateway's SSE.
    let session = backend.new_session().expect("the conversation mints");
    let events = Arc::new(Mutex::new(Vec::new()));
    let outcome = run_streamed_turn(
        Arc::clone(&backend),
        session.clone(),
        "ghi việc",
        Arc::clone(&events),
    )
    .await;
    {
        let events = events.lock().expect("sink lock");
        assert!(
            events.iter().any(|event| matches!(event,
                StreamEvent::Block(prax_tui::blocks::Block::ToolCall { name, .. })
                if name.as_str() == "builtin/todo")),
            "the tool call streamed mid-turn: {events:?}"
        );
        assert!(
            events.iter().any(|event| matches!(event,
                StreamEvent::ToolBody { nth: 0, body_tail }
                if !body_tail.is_empty())),
            "the tool's live body filled the block: {events:?}"
        );
        assert!(
            landed_assistant(&events, "việc đã ghi xong"),
            "the assistant text landed at commit: {events:?}"
        );
        assert!(landed_settlement(&events), "the turn settled: {events:?}");
    }
    assert_eq!(
        outcome.final_text, "việc đã ghi xong",
        "the settled report carries the model's text"
    );
    assert_eq!(
        outcome.todo,
        Some((1, 2)),
        "the todo tool's wire event is the session's task list"
    );
    assert_eq!(
        outcome.usage,
        Some(TokenUsage {
            input: 42,
            output: 7,
            ..TokenUsage::default()
        }),
        "the settled report carries the usage"
    );

    // A second attach on the SAME gateway: `--continue` resolves the
    // session and replays its history.
    let second = GatewayBackend::connect(addr.port(), Some("e2e-bearer".to_owned()))
        .expect("the second attach lands");
    let (replayed_session, replayed) = second
        .resolve_resume(Resume::Continue)
        .expect("the continue resolves")
        .expect("a session exists on the gateway");
    assert_eq!(
        replayed_session, session,
        "the continue reopened the same durable session"
    );
    assert_eq!(replayed.turns, 1, "the log holds one turn");
    assert_eq!(replayed.todo, Some((1, 2)), "the task list replayed");
    assert!(
        replayed.blocks.iter().any(|block| matches!(block,
                prax_tui::blocks::Block::User(text) if text.as_str() == "ghi việc")),
        "the user message replayed: {:?}",
        replayed.blocks
    );
    assert!(
        replayed.blocks.iter().any(|block| matches!(block,
            prax_tui::blocks::Block::ToolCall { name, body, .. }
            if name.as_str() == "builtin/todo" && !body.is_empty())),
        "the replayed tool block carries its settled body: {:?}",
        replayed.blocks
    );
    drop(second);

    // ---------- the `prax --tui --continue` journey ----------
    //
    // The first stack is fully torn down; a second one boots over the
    // SAME data dir with a FRESH registry (the persisted trust record
    // from the lift is what a real second boot reads) and the attach
    // goes through Resume::Continue — the leg the same-gateway
    // re-attach never exercised.
    // The first stack is fully torn down before the second boots: the
    // jsonl write leases go with it.
    stop_served_stack(host, server).await;

    let (host_two, server_two, addr_two) = boot_served_stack(
        &dir,
        Arc::new(FinalTextModel {
            text: "lượt hai".to_owned(),
        }),
        BootTrust::Trusted,
    )
    .await;
    let continued = GatewayBackend::connect(addr_two.port(), Some("e2e-bearer".to_owned()))
        .expect("the second attach lands");
    let (reopened, history) = continued
        .resolve_resume(Resume::Continue)
        .expect("the continue resolves")
        .expect("a session exists on the fresh stack");
    assert_eq!(
        reopened, session,
        "the continue reopens the SAME durable session"
    );
    assert_eq!(history.turns, 1, "turn one's history replays first");
    assert!(
        history.blocks.iter().any(|block| matches!(block,
            prax_tui::blocks::Block::Assistant(text) if text.as_str() == "việc đã ghi xong")),
        "turn one's answer replays: {:?}",
        history.blocks
    );

    // The second turn runs in the REOPENED session through the freshly
    // bound agent.
    let second_events = Arc::new(Mutex::new(Vec::new()));
    let second_outcome = run_streamed_turn(
        Arc::new(continued),
        reopened.clone(),
        "tiếp tục",
        Arc::clone(&second_events),
    )
    .await;
    assert_eq!(
        second_outcome.final_text, "lượt hai",
        "the second turn's text landed"
    );
    {
        let second_events = second_events.lock().expect("sink lock");
        assert!(
            landed_assistant(&second_events, "lượt hai"),
            "the second turn streamed its text: {second_events:?}"
        );
        assert!(
            landed_settlement(&second_events),
            "the second turn settled: {second_events:?}"
        );
    }

    // One session still: the bind minted nothing.
    let listing = prax_gateway_client::GatewayClient::at_loopback(
        addr_two.port(),
        Some("e2e-bearer".to_owned()),
    )
    .recent_sessions()
    .await
    .expect("the listing reads");
    assert_eq!(
        listing.len(),
        1,
        "the continue minted no session: {listing:?}"
    );
    assert_eq!(
        listing[0].id,
        reopened.0.to_string(),
        "the one session is the conversation"
    );

    // A third attach sees BOTH turns in that one session.
    let third = GatewayBackend::connect(addr_two.port(), Some("e2e-bearer".to_owned()))
        .expect("the third attach lands");
    let (_, both_turns) = third
        .resolve_resume(Resume::Continue)
        .expect("the continue resolves")
        .expect("a session exists");
    assert_eq!(both_turns.turns, 2, "both turns live in one log");
    assert!(
        both_turns.blocks.iter().any(|block| matches!(block,
                prax_tui::blocks::Block::User(text) if text.as_str() == "tiếp tục")),
        "the second ask replays: {:?}",
        both_turns.blocks
    );
    assert!(
        both_turns.blocks.iter().any(|block| matches!(block,
                prax_tui::blocks::Block::Assistant(text) if text.as_str() == "lượt hai")),
        "the second answer replays: {:?}",
        both_turns.blocks
    );
    drop(third);

    stop_served_stack(host_two, server_two).await;
}
