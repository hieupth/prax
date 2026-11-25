//! prax-skill — packaged instructions the model loads on demand.
//!
//! # What this crate is
//!
//! The skills plugin: it scans `.prax/skills/*/SKILL.md` (frontmatter
//! `name` + `description`, body = instructions, sibling files =
//! resources), lists the catalogue in the system prompt by **name and
//! description only** (token discipline — bodies never load wholesale),
//! and registers one `skill` tool. Calling the tool with a name returns
//! that skill's full instructions and resource list into the
//! conversation — exactly when the model asks for it.
//!
//! A skill is **instructions plus files, never code**: nothing executes
//! on load. Broken skills (bad frontmatter, empty body) are skipped
//! with a reported reason; one bad skill never hides the rest.
//!
//! # Reading order
//!
//! 1. [`discovery`] — `discover`, `Skill`, `prompt_section`
//! 2. this module — the `skill` tool + Cordis wiring
//!
//! # Quick tour
//!
//! ```no_run
//! use prax_skill::discovery::{discover, prompt_section};
//!
//! let root = std::path::Path::new(".");
//! let (skills, errors) = discover(root);
//! assert!(errors.is_empty(), "broken skills report, not crash: {errors:?}");
//! let section = prompt_section(&skills);
//! // The section is empty with no skills — a valid state.
//! println!("{section}");
//! ```
//!
//! # How to check this crate
//!
//! ```text
//! cargo test -p prax-skill
//! cargo clippy -p prax-skill --all-targets -- -D warnings
//! ```

pub mod discovery;

use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use cordis_core::{Context, Plugin};
use prax_contract::error::Error;
use prax_contract::llm::ContentBlock;
use prax_contract::tool::{NamespacedName, Provenance, Scheduling, ToolOutcome};
use prax_contract::tool::{ToolDefinition, ToolImpl, ToolRegistrySlot};

use crate::discovery::{Skill, SkillError};

/// Failure while publishing the service.
#[derive(Debug, thiserror::Error)]
#[error("skill plugin failed: {0}")]
pub struct SkillPluginError(pub String);

/// The live skill catalogue (rescanned per snapshot; a broken or new
/// skill only affects the NEXT step, never an in-flight one).
pub struct SkillCatalog {
    root: PathBuf,
    inner: RwLock<Inner>,
}

#[derive(Default)]
struct Inner {
    skills: std::collections::BTreeMap<String, Skill>,
    errors: Vec<SkillError>,
}

impl std::fmt::Debug for SkillCatalog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SkillCatalog")
            .field("root", &self.root)
            .finish_non_exhaustive()
    }
}

impl SkillCatalog {
    /// A catalogue over a workspace root.
    #[must_use]
    pub fn new(root: PathBuf) -> Self {
        let catalog = Self {
            root,
            inner: RwLock::new(Inner::default()),
        };
        catalog.rescan();
        catalog
    }

    /// Rescan the workspace; skipped skills are collected, never fatal.
    ///
    /// # Panics
    ///
    /// Panics if the catalogue lock is poisoned.
    pub fn rescan(&self) {
        let (skills, errors) = discovery::discover(&self.root);
        let mut inner = self.inner.write().expect("skill catalog lock poisoned");
        inner.skills = skills;
        inner.errors = errors;
    }

    /// Load one skill's full payload (instructions + resources). A
    /// resource listed in the catalogue but unreadable is reported in
    /// [`LoadedSkill::unavailable`] — never silently dropped.
    ///
    /// # Panics
    ///
    /// Panics if the catalogue lock is poisoned.
    #[must_use]
    pub fn load(&self, name: &str) -> Option<LoadedSkill> {
        let inner = self.inner.read().expect("skill catalog lock poisoned");
        let skill = inner.skills.get(name)?;
        let mut resources = BTreeMap::new();
        let mut unavailable = BTreeMap::new();
        let dir = self.root.join(".prax").join("skills").join(name);
        for resource in &skill.resources {
            match std::fs::read_to_string(dir.join(resource)) {
                Ok(text) => {
                    resources.insert(resource.clone(), text);
                }
                Err(error) => {
                    unavailable.insert(resource.clone(), format!("unreadable: {error}"));
                }
            }
        }
        Some(LoadedSkill {
            name: skill.name.clone(),
            description: skill.description.clone(),
            instructions: skill.instructions.clone(),
            resources,
            unavailable,
        })
    }

