//! The user-sim rig: real plugins, scripted model, fresh workspace.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use cordis_core::Plugin as _;
use prax_approval::approval::ApprovalService;
use prax_builtin_tools::BuiltinToolsPlugin;
use prax_contract::approval::{ApprovalLedger, ApprovalLedgerSlot};
use prax_contract::ledger::{EffectLedger, EffectLedgerSlot};
use prax_contract::llm::{
    ContentBlock, FailureKind, FinishReason, LlmFailure, LlmRequest, ModelClient, ModelRoute,
};
use prax_contract::orchestration::ChildTurnRunner;
use prax_contract::prompt::SystemPrompt;
use prax_contract::session::SessionId;
use prax_contract::session::{SessionStore, SessionStoreSlot};
use prax_contract::tool::{
    ToolExecutor, ToolRegistry, ToolRegistrySlot, VerdictPolicy, VerdictPolicySlot,
};
use prax_durable_react_agent_loop::driver::{BackoffPolicy, ReactDriver};
use prax_llm_openai_provider::client::AssembledAttempt;
use prax_permission_policy::PermissionPolicyService;
use prax_permission_policy::policy::{Effect, Policy, Rule};
use prax_sessions::checkpoint::CheckpointPolicyService;
use prax_sessions::core::{EventSink, InMemorySink, SessionCore};
use prax_shell::terminal::TerminalService;
use prax_shell::terminal_plugin::ConcreteTerminalExecutor;
use prax_system_prompt::prompt::SystemPromptService;
use prax_tools::executor::ToolExecutorService;
use prax_tools::registry::ToolRegistryService;

/// A scripted model: plays responses in PUSH ORDER (first pushed
/// = first returned — FIFO, unlike the upstream rig's LIFO `pop`,
/// which was a footgun); when the script runs dry it answers "done"
/// (so a miscounted script fails the flow loudly, not by hanging).
pub struct ScriptedModel {
    /// The queued responses in play order.
    pub responses: Mutex<std::collections::VecDeque<Result<AssembledAttempt, LlmFailure>>>,
}

impl std::fmt::Debug for ScriptedModel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScriptedModel").finish_non_exhaustive()
    }
}

impl ModelClient for ScriptedModel {
    fn complete<'a>(
        &'a self,
        _request: &'a LlmRequest,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<AssembledAttempt, LlmFailure>> + Send + 'a>,
    > {
        Box::pin(async move {
            let next = self
                .responses
                .lock()
                .expect("script lock poisoned")
                .pop_front();
            next.unwrap_or_else(|| Ok(text_attempt("done", FinishReason::Stop)))
        })
    }
}

/// A text-only assistant response.
#[must_use]
pub fn text_attempt(text: &str, finish: FinishReason) -> AssembledAttempt {
    AssembledAttempt {
        content: vec![ContentBlock::Text {
            text: text.to_owned(),
        }],
        finish,
        usage: None,
        chunks: Vec::new(),
    }
}

/// An assistant response calling one tool with one JSON argument.
#[must_use]
pub fn tool_attempt(tool: &str, args: &serde_json::Value) -> AssembledAttempt {
    AssembledAttempt {
        content: vec![ContentBlock::ToolCall {
            id: prax_contract::tool::ToolCallId(format!("call-{}", uuid::Uuid::new_v4())),
            name: tool.to_owned(),
            arguments: args.to_string(),
        }],
        finish: FinishReason::ToolCalls,
        usage: None,
        chunks: Vec::new(),
    }
}

/// A hard provider failure.
#[must_use]
pub fn failure(message: &str) -> LlmFailure {
    LlmFailure {
        message: prax_contract::error::SafeString(message.to_owned()),
        code: prax_contract::error::ProviderFailureCode("500".to_owned()),
        kind: FailureKind::Other,
        status: None,
        retry_after: None,
        provider_request_id: None,
    }
}

/// Everything one simulated conversation needs.
#[expect(
    missing_debug_implementations,
    reason = "Context/Host-like assembly handle; Debug adds nothing"
)]
pub struct Sim {
    /// The driver under test.
    pub driver: Arc<ReactDriver>,
    /// The scripted model (push responses BEFORE running the turn).
    pub model: Arc<ScriptedModel>,
    /// The live tool registry (direct assertions).
    pub registry: Arc<ToolRegistryService>,
    /// The approval service (direct assertions).
    pub approval: Arc<ApprovalService>,
    /// The session store (replay assertions).
    pub sessions: Arc<dyn SessionStore>,
    /// The conversation's session.
    pub session: SessionId,
    /// The agent id the driver uses (session-keyed, like production).
    pub agent: prax_contract::session::AgentId,
    /// The workspace root (a fresh temp dir per sim).
    pub workspace: PathBuf,
}

