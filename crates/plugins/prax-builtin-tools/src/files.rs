//! Workspace file tools: read, write, edit — confined to a root.
//!
//! Confinement is lexical PLUS a no-follow walk: `resolve` refuses any
//! symlinked component (intermediate or final) and a symlinked root,
//! because `create_dir_all`/`fs::write`/`fs::rename`/`fs::read` all
//! FOLLOW symlinks. Write and edit settle their external effect through
//! the checkpoint ledger (`builtin/run`'s intent → dispatch → settle
//! transaction); read serves bytes and mutates nothing.
//!
//! Writes and edits serialize two ways (red-team: parallel same-path
//! effects could invert the rename order against the ledger's settle
//! order, leaving a Succeeded receipt for bytes no longer on disk):
//! both declare `Scheduling::Exclusive` — the executor runs such a call
//! as a batch barrier — and every mutation holds a per-`WorkspaceRoot`
//! write lock, so same-path effects serialize across batches too.
//! Last-writer-wins ACROSS separate calls stays the semantic; each
//! write is atomic and complete. The workspace root itself is not a
//! file: a path that resolves onto it is refused before anything
//! mutates.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use prax_contract::auth::PrincipalId;
use prax_contract::error::{EffectStatus, Error, PolicyRef, Receipt};
use prax_contract::llm::ContentBlock;
use prax_contract::session::{AgentId, SessionId, Timestamp};
use prax_contract::tool::{
    NamespacedName, Provenance, Scheduling, ToolContext, ToolDefinition, ToolImpl, ToolOutcome,
};
use prax_sessions::checkpoint::{CheckpointPolicyService, EffectPermit};

use crate::invalid;
use crate::run::{arguments_hash, unix_millis, unknown};

/// Failure specific to file tools.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum FileError {
    /// The path escapes the workspace root: a `..` walk left the
    /// boundary, or the root or ANY candidate component is a symlink
    /// the kernel would follow out of it. Honest boundary: this is a
    /// lexical check plus a metadata walk, not `openat2` — a component
    /// swapped between the walk and the open (TOCTOU) is the sandbox
    /// seam's job, not this walk's.
    #[error("path escapes the workspace root")]
    Escape,
}

/// One confined workspace: every tool path resolves against `root` and
/// must stay inside it.
#[derive(Debug, Clone)]
pub struct WorkspaceRoot {
    root: PathBuf,
    /// Serializes mutating effects (write's rename, edit's
    /// read-check-replace) across EVERY tool holding a clone of this
    /// root — `register_all` clones one root into all three tools — so
    /// same-path writes cannot interleave even across batches or direct
    /// entries that bypass the executor barrier.
    write_lock: Arc<Mutex<()>>,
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
            return Self {
                root: cwd,
                write_lock: Arc::new(Mutex::new(())),
            };
        }
        Self {
            root: normalized,
            write_lock: Arc::new(Mutex::new(())),
        }
    }

    /// The confined root itself.
    #[must_use]
    pub fn as_path(&self) -> &Path {
        &self.root
    }

    /// Hold the workspace's write serialization lock across one mutating
    /// effect. The `()` payload is never read, so a poisoned lock still
    /// excludes: it is recovered from instead of bricking every later
    /// write after one panicking call.
    pub(crate) fn write_guard(&self) -> MutexGuard<'_, ()> {
        self.write_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn resolve(&self, relative: &str) -> Result<PathBuf, FileError> {
        let candidate = self.root.join(relative);
        let normalized = normalize(&candidate);
        if !normalized.starts_with(&self.root) {
            return Err(FileError::Escape);
        }
        // RT-5 NO-FOLLOW WALK (red-team): the lexical check above cannot
        // see the filesystem — `create_dir_all`, `fs::write`,
        // `fs::rename`, and `fs::read` all FOLLOW symlinks, so one
        // symlinked component inside the workspace (planted by a clone
        // or by `builtin/run`'s `ln -s`) re-points everything below it
        // outside the root: a write lands on a host file, a read serves
        // host bytes. Walk the candidate from the root down and refuse
        // when ANY component — intermediate or final — is a symlink,
        // along with a symlinked root itself. `find`/`search` keep
        // listing: they never open by path.
        if symlinked(&self.root) {
            return Err(FileError::Escape);
        }
        if let Ok(rest) = normalized.strip_prefix(&self.root) {
            let mut walked = self.root.clone();
            for component in rest.components() {
                walked.push(component);
                if symlinked(&walked) {
                    return Err(FileError::Escape);
                }
            }
        }
        Ok(normalized)
    }
}

/// Whether `path` itself is a symlink — never follows: a missing path
/// is not a symlink, and unreadable metadata surfaces at the real call.
fn symlinked(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_symlink())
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

