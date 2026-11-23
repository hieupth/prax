//! Workspace file tools: read, write, edit — confined to a root.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use prax_contract::error::Error;
use prax_contract::llm::ContentBlock;
use prax_contract::tool::{NamespacedName, Provenance, Scheduling, ToolOutcome};
use prax_contract::tool::{ToolDefinition, ToolImpl};

use crate::invalid;

/// Failure specific to file tools.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum FileError {
    /// The path escapes the workspace root (lexical check; the
    /// kernel-boundary hardening lands with real confinement).
    #[error("path escapes the workspace root")]
    Escape,
}

/// One confined workspace: every tool path resolves against `root` and
/// must stay inside it.
#[derive(Debug, Clone)]
pub struct WorkspaceRoot {
    root: PathBuf,
}

impl WorkspaceRoot {
    /// Confine to `root` (created if missing when first written).
    ///
    /// ATTACKS (hunt 2026-11-18): the root is normalized like every
    /// candidate (a raw `./ws` or `.` root made `starts_with` vacuous
    /// or wrong), and an empty root is refused outright (it disabled
    /// confinement entirely — every path passed `starts_with("")`).
    #[must_use]
    pub fn new(root: impl Into<PathBuf>) -> Self {
        let raw = root.into();
        let normalized = normalize(&raw);
        if normalized.as_os_str().is_empty() {
            // `.` normalizes to empty: resolve to the absolute cwd so
            // confinement still has a real boundary.
            let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
            return Self { root: cwd };
        }
        Self { root: normalized }
    }

    /// The confined root itself.
    #[must_use]
    pub fn as_path(&self) -> &Path {
        &self.root
    }

    pub(crate) fn resolve(&self, relative: &str) -> Result<PathBuf, FileError> {
        let candidate = self.root.join(relative);
        let normalized = normalize(&candidate);
        if !normalized.starts_with(&self.root) {
            return Err(FileError::Escape);
        }
        Ok(normalized)
    }
}

/// Lexical normalization without touching the filesystem: resolves `.`
/// and `..` components only.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

/// The `builtin/read` tool.
#[derive(Debug)]
pub struct ReadTool {
    root: WorkspaceRoot,
}

impl ReadTool {
    /// Confine to `root`.
    #[must_use]
    pub fn new(root: WorkspaceRoot) -> Self {
        Self { root }
    }
}

/// The `builtin/write` tool (atomic tmp+rename).
#[derive(Debug)]
pub struct WriteTool {
    root: WorkspaceRoot,
}

impl WriteTool {
    /// Confine to `root`.
    #[must_use]
    pub fn new(root: WorkspaceRoot) -> Self {
        Self { root }
    }
}

/// The `builtin/edit` tool (unique old→new replacement, Rust linted).
#[derive(Debug)]
pub struct EditTool {
    root: WorkspaceRoot,
}

impl EditTool {
    /// Confine to `root`.
    #[must_use]
    pub fn new(root: WorkspaceRoot) -> Self {
        Self { root }
    }
}

/// Reads are bounded so one huge file cannot drown the model context.
const READ_LIMIT_BYTES: u64 = 512 * 1024;

/// One `write` call's content cap (1 MiB): a single fat argument must
/// not balloon the workspace or the tmp partition; the model splits
/// large artifacts across calls instead.
const MAX_WRITE_BYTES: usize = 1024 * 1024;

impl ToolImpl for ReadTool {
    fn definition(&self) -> ToolDefinition {
        file_definition("read", "Read one text file from the workspace", &["path"])
    }

    fn invoke(&self, arguments: serde_json::Value) -> ToolOutcome {
        let Some(path) = arguments.get("path").and_then(|value| value.as_str()) else {
            return invalid("read requires a `path` string");
        };
        let Ok(resolved) = self.root.resolve(path) else {
            return escape();
        };
        if resolved.is_symlink() {
            return escape();
        }
        let size = match std::fs::symlink_metadata(&resolved) {
            Ok(metadata) => metadata.len(),
            Err(error) => return io_failed(&resolved, &error.to_string()),
        };
        if size > READ_LIMIT_BYTES {
            return too_large(size);
        }
        match std::fs::read_to_string(&resolved) {
            Ok(text) => ToolOutcome::Succeeded {
                value: serde_json::json!({ "bytes": text.len() }),
                content: vec![ContentBlock::Text { text }],
                provenance: file_provenance("read"),
            },
            Err(error) => io_failed(&resolved, &error.to_string()),
        }
    }
}

