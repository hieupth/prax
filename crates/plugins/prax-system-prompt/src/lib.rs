//! prax-system-prompt — pure, reproducible system-prompt assembly.
//!
//! # What this crate is
//!
//! The prompt plugin: it turns who is asking plus the frozen tool
//! snapshot into the ordered text sections of a system prompt. It is a
//! **pure function** — same inputs, byte-identical output, one digest —
//! so a step's prompt is reproducible from its log, and a changed digest
//! means something real changed.
//!
//! Token discipline: tool *names and one-line descriptions* appear in the
//! prompt; full JSON schemas travel in the model request (the provider
//! sends them as `tools`), never duplicated into prose.
//!
//! # Reading order
//!
//! 1. [`prompt`] — `PromptRequest`, `PromptSections`,
//!    `SystemPromptService::assemble`
//! 2. this module — the Cordis wiring
//!
//! # Quick tour
//!
//! ```
//! use prax_contract::auth::{PrincipalId, WorkspaceId};
//! use prax_contract::session::AgentId;
//! use prax_contract::tool::{NamespacedName, ToolSnapshot};
//! use prax_system_prompt::prompt::{PromptRequest, SystemPromptService};
//!
//! let service = SystemPromptService::new("Prax".to_owned());
//! let request = PromptRequest {
//!     principal: PrincipalId("alice".to_owned()),
//!     workspace: WorkspaceId("repo".to_owned()),
//!     agent: AgentId(uuid::Uuid::new_v4()),
//!     extra_instructions: vec!["Be terse.".to_owned()],
//!     available_skills: Vec::new(),
//! };
//! let snapshot = ToolSnapshot {
//!     generation: prax_contract::tool::Generation(1),
//!     version: 1,
//!     schemas: vec![prax_contract::llm::ToolSchema {
//!         name: NamespacedName { namespace: "tool-shell".to_owned(), name: "bash".to_owned() },
//!         description: "Run a shell command".to_owned(),
//!         parameters: serde_json::json!({ "type": "object" }),
//!     }],
//! };
//!
//! let prompt = service.assemble(&request, &snapshot);
//! let again = service.assemble(&request, &snapshot);
//! assert_eq!(prompt.digest, again.digest, "assembly is pure");
//! assert!(prompt.text.contains("tool-shell/bash"));
//! ```
//!
//! # How to check this crate
//!
//! ```text
//! cargo test -p prax-system-prompt
//! cargo clippy -p prax-system-prompt --all-targets -- -D warnings
//! ```

pub mod prompt;

use cordis_core::{Context, Plugin};
use prax_contract::service::SystemPrompt as SystemPromptName;

use crate::prompt::SystemPromptService;

/// Failure while publishing the service.
#[derive(Debug, thiserror::Error)]
#[error("system-prompt plugin failed: {0}")]
pub struct SystemPromptPluginError(pub String);

/// Cordis plugin publishing the prompt assembler.
#[derive(Debug, Clone)]
pub struct SystemPromptPlugin {
    assistant_name: String,
}

/// Prepared input: the sealed service.
#[derive(Debug)]
pub struct SystemPromptInput {
    service: std::sync::Arc<SystemPromptService>,
}

impl SystemPromptPlugin {
    /// Publish an assembler that introduces itself as `assistant_name`.
    #[must_use]
    pub fn new(assistant_name: impl Into<String>) -> Self {
        Self {
            assistant_name: assistant_name.into(),
        }
    }
}

impl Default for SystemPromptPlugin {
    fn default() -> Self {
        Self::new("Prax")
    }
}

impl Plugin for SystemPromptPlugin {
    type Config = ();
    type Input = SystemPromptInput;
    type PrepareError = std::convert::Infallible;
    type ApplyError = SystemPromptPluginError;

    fn prepare(&self, (): ()) -> Result<SystemPromptInput, std::convert::Infallible> {
        Ok(SystemPromptInput {
            service: std::sync::Arc::new(SystemPromptService::new(self.assistant_name.clone())),
        })
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "Cordis `Plugin::apply` is async; publication is synchronous"
    )]
    async fn apply(&self, ctx: Context, input: &SystemPromptInput) -> Result<(), Self::ApplyError> {
        // The CONTRACT slot goes into the rendezvous (`prax/system-prompt`):
        // the loop resolves `prax_contract::prompt::SystemPromptSlot` and
        // sees only the trait — never this crate's concrete assembler.
        // Move-and-coerce: `Arc::clone` would infer T before the unsizing
        // coercion and fail to typecheck.
        let prompt = std::sync::Arc::clone(&input.service);
        let prompt: std::sync::Arc<dyn prax_contract::prompt::SystemPrompt> = prompt;
        // MIGRATION(S8): the agent-loop plugin's apply is this seat's
        // only reader; S8 constructs the assembler in the composition
        // root and deletes the seat.
        let _publication = ctx
            .provide(std::sync::Arc::new(
                prax_contract::prompt::SystemPromptSlot { prompt },
            ))
            .map_err(|error| SystemPromptPluginError(error.to_string()))?;
        let _ = <SystemPromptName as cordis_core::Service>::NAME;
        Ok(())
    }
}