/// The `builtin/write` tool (atomic tmp+rename). The effect settles
/// through the checkpoint ledger like `builtin/run`: a durable intent
/// before the bytes move, a dispatch marker, then one terminal receipt.
#[derive(Debug)]
pub struct WriteTool {
    root: WorkspaceRoot,
    checkpoint: Arc<CheckpointPolicyService>,
}

impl WriteTool {
    /// Confine to `root`; settle the effect through `checkpoint`.
    #[must_use]
    pub fn new(root: WorkspaceRoot, checkpoint: Arc<CheckpointPolicyService>) -> Self {
        Self { root, checkpoint }
    }

    /// The session-aware entry: argument checks and confinement first
    /// (refusals, not effects), then the ledger transaction around the
    /// write itself.
    fn invoke_for(&self, session: &SessionId, arguments: &serde_json::Value) -> ToolOutcome {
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
        // The root itself is not a file: `""`, `"."`, and `"sub/.."` all
        // normalize onto it, and an unconditional write used to
        // `create_dir_all` the parent and rename a plain file ONTO the
        // (possibly not-yet-existing) root — converting the workspace
        // root into a FILE and bricking every later call. Refused before
        // the ledger transaction, so nothing mutates and nothing is
        // recorded.
        if resolved.as_path() == self.root.as_path() {
            return invalid(
                "refusing to write the workspace root itself: `path` \
                 must name a file inside the workspace",
            );
        }
        // Serialize against every other write/edit on this root (the
        // executor barrier covers one batch; this lock covers the rest),
        // from the ledger intent through the settlement, so the ledger's
        // order and the disk's order cannot invert.
        let _write_guard = self.root.write_guard();
        let now = Timestamp(unix_millis());
        let permit = match begin_transaction(
            &self.checkpoint,
            session,
            &operation_hash(&[path, content]),
            "builtin/write",
            now,
        ) {
            Ok(permit) => permit,
            Err(reason) => return ledger_refused("builtin/write", &reason),
        };
        if self.checkpoint.mark_dispatched(&permit, now).is_err() {
            return dispatch_marker_failed(&self.checkpoint, &permit, "builtin/write", now);
        }
        match write_atomically(&resolved, content) {
            Ok(()) => {
                let status = EffectStatus::Succeeded {
                    receipt: Receipt {
                        kind: "write".to_owned(),
                        evidence: serde_json::json!({ "bytes": content.len() }),
                    },
                };
                if let Some(outcome) = settle(&self.checkpoint, &permit, status, now) {
                    return outcome;
                }
                ToolOutcome::Succeeded {
                    value: serde_json::json!({ "bytes": content.len() }),
                    content: vec![ContentBlock::Text {
                        text: format!("wrote {path} ({} bytes)", content.len()),
                    }],
                    provenance: settled_provenance("write", &permit),
                }
            }
            Err(reason) => {
                if let Some(outcome) = settle(
                    &self.checkpoint,
                    &permit,
                    EffectStatus::Failed {
                        error: Error::Internal {
                            cause: Arc::new(std::io::Error::other(reason.clone())),
                        },
                    },
                    now,
                ) {
                    return outcome;
                }
                io_failed(&resolved, &reason)
            }
        }
    }
}

/// The `builtin/edit` tool (unique old→new replacement, Rust linted).
/// The rewrite settles through the checkpoint ledger exactly like
/// write; the pre-effect read and the ambiguity refusals mutate
/// nothing, so they stay outside the transaction.
#[derive(Debug)]
pub struct EditTool {
    root: WorkspaceRoot,
    checkpoint: Arc<CheckpointPolicyService>,
}

impl EditTool {
    /// Confine to `root`; settle the effect through `checkpoint`.
    #[must_use]
    pub fn new(root: WorkspaceRoot, checkpoint: Arc<CheckpointPolicyService>) -> Self {
        Self { root, checkpoint }
    }