impl ToolImpl for WriteTool {
    fn definition(&self) -> ToolDefinition {
        file_definition(
            "write",
            "Write one text file (atomic replace)",
            &["path", "content"],
        )
    }

    fn invoke(&self, arguments: serde_json::Value) -> ToolOutcome {
        let (Some(path), Some(content)) = (
            arguments.get("path").and_then(|value| value.as_str()),
            arguments.get("content").and_then(|value| value.as_str()),
        ) else {
            return invalid("write requires `path` and `content` strings");
        };
        // RED-TEAM: the content used to be unbounded — one call could
        // balloon the workspace (or the tmp partition) with a single
        // fat argument. Mirrors the read bound: refuse with the cap
        // named, so the model can split the write.
        if content.len() > MAX_WRITE_BYTES {
            return invalid(&format!(
                "write: `content` is {} bytes, over the {} byte cap — \
                 split the write into chunks",
                content.len(),
                MAX_WRITE_BYTES
            ));
        }
        let Ok(resolved) = self.root.resolve(path) else {
            return escape();
        };
        if let Some(parent) = resolved.parent()
            && let Err(error) = std::fs::create_dir_all(parent)
        {
            return io_failed(&resolved, &error.to_string());
        }
        // ATTACKS (hunt): (a) a deterministic `.prax-tmp` name let two
        // Parallel writes collide; the tmp is now unique per call.
        // (b) every fs call follows symlinks — refuse when the TARGET
        // itself is a symlink (component-level hardening; the full
        // no-follow walk lands with sandbox confinement).
        if resolved.is_symlink() {
            return escape();
        }
        let tmp = unique_tmp(&resolved);
        if let Err(error) = std::fs::write(&tmp, content) {
            return io_failed(&resolved, &error.to_string());
        }
        match std::fs::rename(&tmp, &resolved) {
            Ok(()) => ToolOutcome::Succeeded {
                value: serde_json::json!({ "bytes": content.len() }),
                content: vec![ContentBlock::Text {
                    text: format!("wrote {path} ({} bytes)", content.len()),
                }],
                provenance: file_provenance("write"),
            },
            Err(error) => {
                let _ = std::fs::remove_file(&tmp);
                io_failed(&resolved, &error.to_string())
            }
        }
    }
}

impl ToolImpl for EditTool {
    fn definition(&self) -> ToolDefinition {
        file_definition(
            "edit",
            "Replace one unique text span in a file (refuses ambiguous matches; \
             lints Rust after the edit)",
            &["path", "old", "new"],
        )
    }

    fn invoke(&self, arguments: serde_json::Value) -> ToolOutcome {
        let (Some(path), Some(old), Some(new)) = (
            arguments.get("path").and_then(|value| value.as_str()),
            arguments.get("old").and_then(|value| value.as_str()),
            arguments.get("new").and_then(|value| value.as_str()),
        ) else {
            return invalid("edit requires `path`, `old`, and `new` strings");
        };
        if old == new {
            return invalid("`old` and `new` are identical; nothing to do");
        }
        let Ok(resolved) = self.root.resolve(path) else {
            return escape();
        };
        let text = match std::fs::read_to_string(&resolved) {
            Ok(text) => text,
            Err(error) => return io_failed(&resolved, &error.to_string()),
        };
        let matches: Vec<usize> = text
            .match_indices(old)
            .map(|(position, _)| position)
            .collect();
        match matches.len() {
            0 => invalid(&format!(
                "`old` not found in {path}; the file was not changed"
            )),
            1 => {
                let mut updated = String::with_capacity(text.len());
                let at = matches[0];
                updated.push_str(&text[..at]);
                updated.push_str(new);
                updated.push_str(&text[at + old.len()..]);
                if resolved.is_symlink() {
                    return escape();
                }
                let tmp = unique_tmp(&resolved);
                if let Err(error) = std::fs::write(&tmp, &updated) {
                    return io_failed(&resolved, &error.to_string());
                }
                if let Err(error) = std::fs::rename(&tmp, &resolved) {
                    let _ = std::fs::remove_file(&tmp);
                    return io_failed(&resolved, &error.to_string());
                }
                // Feedback-agentic (SWE-agent): an edit that breaks the
                // syntax is reported with its location immediately, so
                // the model fixes it in the next call instead of three
                // tool calls later.
                let note = lint_note(&resolved, &updated);
                let text = match note {
                    Some(note) => format!("edited {path}: one span replaced\n{note}"),
                    None => format!("edited {path}: one span replaced"),
                };
                ToolOutcome::Succeeded {
                    value: serde_json::json!({ "replaced": 1 }),
                    content: vec![ContentBlock::Text { text }],
                    provenance: file_provenance("edit"),
                }
            }
            many => invalid(&format!(
                "`old` matches {many} places in {path}; refuse to guess — \
                 include more surrounding context",
            )),
        }
    }
}

