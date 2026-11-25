//! prax-skill — packaged instructions the model loads on demand.
//!
//! # What this crate is
//!
//! The skills plugin: it scans the workspace `.prax/skills/*/SKILL.md`
//! **and** the user-level `$HOME/.prax/skills` (frontmatter `name` +
//! `description` + optional `allowed-tools`, body = instructions,
//! sibling files = resources; the workspace wins a name clash), lists
//! the catalogue in the system prompt by **name and description only**
//! (token discipline — bodies never load wholesale), and registers one
//! `skill` tool. Calling the tool with a name returns that skill's
//! instructions plus a **listing** of its resources (name + size); a
//! follow-up call passing `resources: [name...]` loads those file
//! bodies — each piece exactly when the model asks for it.
//!
//! A skill is **instructions plus files, never code**: nothing executes
//! on load. Broken skills (bad frontmatter, empty body) are skipped
//! with a reported reason; one bad skill never hides the rest.
//!
//! # Reading order
//!
//! 1. [`discovery`] — `discover`, `discover_layered`, `Skill`, `prompt_section`
//! 2. this module — the `skill` tool + Cordis wiring
//!
//! # Quick tour
//!
//! ```no_run
//! use prax_skill::discovery::{discover_layered, prompt_section};
//!
//! let root = std::path::Path::new(".");
//! let (skills, errors) = discover_layered(root, None);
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

use crate::discovery::{Skill, SkillError, allowed_tools_note};

/// Failure while publishing the service.
#[derive(Debug, thiserror::Error)]
#[error("skill plugin failed: {0}")]
pub struct SkillPluginError(pub String);

/// The live skill catalogue (rescanned per snapshot; a broken or new
/// skill only affects the NEXT step, never an in-flight one).
pub struct SkillCatalog {
    root: PathBuf,
    /// The user-level skills home (`$HOME/.prax/skills`); `None` or a
    /// missing directory is a valid silent layer.
    home: Option<PathBuf>,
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
            .field("home", &self.home)
            .finish_non_exhaustive()
    }
}

impl SkillCatalog {
    /// A catalogue over a workspace root plus the platform user home
    /// (user-level skills).
    #[must_use]
    pub fn new(root: PathBuf) -> Self {
        Self::with_roots(root, std::env::home_dir())
    }

    /// A catalogue with an EXPLICIT user-skills home — `None` scans the
    /// workspace layer only. Tests and composition roots that need
    /// hermetic or redirected user layers use this.
    #[must_use]
    pub fn with_roots(root: PathBuf, home: Option<PathBuf>) -> Self {
        let catalog = Self {
            root,
            home,
            inner: RwLock::new(Inner::default()),
        };
        catalog.rescan();
        catalog
    }

    /// Rescan both layers; skipped skills are collected, never fatal.
    ///
    /// # Panics
    ///
    /// Panics if the catalogue lock is poisoned.
    pub fn rescan(&self) {
        let (skills, errors) = discovery::discover_layered(&self.root, self.home.as_deref());
        let mut inner = self.inner.write().expect("skill catalog lock poisoned");
        inner.skills = skills;
        inner.errors = errors;
    }

    /// Load one skill's invocation payload: instructions plus a
    /// **listing** of its resources (name + size) — bodies load on the
    /// follow-up [`SkillCatalog::load_resources`] call. A resource
    /// catalogued but no longer readable lands in
    /// [`LoadedSkill::unavailable`] — never silently dropped.
    ///
    /// # Panics
    ///
    /// Panics if the catalogue lock is poisoned.
    #[must_use]
    pub fn load(&self, name: &str) -> Option<LoadedSkill> {
        let inner = self.inner.read().expect("skill catalog lock poisoned");
        let skill = inner.skills.get(name)?;
        let mut listing = Vec::new();
        let mut unavailable = BTreeMap::new();
        for resource in &skill.resources {
            match std::fs::metadata(skill.dir.join(resource)) {
                Ok(meta) => listing.push(ResourceListing {
                    name: resource.clone(),
                    size: meta.len(),
                }),
                Err(error) => {
                    unavailable.insert(resource.clone(), format!("unreadable: {error}"));
                }
            }
        }
        Some(LoadedSkill {
            name: skill.name.clone(),
            description: skill.description.clone(),
            allowed_tools: skill.allowed_tools.clone(),
            instructions: skill.instructions.clone(),
            listing,
            resources: BTreeMap::new(),
            unavailable,
        })
    }