    /// The catalogue as a system-prompt section (names + descriptions).
    ///
    /// # Panics
    ///
    /// Panics if the catalogue lock is poisoned.
    #[must_use]
    pub fn prompt_section(&self) -> String {
        let inner = self.inner.read().expect("skill catalog lock poisoned");
        discovery::prompt_section(&inner.skills)
    }

    /// The catalogue summary the prompt seam carries: name + one-line
    /// description per skill, catalogue order. Reflects the LAST
    /// [`SkillCatalog::rescan`] — rescan first when the workspace may
    /// have changed, so a new skill reaches the next step.
    ///
    /// # Panics
    ///
    /// Panics if the catalogue lock is poisoned.
    #[must_use]
    pub fn summaries(&self) -> Vec<prax_contract::prompt::SkillSummary> {
        let inner = self.inner.read().expect("skill catalog lock poisoned");
        inner
            .skills
            .values()
            .map(|skill| prax_contract::prompt::SkillSummary {
                name: skill.name.clone(),
                description: skill.description.clone(),
            })
            .collect()
    }

    /// Skipped skills and why (operator diagnostics).
    ///
    /// # Panics
    ///
    /// Panics if the catalogue lock is poisoned.
    #[must_use]
    pub fn errors(&self) -> Vec<SkillError> {
        self.inner
            .read()
            .expect("skill catalog lock poisoned")
            .errors
            .clone()
    }
}

/// A fully loaded skill, as the `skill` tool returns it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedSkill {
    /// Invocation id.
    pub name: String,
    /// Frontmatter description.
    pub description: String,
    /// The instruction body.
    pub instructions: String,
    /// Resource files by relative name.
    pub resources: std::collections::BTreeMap<String, String>,
    /// Catalogued resources that could not be read, by relative name with
    /// the reason — reported to the model, never silently dropped.
    pub unavailable: std::collections::BTreeMap<String, String>,
}

use std::collections::BTreeMap;

/// The model-visible body for a loaded skill: instructions, then every
/// resource — readable ones in full, unreadable ones as a visible
/// unavailable marker. A missing resource must not look like success.
fn render_skill(skill: &LoadedSkill) -> String {
    use std::fmt::Write as _;
    let mut body = format!(
        "# skill: {} — {}\n\n{}",
        skill.name, skill.description, skill.instructions
    );
    for (file, text) in &skill.resources {
        let _ = write!(body, "\n\n--- resource: {file} ---\n{text}");
    }
    for (file, reason) in &skill.unavailable {
        let _ = write!(
            body,
            "\n\n--- resource: {file} — UNAVAILABLE ({reason}); the catalogue lists this file but it could not be read ---"
        );
    }
    body
}

/// The `skill` tool implementation.
struct SkillTool {
    catalog: Arc<SkillCatalog>,
}

impl ToolImpl for SkillTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition::new(
            NamespacedName {
                namespace: "skill".to_owned(),
                name: "skill".to_owned(),
            },
            "Load one skill's full instructions and resources by name",
            serde_json::json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string" },
                },
                "required": ["name"],
            }),
        )
        .with_scheduling(Scheduling::Parallel)
    }

    fn invoke(&self, arguments: serde_json::Value) -> ToolOutcome {
        let Some(name) = arguments.get("name").and_then(|value| value.as_str()) else {
            return invalid("the `skill` tool requires a `name` string");
        };
        match self.catalog.load(name) {
            Some(skill) => ToolOutcome::Succeeded {
                value: serde_json::json!({
                    "name": skill.name,
                    "resources": skill.resources.keys().collect::<Vec<_>>(),
                    "unavailable": skill.unavailable.keys().collect::<Vec<_>>(),
                }),
                content: vec![ContentBlock::Text {
                    text: render_skill(&skill),
                }],
                provenance: Provenance {
                    provider: "skill".to_owned(),
                    operation: None,
                    policy: None,
                },
            },
            None => invalid(&format!(
                "no skill named `{name}`; call with a name from the available-skills list"
            )),
        }
    }
}

