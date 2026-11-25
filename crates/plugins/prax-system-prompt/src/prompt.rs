//! Prompt assembly: ordered sections, stable digest, frozen snapshots in.

use std::fmt::Write as _;
use std::hash::{DefaultHasher, Hash, Hasher};

use prax_contract::tool::ToolSnapshot;

/// The prompt REQUEST and RESULT live in the CONTRACT layer
/// (`prax_contract::prompt`) — they cross the loop's seam. Re-exported
/// here so every existing import path keeps working.
pub use prax_contract::prompt::{Prompt, PromptRequest};

/// The system-prompt service (`prax/system-prompt`). Pure: it holds
/// only the assistant name.
pub struct SystemPromptService {
    assistant_name: String,
}

impl std::fmt::Debug for SystemPromptService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SystemPromptService")
            .field("assistant_name", &self.assistant_name)
            .finish()
    }
}

impl cordis_core::Service for SystemPromptService {
    const NAME: &'static str = <prax_contract::service::SystemPrompt as cordis_core::Service>::NAME;
}

/// The concrete assembler AS the contract seam: the loop assembles
/// prompts through `prax_contract::prompt::SystemPrompt`, so it never
/// names this type (the plugin publishes the `SystemPromptSlot` wrapper
/// instead).
impl prax_contract::prompt::SystemPrompt for SystemPromptService {
    fn assemble(&self, request: &PromptRequest, snapshot: &ToolSnapshot) -> Prompt {
        SystemPromptService::assemble(self, request, snapshot)
    }
}

impl SystemPromptService {
    /// An assembler introducing itself as `assistant_name`.
    #[must_use]
    pub fn new(assistant_name: String) -> Self {
        Self { assistant_name }
    }

