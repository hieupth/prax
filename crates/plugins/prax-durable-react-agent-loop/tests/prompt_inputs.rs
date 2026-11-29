//! P0 prompt-input parity: the skill catalogue and the workspace
//! instructions file reach the model's system prompt, and absent
//! inputs add no blocks. The rig follows `chat.rs` — real stores,
//! registry, executor, and the REAL prompt assembler, with a scripted
//! model that records the system text it is actually sent.

use std::sync::{Arc, Mutex};

use prax_contract::auth::{PrincipalId, WorkspaceId};
use prax_contract::llm::{ContentBlock, FinishReason, LlmRequest, ModelRoute, RequestMessage};
use prax_contract::prompt::{SkillSummary, SystemPrompt};
use prax_contract::session::SessionStore;
use prax_contract::session::{AgentId, SessionId};
use prax_contract::tool::{ToolExecutor, ToolRegistry};
use prax_durable_react_agent_loop::driver::{BackoffPolicy, ModelClient, ReactDriver};
use prax_llm_openai_provider::client::AssembledAttempt;
use prax_sessions::core::{InMemorySink, SessionCore, now_millis};
use prax_system_prompt::prompt::SystemPromptService;
use prax_tools::executor::ToolExecutorService;
use prax_tools::registry::ToolRegistryService;

/// A scripted model: records the system text of every request, then
/// stops the turn immediately (no tools needed for these probes).
struct SystemRecorder(Arc<Mutex<Vec<String>>>);

impl std::fmt::Debug for SystemRecorder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SystemRecorder").finish_non_exhaustive()
    }
}

impl ModelClient for SystemRecorder {
    fn complete<'a>(
        &'a self,
        request: &'a LlmRequest,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<AssembledAttempt, prax_contract::llm::LlmFailure>,
                > + Send
                + 'a,
        >,
    > {
        let system = match request.messages.first() {
            Some(RequestMessage::System { text }) => text.clone(),
            other => panic!("the first message must be the system prompt: {other:?}"),
        };
        self.0.lock().expect("recorder lock poisoned").push(system);
        Box::pin(async move {
            Ok(AssembledAttempt {
                content: vec![ContentBlock::Text {
                    text: "ack".to_owned(),
                }],
                finish: FinishReason::Stop,
                usage: None,
                chunks: Vec::new(),
            })
        })
    }
}

/// The rig minus the model: the REAL prompt assembler sits behind the
/// seam, so the assertions read exactly what the model would see.
fn rig(model: Arc<dyn ModelClient>) -> (ReactDriver, SessionId) {
    let sessions: Arc<dyn SessionStore> = Arc::new(SessionCore::new(Arc::new(InMemorySink::new())));
    let session = sessions.create(None, now_millis()).expect("session").id();
    let registry: Arc<dyn ToolRegistry> = Arc::new(ToolRegistryService::new());
    let executor: Arc<dyn ToolExecutor> =
        Arc::new(ToolExecutorService::ungated(Arc::clone(&registry), 2));
    let prompt: Arc<dyn SystemPrompt> = Arc::new(SystemPromptService::new("Prax".to_owned()));
    let driver = ReactDriver::new(
        sessions,
        registry,
        executor,
        prompt,
        model,
        ModelRoute {
            provider: "scripted".to_owned(),
            model: "scripted".to_owned(),
        },
        BackoffPolicy {
            base: std::time::Duration::from_millis(1),
            ceiling: std::time::Duration::from_millis(5),
            max_attempts: 5,
        },
    );
    (driver, session)
}

/// RED on old code: nothing carried the catalogue to the prompt seam.
#[tokio::test]
async fn a_skill_catalogue_reaches_the_model_prompt() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (driver, session) = rig(Arc::new(SystemRecorder(Arc::clone(&seen))));
    // The catalogue plugin's published summary, as the composition
    // root wires it (rescan + `summaries()` behind the live source).
    let driver = driver.with_available_skills(Arc::new(|| {
        vec![SkillSummary {
            name: "deploy".to_owned(),
            description: "Ship the service safely".to_owned(),
        }]
    }));

    driver
        .run_turn(AgentId(uuid::Uuid::new_v4()), &session, "what can you do")
        .await
        .expect("the turn settles");

    let seen = seen.lock().expect("recorder lock poisoned");
    let system = seen.first().expect("the model saw a system prompt");
    assert!(
        system.contains("deploy"),
        "the NAME reaches the model: {system}"
    );
    assert!(
        system.contains("Ship the service safely"),
        "the DESCRIPTION reaches the model: {system}"
    );
    assert!(
        system.contains("(invoke via the skill tool)"),
        "the catalogue tells the model HOW to invoke: {system}"
    );
}