fn invalid(reason: &str) -> ToolOutcome {
    ToolOutcome::Failed {
        error: Error::InvalidInput {
            detail: prax_contract::error::SafeString(reason.to_owned()),
        },
        content: vec![ContentBlock::Text {
            text: reason.to_owned(),
        }],
    }
}

/// Cordis plugin registering the `skill` tool over a workspace root.
/// Resolve after `tools`.
#[derive(Debug, Clone)]
pub struct SkillPlugin {
    root: PathBuf,
    catalog: Option<Arc<SkillCatalog>>,
}

/// Prepared input: the sealed catalogue.
pub struct SkillInput {
    catalog: Arc<SkillCatalog>,
}

impl std::fmt::Debug for SkillInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SkillInput").finish_non_exhaustive()
    }
}

impl SkillPlugin {
    /// Discover skills under `<root>/.prax/skills`.
    #[must_use]
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            catalog: None,
        }
    }

    /// Share an EXTERNALLY-CONSTRUCTED catalogue: the composition root
    /// keeps the same handle the plugin applies, so it can feed the
    /// driver a live summaries view (and rescan) while the plugin
    /// registers the tools. Without this the catalogue would be sealed
    /// inside the plugin and the model would never see skill names.
    #[must_use]
    pub fn with_catalog(root: impl Into<PathBuf>, catalog: Arc<SkillCatalog>) -> Self {
        Self {
            root: root.into(),
            catalog: Some(catalog),
        }
    }
}

impl Plugin for SkillPlugin {
    type Config = ();
    type Input = SkillInput;
    type PrepareError = std::convert::Infallible;
    type ApplyError = SkillPluginError;

    fn prepare(&self, (): ()) -> Result<SkillInput, std::convert::Infallible> {
        let catalog = self
            .catalog
            .clone()
            .unwrap_or_else(|| Arc::new(SkillCatalog::new(self.root.clone())));
        Ok(SkillInput { catalog })
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "Cordis `Plugin::apply` is async; registration is synchronous"
    )]
    async fn apply(&self, ctx: Context, input: &SkillInput) -> Result<(), Self::ApplyError> {
        let registry = ctx.try_service::<ToolRegistrySlot>().map_err(|error| {
            SkillPluginError(format!(
                "skills register into the tool registry; spawn `tools` first: {error}"
            ))
        })?;
        registry
            .registry
            .register(Arc::new(SkillTool {
                catalog: Arc::clone(&input.catalog),
            }))
            .map_err(|error| SkillPluginError(error.to_string()))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unavailable_resource_is_marked_not_silently_dropped() {
        let skill = LoadedSkill {
            name: "deploy".to_owned(),
            description: "Ship it".to_owned(),
            instructions: "1. tests".to_owned(),
            resources: BTreeMap::from([("runbook.md".to_owned(), "the runbook".to_owned())]),
            unavailable: BTreeMap::from([(
                "secret.env".to_owned(),
                "unreadable: No such file or directory (os error 2)".to_owned(),
            )]),
        };
        let body = render_skill(&skill);
        assert!(
            body.contains("--- resource: runbook.md ---\nthe runbook"),
            "readable resources load in full: {body}"
        );
        assert!(
            body.contains("secret.env — UNAVAILABLE (unreadable:"),
            "the catalogued-but-unreadable resource is visible to the model: {body}"
        );
    }
}