    /// Assemble the prompt for one step. Pure: identical inputs give an
    /// identical prompt and digest; tool schemas enter by name and
    /// one-line description only (full schemas ride the model request).
    #[must_use]
    pub fn assemble(&self, request: &PromptRequest, snapshot: &ToolSnapshot) -> Prompt {
        // The template lives in `prompt.md` beside this file — edit the
        // WORDING there; this function only substitutes placeholders and
        // keeps the digest deterministic (identical inputs, identical
        // prompt).
        let mut tools_section = String::new();
        if snapshot.schemas.is_empty() {
            tools_section.push_str("No tools are available in this step.");
        } else {
            for schema in &snapshot.schemas {
                let _ = writeln!(
                    tools_section,
                    "- `{}` — {}",
                    schema.name, schema.description
                );
            }
            tools_section.push_str(
                "\nTool arguments are JSON; call a tool only with complete, valid arguments.\nTool discipline: a result reporting success IS success — many commands\n(printf, mkdir, mv) correctly produce empty output. Never repeat a call\nthat already returned success; verify with a read only when the task\nrequires it. When the user lists steps, perform EVERY step — never end\nyour turn with steps left undone — then answer the user.",
            );
        }
        let mut extra_instructions = String::new();
        if !request.extra_instructions.is_empty() {
            extra_instructions.push_str("\n# Instructions\n");
            for instruction in &request.extra_instructions {
                let _ = writeln!(extra_instructions, "- {instruction}");
            }
        }
        // The skill catalogue: names + descriptions only, rendered ONLY
        // when skills exist. It is the LAST prompt section — the seam's
        // documented injection order (system prompt → workspace
        // instructions → skill catalogue) ends here.
        let mut skills_section = String::new();
        if !request.available_skills.is_empty() {
            skills_section.push_str("\n# Available skills\n");
            for skill in &request.available_skills {
                let _ = writeln!(
                    skills_section,
                    "- `{}` — {} (invoke via the skill tool)",
                    skill.name, skill.description
                );
            }
        }
        let text = include_str!("prompt.md")
            .replace("{{assistant_name}}", &self.assistant_name)
            .replace("{{principal}}", &request.principal.0)
            .replace("{{workspace}}", &request.workspace.0)
            .replace("{{agent}}", &request.agent.0.to_string())
            .replace("{{tools_section}}", &tools_section)
            .replace("{{extra_instructions}}", &extra_instructions)
            .replace("{{skills_section}}", &skills_section);

        let mut hasher = DefaultHasher::new();
        self.assistant_name.hash(&mut hasher);
        request.principal.0.hash(&mut hasher);
        request.workspace.0.hash(&mut hasher);
        request.agent.0.hash(&mut hasher);
        snapshot.generation.0.hash(&mut hasher);
        for schema in &snapshot.schemas {
            schema.name.to_string().hash(&mut hasher);
            schema.description.hash(&mut hasher);
        }
        request.extra_instructions.hash(&mut hasher);
        for skill in &request.available_skills {
            skill.name.hash(&mut hasher);
            skill.description.hash(&mut hasher);
        }
        Prompt {
            text,
            digest: hasher.finish(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use prax_contract::auth::{PrincipalId, WorkspaceId};
    use prax_contract::llm::ToolSchema;
    use prax_contract::session::AgentId;
    use prax_contract::tool::Generation;
    use prax_contract::tool::NamespacedName;

    use prax_contract::prompt::SkillSummary;

    fn request() -> PromptRequest {
        PromptRequest {
            principal: PrincipalId("alice".to_owned()),
            workspace: WorkspaceId("repo".to_owned()),
            agent: AgentId(uuid::Uuid::new_v4()),
            extra_instructions: vec!["Be terse.".to_owned()],
            available_skills: Vec::new(),
        }
    }

    fn snapshot(generation: u64, names: &[(&str, &str)]) -> ToolSnapshot {
        ToolSnapshot {
            generation: Generation(generation),
            version: 1,
            schemas: names
                .iter()
                .map(|(name, description)| ToolSchema {
                    name: NamespacedName {
                        namespace: "t".to_owned(),
                        name: (*name).to_owned(),
                    },
                    description: (*description).to_owned(),
                    parameters: serde_json::json!({}),
                })
                .collect(),
        }
    }

    #[test]
    fn assembly_is_pure_and_digest_stable() {
        let service = SystemPromptService::new("Prax".to_owned());
        let request = request();
        let snapshot = snapshot(1, &[("bash", "Run a shell command")]);
        let first = service.assemble(&request, &snapshot);
        let second = service.assemble(&request, &snapshot);
        assert_eq!(first, second);
        assert_eq!(first.digest, second.digest);
    }

    #[test]
    fn changed_inputs_change_the_digest() {
        let service = SystemPromptService::new("Prax".to_owned());
        let base = request();
        let before = service.assemble(&base, &snapshot(1, &[("bash", "Run")]));
        let after = service.assemble(&base, &snapshot(2, &[("bash", "Run")]));
        assert_ne!(before.digest, after.digest, "snapshot generation matters");
        let mut chatty = request();
        chatty.extra_instructions.push("Explain more.".to_owned());
        let chatty_prompt = service.assemble(&chatty, &snapshot(1, &[("bash", "Run")]));
        assert_ne!(before.digest, chatty_prompt.digest, "extras matter");
    }

    #[test]
    fn tools_appear_by_name_and_description_only() {
        let service = SystemPromptService::new("Prax".to_owned());
        let request = request();
        let prompt = service.assemble(&request, &snapshot(1, &[("bash", "Run a shell command")]));
        assert!(prompt.text.contains("`t/bash` — Run a shell command"));
        assert!(
            !prompt.text.contains("\"parameters\""),
            "full schemas do not bloat the prose"
        );
    }

    #[test]
    fn available_skills_render_as_the_catalogue_block() {
        let service = SystemPromptService::new("Prax".to_owned());
        let mut request = request();
        request.available_skills = vec![
            SkillSummary {
                name: "alpha".to_owned(),
                description: "First skill".to_owned(),
            },
            SkillSummary {
                name: "beta".to_owned(),
                description: "Second skill".to_owned(),
            },
        ];
        let prompt = service.assemble(&request, &snapshot(1, &[("bash", "Run")]));
        assert!(
            prompt.text.contains("# Available skills"),
            "the block renders: {}",
            prompt.text
        );
        assert!(
            prompt
                .text
                .contains("`alpha` — First skill (invoke via the skill tool)"),
            "name and description render with the invoke hint: {}",
            prompt.text
        );
        assert!(
            prompt
                .text
                .contains("`beta` — Second skill (invoke via the skill tool)"),
            "every skill renders: {}",
            prompt.text
        );
        let alpha = prompt.text.find("`alpha`").expect("alpha present");
        let beta = prompt.text.find("`beta`").expect("beta present");
        assert!(alpha < beta, "catalogue order is preserved");
        assert!(
            !prompt.text.contains("BODY"),
            "bodies never ride the prompt"
        );
    }

    #[test]
    fn no_skills_render_no_block() {
        let service = SystemPromptService::new("Prax".to_owned());
        let prompt = service.assemble(&request(), &snapshot(1, &[("bash", "Run")]));
        assert!(
            !prompt.text.contains("Available skills"),
            "no catalogue, no block: {}",
            prompt.text
        );
    }

    #[test]
    fn available_skills_enter_the_digest() {
        let service = SystemPromptService::new("Prax".to_owned());
        let base = request();
        let mut skilled = request();
        skilled.available_skills = vec![SkillSummary {
            name: "alpha".to_owned(),
            description: "First skill".to_owned(),
        }];
        let plain = service.assemble(&base, &snapshot(1, &[("bash", "Run")]));
        let with_skills = service.assemble(&skilled, &snapshot(1, &[("bash", "Run")]));
        assert_ne!(
            plain.digest, with_skills.digest,
            "the catalogue is part of the prompt, so of the digest"
        );
    }
}