impl Sim {
    /// A fresh sim: temp workspace, real engine + builtin tools wired
    /// to the script, `builtin/run` allowed, everything else denied.
    ///
    /// # Panics
    ///
    /// Panics on filesystem failures creating the workspace.
    pub async fn new(tag: &str) -> Self {
        let workspace =
            std::env::temp_dir().join(format!("prax-user-sim-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&workspace);
        std::fs::create_dir_all(&workspace).expect("workspace mkdir");

        let sink: Arc<dyn EventSink> = Arc::new(InMemorySink::new());
        let sessions: Arc<dyn SessionStore> = Arc::new(SessionCore::new(sink));
        let session = sessions
            .create(None, prax_sessions::core::now_millis())
            .expect("session")
            .id();

        let registry = Arc::new(ToolRegistryService::new());
        let checkpoint = Arc::new(CheckpointPolicyService::new(Arc::clone(&sessions)));
        let approval = Arc::new(ApprovalService::new(Arc::clone(&sessions)));
        // One engine shared by both seams the terminal plugin publishes
        // in production: the executor slot below and the tracked
        // background-task registry here. Without the registry seat,
        // `builtin/run` refuses `run_in_background` honestly and
        // `builtin/task_output` is not advertised — so a sim without it
        // cannot exercise the parity background path at all.
        let engine = Arc::new(TerminalService::with_default_cwd(&workspace));
        let executor = Arc::new(ConcreteTerminalExecutor {
            engine: Arc::clone(&engine),
        });

        // Mount the builtin tools through the plugin's real apply: the
        // plugin resolves its seams (registry, executor seam, verdict
        // policy, approval ledger, effect ledger) from a live context —
        // exactly what the assembler does after boot. Every seam rides
        // its CONTRACT slot over the concrete service, wired with the
        // provider plugins' own move-and-coerce discipline.
        let ctx = cordis_core::Context::new();
        let registry_seam = Arc::clone(&registry);
        let registry_seam: Arc<dyn ToolRegistry> = registry_seam;
        let _seat_registry = ctx
            .provide(Arc::new(ToolRegistrySlot {
                registry: registry_seam,
            }))
            .expect("provide registry");
        let _seat_executor = ctx
            .provide(Arc::new(prax_contract::terminal::TerminalExecutorService {
                executor,
            }))
            .expect("provide executor");
        let _seat_background = ctx
            .provide(Arc::new(
                prax_contract::background::BackgroundRegistrySlot {
                    registry: Arc::new(prax_shell::background::BackgroundTaskRegistry::new(engine)),
                },
            ))
            .expect("provide background registry");
        let verdicts = Arc::new(PermissionPolicyService {
            policy: Arc::new(Policy::from_rules(
                vec![Rule::exact("builtin/*", Effect::Allow)],
                Effect::Deny,
            )),
        });
        let verdict_seam = Arc::clone(&verdicts);
        let verdict_seam: Arc<dyn VerdictPolicy> = verdict_seam;
        let _seat_policy = ctx
            .provide(Arc::new(VerdictPolicySlot {
                policy: verdict_seam,
            }))
            .expect("provide policy");
        let approval_seam = Arc::clone(&approval);
        let approval_seam: Arc<dyn ApprovalLedger> = approval_seam;
        let _seat_approval = ctx
            .provide(Arc::new(ApprovalLedgerSlot {
                ledger: approval_seam,
            }))
            .expect("provide approval");
        let ledger_seam = Arc::clone(&checkpoint);
        let ledger_seam: Arc<dyn EffectLedger> = ledger_seam;
        let _seat_checkpoint = ctx
            .provide(Arc::new(EffectLedgerSlot {
                ledger: ledger_seam,
            }))
            .expect("provide checkpoint");
        // The session store the todo/rewind tools persist through —
        // builtin-tools requires it at apply time (the same log the
        // checkpoint ledger above already writes).
        let _seat_sessions = ctx
            .provide(Arc::new(SessionStoreSlot {
                store: Arc::clone(&sessions),
            }))
            .expect("provide session store");

        let builtin = BuiltinToolsPlugin::new(workspace.clone());
        let builtin_input = builtin.prepare(()).expect("infallible prepare");
        builtin
            .apply(ctx, &builtin_input)
            .await
            .expect("builtin tools mount");

        let model = Arc::new(ScriptedModel {
            responses: Mutex::new(std::collections::VecDeque::new()),
        });
        let model_handle = Arc::clone(&model);
        // Move-and-coerce: `Arc::clone(&model)` would infer T before
        // the unsizing coercion and fail to typecheck. The same
        // discipline wires the concrete registry/executor/prompt into
        // the driver's CONTRACT seams.
        let model_client: Arc<dyn ModelClient> = model;
        let driver_registry = Arc::clone(&registry);
        let driver_registry: Arc<dyn ToolRegistry> = driver_registry;
        let driver_executor: Arc<dyn ToolExecutor> = Arc::new(ToolExecutorService::ungated(
            Arc::clone(&driver_registry),
            2,
        ));
        let driver_prompt: Arc<dyn SystemPrompt> =
            Arc::new(SystemPromptService::new("sim".to_owned()));
        let driver = Arc::new(ReactDriver::new(
            Arc::clone(&sessions),
            driver_registry,
            driver_executor,
            driver_prompt,
            model_client,
            ModelRoute {
                provider: "sim".to_owned(),
                model: "scripted".to_owned(),
            },
            BackoffPolicy::default(),
        ));
        let agent = prax_contract::session::AgentId(session.0);

        Self {
            driver,
            model: model_handle,
            registry,
            approval,
            sessions,
            session,
            agent,
            workspace,
        }
    }

    /// Run one user message to settlement.
    ///
    /// # Errors
    ///
    /// Driver failures, as human-readable strings.
    pub async fn turn(
        &self,
        text: &str,
    ) -> Result<prax_durable_react_agent_loop::driver::TurnReport, String> {
        self.driver
            .run_turn(self.agent.clone(), &self.session, text)
            .await
            .map_err(|error| format!("turn failed: {error:?}"))
    }

    /// Mount the real delegation stack the way the boot's composition
    /// root does, with ONE deliberate divergence: the orchestration
    /// plugin registers the `task` tool over the REAL subagent manager
    /// (its in-process child executor runs children on THIS sim's
    /// driver) and publishes the manager's interrupt seam; the control
    /// plugin registers the owner tools (`subagent.interrupt`) that
    /// resolve that seam. Unlike the boot (its context publishes
    /// `prax/policy-gate` from the shipped policy), this mount's context
    /// publishes no policy gate, so the orchestration plugin binds no
    /// delegation gate: seating the sim's own posture policy would
    /// refuse every delegation (that policy allows only `builtin/*`),
    /// and these use cases exercise delegation routing and interrupts,
    /// not permission bounding. Delegation use cases call this once
    /// after [`Sim::new`].
    ///
    /// # Panics
    ///
    /// Panics if a plugin's apply refuses — a mount failure here is a
    /// rig wiring bug, not a scenario outcome.
    pub async fn mount_delegation(&self) {
        let ctx = cordis_core::Context::new();
        let registry = Arc::clone(&self.registry);
        let registry: Arc<dyn ToolRegistry> = registry;
        let _seat_registry = ctx
            .provide(Arc::new(ToolRegistrySlot { registry }))
            .expect("provide registry for delegation");
        let _seat_sessions = ctx
            .provide(Arc::new(SessionStoreSlot {
                store: Arc::clone(&self.sessions),
            }))
            .expect("provide session store for delegation");

        let runner = Arc::clone(&self.driver);
        let runner: Arc<dyn ChildTurnRunner> = runner;
        let orchestration = prax_orchestration::OrchestrationPlugin::new(runner);
        let orchestration_input = orchestration
            .prepare(())
            .expect("infallible orchestration prepare");
        orchestration
            .apply(ctx.clone(), &orchestration_input)
            .await
            .expect("orchestration mount");

        let control = prax_tool_subagent_control::ControlToolsPlugin;
        let control_input = control.prepare(()).expect("infallible control prepare");
        control
            .apply(ctx, &control_input)
            .await
            .expect("subagent control tools mount");
    }
}