    /// The session-aware entry: the read and ambiguity checks run first
    /// (they never mutate), then the ledger transaction wraps only the
    /// rewrite.
    fn invoke_for(&self, session: &SessionId, arguments: &serde_json::Value) -> ToolOutcome {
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
        // Serialize against every other write/edit on this root from the
        // pre-effect read onward: two concurrent same-path edits would
        // otherwise both read, both replace, and the second rename would
        // silently lose the first edit while BOTH ledgers say Succeeded.
        let _write_guard = self.root.write_guard();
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
                let now = Timestamp(unix_millis());
                let permit = match begin_transaction(
                    &self.checkpoint,
                    session,
                    &operation_hash(&[path, old, new]),
                    "builtin/edit",
                    now,
                ) {
                    Ok(permit) => permit,
                    Err(reason) => return ledger_refused("builtin/edit", &reason),
                };
                if self.checkpoint.mark_dispatched(&permit, now).is_err() {
                    return dispatch_marker_failed(&self.checkpoint, &permit, "builtin/edit", now);
                }
                match replace_atomically(&resolved, &updated) {
                    Ok(()) => {
                        let status = EffectStatus::Succeeded {
                            receipt: Receipt {
                                kind: "edit".to_owned(),
                                evidence: serde_json::json!({ "replaced": 1 }),
                            },
                        };
                        if let Some(outcome) = settle(&self.checkpoint, &permit, status, now) {
                            return outcome;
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
                            provenance: settled_provenance("edit", &permit),
                        }
                    }
                    Err(reason) => {
                        if let Some(outcome) = settle(
                            &self.checkpoint,
                            &permit,
                            EffectStatus::Failed {
                                error: Error::Internal {
                                    cause: Arc::new(std::io::Error::other(reason.clone())),
                                },
                            },
                            now,
                        ) {
                            return outcome;
                        }
                        io_failed(&resolved, &reason)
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

/// Reads are bounded so one huge file cannot drown the model context.
const READ_LIMIT_BYTES: u64 = 512 * 1024;

/// One `write` call's content cap (1 MiB): a single fat argument must
/// not balloon the workspace or the tmp partition; the model splits
/// large artifacts across calls instead.
const MAX_WRITE_BYTES: usize = 1024 * 1024;

impl ToolImpl for ReadTool {
    fn definition(&self) -> ToolDefinition {
        file_definition(
            "read",
            "Read one text file from the workspace (read-only, parallel-safe)",
            &["path"],
        )
        .with_scheduling(Scheduling::Parallel)
    }

    fn invoke(&self, arguments: serde_json::Value) -> ToolOutcome {
        let Some(path) = arguments.get("path").and_then(|value| value.as_str()) else {
            return invalid("read requires a `path` string");
        };
        // Symlinked components are refused by `resolve`'s no-follow walk.
        let Ok(resolved) = self.root.resolve(path) else {
            return escape();
        };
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
            "Write one text file (atomic replace). Serialized against \
             other builtin write/edit calls only — shell commands can \
             still mutate workspace files concurrently",
            &["path", "content"],
        )
        .with_scheduling(Scheduling::Exclusive)
    }

    fn invoke(&self, _arguments: serde_json::Value) -> ToolOutcome {
        // The ledger records against the call's session; a session-less
        // call is an invalid way to reach this tool — say exactly that
        // instead of silently skipping the ledger (run.rs's contract).
        invalid(
            "write needs a session context (the effect ledger records \
             the transaction against the session); it cannot run \
             session-less",
        )
    }

    fn invoke_with_session(
        &self,
        ctx: &ToolContext,
        arguments: &serde_json::Value,
    ) -> Option<ToolOutcome> {
        Some(self.invoke_for(&ctx.session, arguments))
    }
}

impl ToolImpl for EditTool {
    fn definition(&self) -> ToolDefinition {
        file_definition(
            "edit",
            "Replace one unique text span in a file (refuses ambiguous \
             matches; lints Rust after the edit). Serialized against \
             other builtin write/edit calls only — shell commands can \
             still mutate workspace files concurrently",
            &["path", "old", "new"],
        )
        .with_scheduling(Scheduling::Exclusive)
    }

    fn invoke(&self, _arguments: serde_json::Value) -> ToolOutcome {
        invalid(
            "edit needs a session context (the effect ledger records \
             the transaction against the session); it cannot run \
             session-less",
        )
    }

    fn invoke_with_session(
        &self,
        ctx: &ToolContext,
        arguments: &serde_json::Value,
    ) -> Option<ToolOutcome> {
        Some(self.invoke_for(&ctx.session, arguments))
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

/// Build one `builtin/<name>` file definition with exactly the
/// parameters that tool reads. The scheduling stays with the caller —
/// read is parallel-safe, write and edit declare `Exclusive`.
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
}

fn file_provenance(action: &str) -> Provenance {
    Provenance {
        provider: format!("builtin/{action}"),
        operation: None,
        policy: None,
    }
}

/// Provenance tracing a settled file effect back to its ledger
/// operation (the same shape `builtin/run` hands out).
fn settled_provenance(action: &str, permit: &EffectPermit) -> Provenance {
    Provenance {
        provider: format!("builtin/{action}"),
        operation: Some(prax_contract::session::OperationId(permit.operation.0)),
        policy: Some(PolicyRef(format!("builtin/{action}"))),
    }
}

/// Open the ledger transaction for one file effect — run.rs's pattern:
/// a durable intent before anything external, then dispatch, then one
/// settlement. `Err` carries the ledger's refusal message; a refusal to
/// open happens BEFORE the effect, so the caller settles it as an
/// honest Failed (not `UnknownEffect`, which would forbid a retry that
/// is actually safe).
fn begin_transaction(
    checkpoint: &CheckpointPolicyService,
    session: &SessionId,
    input_hash: &str,
    policy: &str,
    now: Timestamp,
) -> Result<EffectPermit, String> {
    checkpoint
        .begin_effect(
            session,
            input_hash,
            PrincipalId("agent".to_owned()),
            PolicyRef(policy.to_owned()),
            (AgentId(session.0), SessionId(session.0)),
            now,
        )
        .map_err(|error| error.to_string())
}

/// The honest pre-dispatch refusal outcome: nothing external has run,
/// so this is a plain Failed with the story attached — never
/// `UnknownEffect`.
fn ledger_refused(policy: &str, reason: &str) -> ToolOutcome {
    ToolOutcome::Failed {
        error: Error::Internal {
            cause: Arc::new(std::io::Error::other(reason.to_owned())),
        },
        content: vec![ContentBlock::Text {
            text: format!(
                "the effect ledger refused to open this {policy} \
                 transaction ({reason}); nothing was written"
            ),
        }],
    }
}

/// The dispatch marker could not be recorded: write and edit dispatch
/// strictly AFTER the marker, so the external effect provably never ran
/// and `UnknownEffect` ("dispatch may have happened") would contradict
/// the contract and forbid a retry that is actually safe. The failed
/// settlement is recorded first — run.rs's open-refusal pattern — and
/// only a ledger that refuses even THAT surfaces as the honest unknown.
fn dispatch_marker_failed(
    checkpoint: &CheckpointPolicyService,
    permit: &EffectPermit,
    policy: &str,
    now: Timestamp,
) -> ToolOutcome {
    let reason = format!("the {policy} dispatch marker could not be recorded");
    let status = EffectStatus::Failed {
        error: Error::Internal {
            cause: Arc::new(std::io::Error::other(format!(
                "{reason}; nothing was executed"
            ))),
        },
    };
    if let Some(outcome) = settle(checkpoint, permit, status, now) {
        return outcome;
    }
    ToolOutcome::Failed {
        error: Error::Internal {
            cause: Arc::new(std::io::Error::other(reason.clone())),
        },
        content: vec![ContentBlock::Text {
            text: format!(
                "{reason}, so nothing was executed; the ledger \
                 transaction is settled failed"
            ),
        }],
    }
}

/// Settle the transaction; `Some` is the honest `UnknownEffect` to
/// return when the settlement itself could not be recorded — a ledger
/// refusal dropped with `let _ =` leaves the effect dispatched-forever.
fn settle(
    checkpoint: &CheckpointPolicyService,
    permit: &EffectPermit,
    status: EffectStatus,
    now: Timestamp,
) -> Option<ToolOutcome> {
    checkpoint
        .settle(permit, status, now)
        .err()
        .map(|error| unknown(permit, &error.to_string()))
}

/// Digest of the exact mutation payload: FNV-1a over NUL-separated
/// parts — a path cannot carry NUL on Unix, so the split is
/// unambiguous — the same published algorithm as `builtin/run`.
fn operation_hash(parts: &[&str]) -> String {
    arguments_hash(&parts.join("\0"))
}

/// The external effect of one write: parent mkdir, then the atomic
/// tmp+rename. `Err` carries the io reason for the caller's diagnostic.
fn write_atomically(target: &Path, content: &str) -> Result<(), String> {
    if let Some(parent) = target.parent()
        && let Err(error) = std::fs::create_dir_all(parent)
    {
        return Err(error.to_string());
    }
    replace_atomically(target, content)
}

/// The external effect of one rewrite: unique tmp beside the target,
/// then an atomic rename over it. `Err` carries the io reason.
fn replace_atomically(target: &Path, contents: &str) -> Result<(), String> {
    let tmp = unique_tmp(target);
    if let Err(error) = std::fs::write(&tmp, contents) {
        return Err(error.to_string());
    }
    match std::fs::rename(&tmp, target) {
        Ok(()) => Ok(()),
        Err(error) => {
            let _ = std::fs::remove_file(&tmp);
            Err(error.to_string())
        }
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

/// Register read/write/edit into a registry under one workspace root,
/// with write/edit settling through `checkpoint`. The registry is the
/// CONTRACT seam (`prax_contract::tool::ToolRegistry`): the built-ins
/// register into whatever implementation the host mounted.
///
/// # Errors
///
/// The registry's conflict error when a name is taken.
pub fn register_all(
    registry: &dyn prax_contract::tool::ToolRegistry,
    root: WorkspaceRoot,
    checkpoint: Arc<CheckpointPolicyService>,
) -> Result<(), Error> {
    registry.register(Arc::new(ReadTool { root: root.clone() }))?;
    registry.register(Arc::new(WriteTool {
        root: root.clone(),
        checkpoint: Arc::clone(&checkpoint),
    }))?;
    registry.register(Arc::new(EditTool { root, checkpoint }))?;
    Ok(())
}
