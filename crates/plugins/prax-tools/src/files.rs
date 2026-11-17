//! Workspace file tools: read, write, edit — confined to a root.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::registry::{ToolDefinition, ToolImpl};
use prax_contract::error::Error;
use prax_contract::llm::ContentBlock;
use prax_contract::tool::{NamespacedName, Provenance, Scheduling, ToolOutcome};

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
    #[must_use]
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    fn resolve(&self, relative: &str) -> Result<PathBuf, FileError> {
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

/// The `tool-files/read` tool.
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

/// The `tool-files/write` tool (atomic tmp+rename).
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

/// The `tool-files/edit` tool (unique old→new replacement).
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

const READ_LIMIT_BYTES: u64 = 512 * 1024;

impl ToolImpl for ReadTool {
    fn definition(&self) -> ToolDefinition {
        file_definition("read", "Read one text file from the workspace")
    }

    fn invoke(&self, arguments: serde_json::Value) -> ToolOutcome {
        let Some(path) = arguments.get("path").and_then(|value| value.as_str()) else {
            return missing_path();
        };
        let Ok(resolved) = self.root.resolve(path) else {
            return escape();
        };
        let size = match std::fs::metadata(&resolved) {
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
        file_definition("write", "Write one text file (atomic replace)")
    }

    fn invoke(&self, arguments: serde_json::Value) -> ToolOutcome {
        let (Some(path), Some(content)) = (
            arguments.get("path").and_then(|value| value.as_str()),
            arguments.get("content").and_then(|value| value.as_str()),
        ) else {
            return invalid("write requires `path` and `content` strings");
        };
        let Ok(resolved) = self.root.resolve(path) else {
            return escape();
        };
        if let Some(parent) = resolved.parent()
            && let Err(error) = std::fs::create_dir_all(parent)
        {
            return io_failed(&resolved, &error.to_string());
        }
        // Atomic replace: write beside the target, rename over it.
        let mut tmp = resolved.clone().into_os_string();
        tmp.push(".prax-tmp");
        let tmp = PathBuf::from(tmp);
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
            "Replace one unique text span in a file (refuses ambiguous matches)",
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
                let mut tmp = resolved.clone().into_os_string();
                tmp.push(".prax-tmp");
                let tmp = PathBuf::from(tmp);
                if let Err(error) = std::fs::write(&tmp, &updated) {
                    return io_failed(&resolved, &error.to_string());
                }
                match std::fs::rename(&tmp, &resolved) {
                    Ok(()) => ToolOutcome::Succeeded {
                        value: serde_json::json!({ "replaced": 1 }),
                        content: vec![ContentBlock::Text {
                            text: format!("edited {path}: one span replaced"),
                        }],
                        provenance: file_provenance("edit"),
                    },
                    Err(error) => {
                        let _ = std::fs::remove_file(&tmp);
                        io_failed(&resolved, &error.to_string())
                    }
                }
            }
            many => invalid(&format!(
                "`old` matches {many} places in {path}; refuse to guess — \
                 include more surrounding context",
            )),
        }
    }
}

fn file_definition(name: &str, description: &str) -> ToolDefinition {
    ToolDefinition::new(
        NamespacedName {
            namespace: "tool-files".to_owned(),
            name: name.to_owned(),
        },
        description,
        serde_json::json!({
            "type": "object",
            "properties": {
                "path": { "type": "string" },
                "content": { "type": "string" },
                "old": { "type": "string" },
                "new": { "type": "string" },
            },
            "required": ["path"],
        }),
    )
    .with_scheduling(Scheduling::Parallel)
}

fn file_provenance(action: &str) -> Provenance {
    Provenance {
        provider: format!("tool-files/{action}"),
        operation: None,
        policy: None,
    }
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

fn missing_path() -> ToolOutcome {
    invalid("a `path` string is required")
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

fn too_large(size: u64) -> ToolOutcome {
    invalid(&format!(
        "file is {size} bytes; the read limit is {READ_LIMIT_BYTES}"
    ))
}

fn io_failed(path: &Path, reason: &str) -> ToolOutcome {
    ToolOutcome::Failed {
        error: Error::InvalidInput {
            detail: prax_contract::error::SafeString(format!("{}: {reason}", path.display())),
        },
        content: vec![ContentBlock::Text {
            text: format!("{}: {reason}", path.display()),
        }],
    }
}

/// Register read/write/edit into a registry under one workspace root.
///
/// # Errors
///
/// The registry's conflict error when a name is taken.
pub fn register_all(
    registry: &crate::registry::ToolRegistryService,
    root: WorkspaceRoot,
) -> Result<(), Error> {
    registry.register(Arc::new(ReadTool { root: root.clone() }))?;
    registry.register(Arc::new(WriteTool { root: root.clone() }))?;
    registry.register(Arc::new(EditTool { root }))?;
    Ok(())
}
