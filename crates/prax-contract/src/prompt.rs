//! The system-prompt seam: pure per-step prompt assembly, rendezvoused
//! by name (`prax/system-prompt`).
//!
//! The agent loop consumes THIS module's trait — never the concrete
//! assembler of one particular plugin — so a different prompt engine can
//! drop in without touching the loop (the same discipline the model and
//! terminal seams already follow). The request and result types live
//! here because they cross the seam; assembly itself stays a pure
//! function of request + frozen snapshot, so a step's prompt remains
//! reproducible from its log.

use std::sync::Arc;

use crate::auth::{PrincipalId, WorkspaceId};
use crate::session::AgentId;
use crate::tool::ToolSnapshot;

/// One skill in the catalogue, as the system prompt shows it: the
/// invocation name and its one-line description (bodies never ride the
/// seam — they load through the `skill` tool on demand).
#[derive(Debug, Clone, PartialEq)]
pub struct SkillSummary {
    /// The invocation name (the `skill` tool's `name` argument).
    pub name: String,
    /// The one-line frontmatter description.
    pub description: String,
}

/// Who and what one step is for.
#[derive(Debug, Clone, PartialEq)]
pub struct PromptRequest {
    /// The authenticated caller.
    pub principal: PrincipalId,
    /// The workspace the agent works in.
    pub workspace: WorkspaceId,
    /// The agent identity.
    pub agent: AgentId,
    /// Operator/model-visible extra instructions, appended verbatim in
    /// order.
    pub extra_instructions: Vec<String>,
    /// The skill catalogue the model may invoke through the `skill`
    /// tool, in catalogue order; empty when the workspace has no
    /// skills, and then no section renders. Injection order at this
    /// seam is part of the contract: the assembled system prompt
    /// first, then `extra_instructions` (the workspace instructions
    /// block rides there), then this catalogue.
    pub available_skills: Vec<SkillSummary>,
}

/// An assembled system prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prompt {
    /// The full prompt text, in stable section order.
    pub text: String,
    /// A digest of every input (identity, workspace, snapshot
    /// generation, tool names, extras). Same digest ⇒ byte-identical
    /// prompt.
    pub digest: u64,
}

/// The per-step prompt seam: assemble the system prompt for one step
/// from the request and the step's frozen tool snapshot. Implementers
/// must stay PURE — identical inputs give an identical prompt and
/// digest — because the digest is what makes a logged step reproducible.
pub trait SystemPrompt: Send + Sync {
    /// Assemble the prompt for one step. Pure: identical inputs give an
    /// identical prompt and digest; tool schemas enter by name and
    /// one-line description only (full schemas ride the model request).
    fn assemble(&self, request: &PromptRequest, snapshot: &ToolSnapshot) -> Prompt;
}

/// The publishable wrapper for a [`SystemPrompt`] under the
/// `prax/system-prompt` slot (a trait object cannot carry the cordis
/// `Service::NAME`; this newtype does). Named `Slot` because the
/// concrete plugin type already owns the `…Service` name.
pub struct SystemPromptSlot {
    /// The prompt assembler implementation.
    pub prompt: Arc<dyn SystemPrompt>,
}

impl std::fmt::Debug for SystemPromptSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SystemPromptSlot").finish_non_exhaustive()
    }
}

impl cordis_core::Service for SystemPromptSlot {
    const NAME: &'static str = <crate::service::SystemPrompt as cordis_core::Service>::NAME;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::ToolSchema;
    use crate::tool::Generation;

    /// A fake assembler: proves ANY type satisfying the trait wraps
    /// into the publication slot, and that the slot carries the
    /// catalogue's rendezvous name — a consumer can resolve this slot
    /// without naming any concrete plugin crate.
    struct FakeAssembler;

    impl SystemPrompt for FakeAssembler {
        fn assemble(&self, request: &PromptRequest, _snapshot: &ToolSnapshot) -> Prompt {
            Prompt {
                text: format!("fake prompt for {}", request.agent.0),
                digest: 7,
            }
        }
    }

    #[test]
    fn a_fake_impl_satisfies_the_seam_and_wraps_into_the_slot() {
        let slot = SystemPromptSlot {
            prompt: Arc::new(FakeAssembler),
        };
        let request = PromptRequest {
            principal: PrincipalId("p".to_owned()),
            workspace: WorkspaceId("w".to_owned()),
            agent: AgentId(uuid::Uuid::new_v4()),
            extra_instructions: Vec::new(),
            available_skills: Vec::new(),
        };
        let snapshot = ToolSnapshot {
            generation: Generation(0),
            version: 1,
            schemas: Vec::<ToolSchema>::new(),
        };
        let prompt = slot.prompt.assemble(&request, &snapshot);
        assert_eq!(prompt.digest, 7, "the fake answered through the seam");
        assert_eq!(
            <SystemPromptSlot as cordis_core::Service>::NAME,
            <crate::service::SystemPrompt as cordis_core::Service>::NAME,
            "the slot publishes under the catalogue's rendezvous name"
        );
    }
}