/// Parse-check a Rust file; `None` when it parses (or is not Rust).
fn lint_note(path: &Path, updated: &str) -> Option<String> {
    if path.extension().and_then(|ext| ext.to_str()) != Some("rs") {
        return None;
    }
    match syn::parse_file(updated) {
        Ok(_) => None,
        Err(error) => {
            let start = error.span().start();
            Some(format!(
                "note: the file no longer parses after this edit — \
                 line {}, column {}: {error}; fix the syntax before building",
                start.line, start.column
            ))
        }
    }
}

fn file_definition(name: &str, description: &str, required: &[&str]) -> ToolDefinition {
    let mut properties = serde_json::Map::new();
    properties.insert("path".to_owned(), serde_json::json!({ "type": "string" }));
    if name == "write" {
        properties.insert(
            "content".to_owned(),
            serde_json::json!({ "type": "string" }),
        );
    }
    if name == "edit" {
        properties.insert("old".to_owned(), serde_json::json!({ "type": "string" }));
        properties.insert("new".to_owned(), serde_json::json!({ "type": "string" }));
    }
    let required: Vec<&str> = required.to_vec();
    ToolDefinition::new(
        NamespacedName {
            namespace: "builtin".to_owned(),
            name: name.to_owned(),
        },
        description,
        serde_json::json!({
            "type": "object",
            "properties": properties,
            "required": required,
        }),
    )
    .with_scheduling(Scheduling::Parallel)
}

fn file_provenance(action: &str) -> Provenance {
    Provenance {
        provider: format!("builtin/{action}"),
        operation: None,
        policy: None,
    }
}

/// A collision-free tmp path beside `target` (hunt: the deterministic
/// `.prax-tmp` name let two Parallel writes rename each other's file).
fn unique_tmp(target: &Path) -> PathBuf {
    let mut name = target.to_path_buf().into_os_string();
    name.push(format!(".prax-tmp-{}", uuid::Uuid::new_v4().simple()));
    PathBuf::from(name)
}

fn escape() -> ToolOutcome {
    ToolOutcome::Failed {
        error: Error::SecurityDenied {
            policy: prax_contract::error::PolicyRef(FileError::Escape.to_string()),
        },
        content: vec![ContentBlock::Text {
            text: FileError::Escape.to_string(),
        }],
    }
}

fn too_large(size: u64) -> ToolOutcome {
    invalid(&format!(
        "file is {size} bytes; the read limit is {READ_LIMIT_BYTES}"
    ))
}

fn io_failed(path: &Path, reason: &str) -> ToolOutcome {
    invalid(&format!("{}: {reason}", path.display()))
}

/// Register read/write/edit into a registry under one workspace root.
/// The registry is the CONTRACT seam (`prax_contract::tool::ToolRegistry`):
/// the built-ins register into whatever implementation the host mounted.
///
/// # Errors
///
/// The registry's conflict error when a name is taken.
pub fn register_all(
    registry: &dyn prax_contract::tool::ToolRegistry,
    root: WorkspaceRoot,
) -> Result<(), Error> {
    registry.register(Arc::new(ReadTool { root: root.clone() }))?;
    registry.register(Arc::new(WriteTool { root: root.clone() }))?;
    registry.register(Arc::new(EditTool { root }))?;
    Ok(())
}