    /// The follow-up load: bodies for the named resources only. A
    /// requested name the skill does not list, or a listed name that
    /// cannot be read, is reported in [`LoadedSkill::unavailable`] with
    /// the reason — never silently dropped.
    ///
    /// # Panics
    ///
    /// Panics if the catalogue lock is poisoned.
    #[must_use]
    pub fn load_resources(&self, name: &str, wanted: &[String]) -> Option<LoadedSkill> {
        let inner = self.inner.read().expect("skill catalog lock poisoned");
        let skill = inner.skills.get(name)?;
        let mut resources = BTreeMap::new();
        let mut unavailable = BTreeMap::new();
        for want in wanted {
            if !skill.resources.iter().any(|listed| listed == want) {
                unavailable.insert(
                    want.clone(),
                    format!(
                        "not listed by this skill; listed resources: [{}]",
                        skill.resources.join(", ")
                    ),
                );
                continue;
            }
            match std::fs::read_to_string(skill.dir.join(want)) {
                Ok(text) => {
                    resources.insert(want.clone(), text);
                }
                Err(error) => {
                    unavailable.insert(want.clone(), format!("unreadable: {error}"));
                }
            }
        }
        Some(LoadedSkill {
            name: skill.name.clone(),
            description: skill.description.clone(),
            allowed_tools: skill.allowed_tools.clone(),
            instructions: skill.instructions.clone(),
            listing: Vec::new(),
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
    /// description per skill, catalogue order. A skill with
    /// `allowed-tools` carries the constraint in its description so the
    /// model sees it before invoking. Reflects the LAST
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
                description: format!(
                    "{}{}",
                    skill.description,
                    allowed_tools_note(&skill.allowed_tools)
                ),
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

/// One catalogued resource in the invocation listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceListing {
    /// File name, relative to the skill directory.
    pub name: String,
    /// Size in bytes (from the file's metadata at listing time).
    pub size: u64,
}

/// A loaded skill, as the `skill` tool returns it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedSkill {
    /// Invocation id.
    pub name: String,
    /// Frontmatter description.
    pub description: String,
    /// Tools the skill may use while active (empty = unrestricted);
    /// surfaced to the model, enforced by the policy gate (deferred).
    pub allowed_tools: Vec<String>,
    /// The instruction body.
    pub instructions: String,
    /// Catalogued resources with sizes — filled by
    /// [`SkillCatalog::load`] (the invocation listing); empty on the
    /// follow-up path.
    pub listing: Vec<ResourceListing>,
    /// Resource bodies loaded by this call — filled by
    /// [`SkillCatalog::load_resources`]; empty on the listing path.
    pub resources: std::collections::BTreeMap<String, String>,
    /// Names that could not be delivered, with the reason — reported to
    /// the model, never silently dropped. On the listing path: catalogued
    /// but unreadable; on the follow-up path: requested but not listed,
    /// or listed but unreadable.
    pub unavailable: std::collections::BTreeMap<String, String>,
}

use std::collections::BTreeMap;

/// The model-visible body for an INVOCATION: instructions, then the
/// resource listing (name + size) and a visible marker for any
/// catalogued resource that can no longer be read. The listing tells
/// the model how to load contents on the follow-up call.
fn render_overview(skill: &LoadedSkill) -> String {
    use std::fmt::Write as _;
    let mut body = format!(
        "# skill: {} — {}\n\n{}",
        skill.name, skill.description, skill.instructions
    );
    if !skill.allowed_tools.is_empty() {
        let _ = write!(
            body,
            "\n\n{}",
            allowed_tools_note(&skill.allowed_tools).trim_start()
        );
    }
    if !skill.listing.is_empty() {
        let _ = write!(
            body,
            "\n\n## Resource files (load contents with a follow-up skill call passing resources: [\"name\"])"
        );
        for entry in &skill.listing {
            let _ = write!(body, "\n- {} ({} bytes)", entry.name, entry.size);
        }
    }
    for (file, reason) in &skill.unavailable {
        let _ = write!(
            body,
            "\n\n--- resource: {file} — UNAVAILABLE ({reason}); the catalogue lists this file but it could not be read ---"
        );
    }
    body
}

/// The model-visible body for the FOLLOW-UP load: instructions, then
/// every requested resource — readable ones in full, the rest as a
/// visible unavailable marker. A missing resource must not look like
/// success.
fn render_loaded(skill: &LoadedSkill) -> String {
    use std::fmt::Write as _;
    let mut body = format!(
        "# skill: {} — {}\n\n{}",
        skill.name, skill.description, skill.instructions
    );
    if !skill.allowed_tools.is_empty() {
        let _ = write!(
            body,
            "\n\n{}",
            allowed_tools_note(&skill.allowed_tools).trim_start()
        );
    }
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
            "Load one skill's instructions plus its resource listing by name; pass `resources` on a follow-up call to load file contents",
            serde_json::json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string" },
                    "resources": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Resource names to load in full; omit (or pass []) for the listing",
                    },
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
        let wanted = match arguments.get("resources") {
            None | Some(serde_json::Value::Null) => None,
            Some(serde_json::Value::Array(items)) => {
                let mut names = Vec::with_capacity(items.len());
                for item in items {
                    let Some(resource) = item.as_str() else {
                        return invalid("`resources` must be an array of resource-name strings");
                    };
                    names.push(resource.to_owned());
                }
                Some(names)
            }
            Some(_) => return invalid("`resources` must be an array of resource-name strings"),
        };
        let (loaded, listing_only) = match wanted {
            Some(ref wanted) if !wanted.is_empty() => {
                (self.catalog.load_resources(name, wanted), false)
            }
            _ => (self.catalog.load(name), true),
        };
        match loaded {
            Some(skill) => {
                let (value, text) = if listing_only {
                    (
                        serde_json::json!({
                            "name": skill.name,
                            "allowed_tools": skill.allowed_tools,
                            "resources": skill.listing.iter().map(|entry| serde_json::json!({
                                "name": entry.name,
                                "size": entry.size,
                            })).collect::<Vec<_>>(),
                            "unavailable": skill.unavailable.keys().collect::<Vec<_>>(),
                        }),
                        render_overview(&skill),
                    )
                } else {
                    (
                        serde_json::json!({
                            "name": skill.name,
                            "allowed_tools": skill.allowed_tools,
                            "loaded": skill.resources.keys().collect::<Vec<_>>(),
                            "unavailable": skill.unavailable.keys().collect::<Vec<_>>(),
                        }),
                        render_loaded(&skill),
                    )
                };
                ToolOutcome::Succeeded {
                    value,
                    content: vec![ContentBlock::Text { text }],
                    provenance: Provenance {
                        provider: "skill".to_owned(),
                        operation: None,
                        policy: None,
                    },
                }
            }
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
    /// Discover skills under `<root>/.prax/skills` and the platform
    /// user home.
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
    fn a_follow_up_load_marks_unavailable_resources_not_silently_dropped() {
        let skill = LoadedSkill {
            name: "deploy".to_owned(),
            description: "Ship it".to_owned(),
            allowed_tools: vec!["bash".to_owned()],
            instructions: "1. tests".to_owned(),
            listing: Vec::new(),
            resources: BTreeMap::from([("runbook.md".to_owned(), "the runbook".to_owned())]),
            unavailable: BTreeMap::from([(
                "secret.env".to_owned(),
                "unreadable: No such file or directory (os error 2)".to_owned(),
            )]),
        };
        let body = render_loaded(&skill);
        assert!(
            body.contains("--- resource: runbook.md ---\nthe runbook"),
            "readable resources load in full: {body}"
        );
        assert!(
            body.contains("secret.env — UNAVAILABLE (unreadable:"),
            "the catalogued-but-unreadable resource is visible to the model: {body}"
        );
        assert!(
            body.contains("allowed-tools: bash"),
            "the constraint rides the loaded body: {body}"
        );
    }

    #[test]
    fn the_invocation_lists_resources_with_sizes_and_a_follow_up_hint() {
        let skill = LoadedSkill {
            name: "deploy".to_owned(),
            description: "Ship it".to_owned(),
            allowed_tools: Vec::new(),
            instructions: "1. tests".to_owned(),
            listing: vec![ResourceListing {
                name: "runbook.md".to_owned(),
                size: 123,
            }],
            resources: BTreeMap::new(),
            unavailable: BTreeMap::from([(
                "gone.md".to_owned(),
                "unreadable: No such file or directory (os error 2)".to_owned(),
            )]),
        };
        let body = render_overview(&skill);
        assert!(
            !body.contains("the runbook"),
            "the listing carries no bodies: {body}"
        );
        assert!(
            body.contains("- runbook.md (123 bytes)"),
            "each listed resource shows name + size: {body}"
        );
        assert!(
            body.contains("passing resources: [\"name\"]"),
            "the listing says how to load contents: {body}"
        );
        assert!(
            body.contains("gone.md — UNAVAILABLE (unreadable:"),
            "a catalogued-but-unreadable file is marked, not silently dropped: {body}"
        );
    }
}