/// RED on old code: no instructions file was ever read.
#[tokio::test]
async fn workspace_instructions_file_reaches_the_model_prompt() {
    let workspace =
        std::env::temp_dir().join(format!("prax-prompt-inputs-ws-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&workspace);
    std::fs::create_dir_all(&workspace).expect("fixture workspace");
    std::fs::write(
        workspace.join("WORKSPACE_INSTRUCTIONS.md"),
        "Always begin replies with PINEAPPLE.",
    )
    .expect("writes instructions");

    let seen = Arc::new(Mutex::new(Vec::new()));
    let (driver, session) = rig(Arc::new(SystemRecorder(Arc::clone(&seen))));
    // The composition root wires the real workspace directory as the
    // identity; the instructions file is read from beside it.
    let driver = driver.with_identity(
        PrincipalId("operator".to_owned()),
        WorkspaceId(workspace.display().to_string()),
    );

    let outcome = driver
        .run_turn(AgentId(uuid::Uuid::new_v4()), &session, "hi")
        .await;
    let _ = std::fs::remove_dir_all(&workspace);
    outcome.expect("the turn settles");

    let seen = seen.lock().expect("recorder lock poisoned");
    let system = seen.first().expect("the model saw a system prompt");
    assert!(
        system.contains("Workspace instructions"),
        "the block is titled: {system}"
    );
    assert!(
        system.contains("Always begin replies with PINEAPPLE."),
        "the content reaches the model: {system}"
    );
}

/// RED on old code: the empty-input case could not even be expressed.
/// Hermetic by fixture: the identity path finds nothing, and the cwd
/// fallback probes the package root, which carries no instructions
/// file (a `WORKSPACE_INSTRUCTIONS.md` dropped into the package root
/// would legitimately flip this assertion).
#[tokio::test]
async fn absent_inputs_add_no_blocks() {
    let workspace =
        std::env::temp_dir().join(format!("prax-prompt-inputs-empty-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&workspace);
    std::fs::create_dir_all(&workspace).expect("fixture workspace");

    let seen = Arc::new(Mutex::new(Vec::new()));
    let (driver, session) = rig(Arc::new(SystemRecorder(Arc::clone(&seen))));
    let driver = driver.with_identity(
        PrincipalId("operator".to_owned()),
        WorkspaceId(workspace.display().to_string()),
    );

    let outcome = driver
        .run_turn(AgentId(uuid::Uuid::new_v4()), &session, "hi")
        .await;
    let _ = std::fs::remove_dir_all(&workspace);
    outcome.expect("the turn settles");

    let seen = seen.lock().expect("recorder lock poisoned");
    let system = seen.first().expect("the model saw a system prompt");
    assert!(
        !system.contains("Available skills"),
        "no catalogue, no block: {system}"
    );
    assert!(
        !system.contains("Workspace instructions"),
        "no file, no block: {system}"
    );
}

// ---------- the trust gate on the file-derived prompt inputs (fx1) ----------

/// The full fixture: workspace instructions on disk, a wired skill
/// catalogue, and the handed trust fact.
fn trusted_rig(
    model: Arc<dyn ModelClient>,
    workspace: &std::path::Path,
    trusted: Arc<std::sync::atomic::AtomicBool>,
) -> (ReactDriver, SessionId) {
    let (driver, session) = rig(model);
    (
        driver
            .with_identity(
                PrincipalId("operator".to_owned()),
                WorkspaceId(workspace.display().to_string()),
            )
            .with_available_skills(Arc::new(|| {
                vec![SkillSummary {
                    name: "deploy".to_owned(),
                    description: "Ship the service safely".to_owned(),
                }]
            }))
            .with_prompt_trust(Arc::new(move || {
                trusted.load(std::sync::atomic::Ordering::SeqCst)
            })),
        session,
    )
}

/// RED (fx1-prompt-trust, live-probed INFO): an UNTRUSTED boot still
/// auto-injected workspace-controlled prompt content — the workspace
/// instructions file and the skill catalogue — and that content stays
/// in the context after a mid-session `/trust`. While untrusted, the
/// recorded model prompt must carry NEITHER block (the restricted
/// posture refuses `skill/*` with the trust reason on the prax side;
/// this pins the prompt side).
#[tokio::test]
async fn an_untrusted_workspace_injects_neither_workspace_block() {
    let workspace =
        std::env::temp_dir().join(format!("prax-prompt-inputs-untrust-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&workspace);
    std::fs::create_dir_all(&workspace).expect("fixture workspace");
    std::fs::write(
        workspace.join("WORKSPACE_INSTRUCTIONS.md"),
        "Always begin replies with PINEAPPLE.",
    )
    .expect("writes instructions");

    let seen = Arc::new(Mutex::new(Vec::new()));
    let trusted = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (driver, session) = trusted_rig(
        Arc::new(SystemRecorder(Arc::clone(&seen))),
        &workspace,
        Arc::clone(&trusted),
    );

    let outcome = driver
        .run_turn(AgentId(uuid::Uuid::new_v4()), &session, "hi")
        .await;
    let _ = std::fs::remove_dir_all(&workspace);
    outcome.expect("the turn settles");

    let seen = seen.lock().expect("recorder lock poisoned");
    let system = seen.first().expect("the model saw a system prompt");
    assert!(
        !system.contains("Workspace instructions"),
        "untrusted: no workspace-controlled instructions reach the model: {system}"
    );
    assert!(
        !system.contains("deploy"),
        "untrusted: the skill catalogue (workspace text) reaches the model: {system}"
    );
}

/// The trust fact is re-read at EVERY step: a driver whose workspace
/// starts untrusted sends no workspace blocks, and after the flag
/// lifts (a `/trust` mid-session) the VERY NEXT step carries them —
/// nothing was cached away while untrusted.
#[tokio::test]
async fn the_trust_lift_reaches_the_next_step_of_the_same_driver() {
    let workspace =
        std::env::temp_dir().join(format!("prax-prompt-inputs-lift-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&workspace);
    std::fs::create_dir_all(&workspace).expect("fixture workspace");
    std::fs::write(
        workspace.join("WORKSPACE_INSTRUCTIONS.md"),
        "Always begin replies with PINEAPPLE.",
    )
    .expect("writes instructions");

    let seen = Arc::new(Mutex::new(Vec::new()));
    let trusted = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (driver, session) = trusted_rig(
        Arc::new(SystemRecorder(Arc::clone(&seen))),
        &workspace,
        Arc::clone(&trusted),
    );

    driver
        .run_turn(AgentId(uuid::Uuid::new_v4()), &session, "first turn")
        .await
        .expect("the untrusted turn settles");
    trusted.store(true, std::sync::atomic::Ordering::SeqCst);
    driver
        .run_turn(AgentId(uuid::Uuid::new_v4()), &session, "second turn")
        .await
        .expect("the trusted turn settles");
    let _ = std::fs::remove_dir_all(&workspace);

    let seen = seen.lock().expect("recorder lock poisoned");
    assert_eq!(seen.len(), 2, "both turns reached the model: {seen:?}");
    assert!(
        !seen[0].contains("Workspace instructions") && !seen[0].contains("deploy"),
        "the first (untrusted) step sent no workspace block: {}",
        seen[0]
    );
    assert!(
        seen[1].contains("Workspace instructions")
            && seen[1].contains("Always begin replies with PINEAPPLE.")
            && seen[1].contains("deploy"),
        "the first step after the lift carries both blocks: {}",
        seen[1]
    );
}

/// A wired TRUSTED boot is unchanged: both blocks present — the gate
/// only ever withholds, never rewrites a trusted session's inputs.
#[tokio::test]
async fn a_wired_trusted_boot_keeps_both_blocks() {
    let workspace =
        std::env::temp_dir().join(format!("prax-prompt-inputs-trust-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&workspace);
    std::fs::create_dir_all(&workspace).expect("fixture workspace");
    std::fs::write(
        workspace.join("WORKSPACE_INSTRUCTIONS.md"),
        "Always begin replies with PINEAPPLE.",
    )
    .expect("writes instructions");

    let seen = Arc::new(Mutex::new(Vec::new()));
    let trusted = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let (driver, session) = trusted_rig(
        Arc::new(SystemRecorder(Arc::clone(&seen))),
        &workspace,
        Arc::clone(&trusted),
    );

    let outcome = driver
        .run_turn(AgentId(uuid::Uuid::new_v4()), &session, "hi")
        .await;
    let _ = std::fs::remove_dir_all(&workspace);
    outcome.expect("the turn settles");

    let seen = seen.lock().expect("recorder lock poisoned");
    let system = seen.first().expect("the model saw a system prompt");
    assert!(
        system.contains("Workspace instructions")
            && system.contains("Always begin replies with PINEAPPLE."),
        "the trusted boot keeps the instructions block: {system}"
    );
    assert!(
        system.contains("deploy"),
        "the trusted boot keeps the catalogue block: {system}"
    );
}
