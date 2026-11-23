//! Workspace file tools: read, write, edit — confined to a root.
//!
//! Confinement is lexical PLUS a no-follow walk: `resolve` refuses any
//! symlinked component (intermediate or final) and a symlinked root,
//! because `create_dir_all`/`fs::write`/`fs::rename`/`fs::read` all
//! FOLLOW symlinks. Write and edit settle their external effect through
//! the checkpoint ledger (the intent → dispatch → settle transaction
//! every effectful built-in tool opens through [`crate::effect`]) and
//! carry the same guard chain `builtin/run` does — policy verdict →
//! `ask` ⇒ approval by the contract decider (absent ⇒ deny) →
//! dispatch-time revalidation — because a write is a persistent
//! mutation: in the serve posture it must round to a human, and an
//! unattended stack refuses it. Read serves bytes and mutates nothing.
//!
//! Writes and edits serialize two ways (red-team: parallel same-path
//! effects could invert the rename order against the ledger's settle
//! order, leaving a Succeeded receipt for bytes no longer on disk):
//! both declare `Scheduling::Exclusive` — the executor runs such a call
//! as a batch barrier — and every mutation holds a per-`WorkspaceRoot`
//! write lock, so same-path effects serialize across batches too. The
//! approval ask waits OUTSIDE that lock: a human thinking must not
//! freeze every other write in the workspace. Last-writer-wins ACROSS
//! separate calls stays the semantic; each write is atomic and
//! complete. The workspace root itself is not a file: a path that
//! resolves onto it is refused before anything mutates.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use prax_contract::approval::{ApprovalDecider, ApprovalId, ApprovalLedger, Recheck};
use prax_contract::error::{EffectStatus, Error, PolicyRef, Receipt};
use prax_contract::ledger::{EffectLedger, EffectPermit};
use prax_contract::llm::ContentBlock;
use prax_contract::session::{SessionId, Timestamp, now_millis};
use prax_contract::tool::{
    Decision as PolicyDecision, NamespacedName, Provenance, Scheduling, ToolContext,
    ToolDefinition, ToolImpl, ToolOutcome, VerdictPolicy,
};

use crate::effect::{APPROVAL_TTL_MS, Transaction, arguments_hash, round_ask_to_decider};
use crate::invalid;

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

/// The guard chain write and edit share — the same trio `builtin/run`
/// carries: the verdict policy decides the door, the approval ledger
/// records the ask, the decider answers it. One copy in this file, so
/// the two file tools cannot drift apart on who may mutate what.
struct GuardChain {
    policy: Arc<dyn VerdictPolicy>,
    approval: Arc<dyn ApprovalLedger>,
    /// Who answers `ask` verdicts; until one is attached, an `ask`
    /// refuses (deny-by-default, the safe direction — no human-routing
    /// bridge in the stack).
    decider: Mutex<Option<Arc<dyn ApprovalDecider>>>,
}

impl GuardChain {
    fn new(policy: Arc<dyn VerdictPolicy>, approval: Arc<dyn ApprovalLedger>) -> Self {
        Self {
            policy,
            approval,
            decider: Mutex::new(None),
        }
    }

    /// Set who answers `ask` verdicts.
    ///
    /// # Panics
    ///
    /// Panics if the decider lock is poisoned.
    fn attach_decider(&self, decider: Arc<dyn ApprovalDecider>) {
        self.decider
            .lock()
            .expect("file-tool decider lock poisoned")
            .replace(decider);
    }

    fn decider(&self) -> Option<Arc<dyn ApprovalDecider>> {
        self.decider
            .lock()
            .expect("file-tool decider lock poisoned")
            .clone()
    }

    /// Open the approval request and round it to the attached decider
    /// (the shared chain in [`crate::effect::round_ask_to_decider`]).
    /// `Some` is the ledgered approval dispatch rechecks; `None` means
    /// the approver rejected (or could not be asked).
    fn ask(
        &self,
        session: &SessionId,
        operation_hash: String,
        summary: String,
    ) -> Option<ApprovalId> {
        round_ask_to_decider(
            self.decider(),
            self.approval.as_ref(),
            APPROVAL_TTL_MS,
            session,
            operation_hash,
            summary,
        )
    }

    /// The dispatch-time approval recheck: `Ok(())` dispatches, `Err`
    /// is the client-safe refusal naming the ledger's verdict.
    fn recheck(
        &self,
        session: &SessionId,
        approval: &ApprovalId,
        operation_hash: &str,
        now: Timestamp,
    ) -> Result<(), String> {
        match self
            .approval
            .recheck(session, approval, operation_hash, now)
        {
            Recheck::Allow => Ok(()),
            verdict => Err(format!(
                "the approval no longer permits this mutation at dispatch \
                 ({verdict:?}); request it again"
            )),
        }
    }

    /// Steps 1–2 of the guard chain `builtin/run` carries: the policy
    /// verdict decides the door; an `ask` verdict yields the ledgered
    /// approval dispatch rechecks (nobody to ask is a refusal); an
    /// outright `allow` carries none. The dispatch-time policy-swap
    /// revalidation passes here too. `Err` is the settled refusal —
    /// the call never reaches the mutation.
    fn authorize(
        &self,
        session: &SessionId,
        tool: &NamespacedName,
        operation_hash: &str,
        payload_summary: &str,
    ) -> Result<Option<ApprovalId>, Box<ToolOutcome>> {
        let decision = self.policy.decide(tool);
        let sealed = self.policy.seal(decision.clone());
        let approval = match &decision {
            PolicyDecision::Deny { reason } => return Err(Box::new(refused(reason))),
            PolicyDecision::Ask { reason } => {
                let summary = format!("{reason}: {payload_summary}");
                match self.ask(session, operation_hash.to_owned(), summary) {
                    Some(approval) => Some(approval),
                    None => {
                        return Err(Box::new(refused(&format!(
                            "{tool} call was rejected by the approver"
                        ))));
                    }
                }
            }
            PolicyDecision::Allow => None,
            _ => return Err(Box::new(refused("policy verdict of an unknown kind"))),
        };
        if !self.policy.still_current(&sealed) {
            return Err(Box::new(refused(
                "the permission policy changed mid-flight; retry the call",
            )));
        }
        Ok(approval)
    }
}

/// The guard-chain refusal: the call never reached the mutation, and
/// the reason is the policy's or the approver's own client-safe wording.
fn refused(reason: &str) -> ToolOutcome {
    ToolOutcome::Failed {
        error: Error::SecurityDenied {
            policy: PolicyRef(reason.to_owned()),
        },
        content: vec![ContentBlock::Text {
            text: reason.to_owned(),
        }],
    }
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
/// before the bytes move, a dispatch marker, then one terminal receipt —
/// and it guards the mutation through the same chain `run` carries
/// (policy → `ask` ⇒ approval → revalidation), because a write is a
/// persistent mutation.
pub struct WriteTool {
    root: WorkspaceRoot,
    guard: GuardChain,
    ledger: Arc<dyn EffectLedger>,
}

impl std::fmt::Debug for WriteTool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WriteTool").finish_non_exhaustive()
    }
}

impl WriteTool {
    fn tool_name() -> NamespacedName {
        NamespacedName {
            namespace: "builtin".to_owned(),
            name: "write".to_owned(),
        }
    }

    /// Confine to `root`; settle through the `ledger` seam and guard the
    /// mutation through the `policy` + `approval` seams — any
    /// implementation of each seam (the tool stores the trait objects).
    /// An `ask` verdict rounds to the decider attached with
    /// [`attach_decider`](Self::attach_decider); until then, an `ask`
    /// refuses (deny-by-default, the safe direction).
    #[must_use]
    pub fn new<P, A, L>(
        root: WorkspaceRoot,
        policy: Arc<P>,
        approval: Arc<A>,
        ledger: Arc<L>,
    ) -> Self
    where
        P: VerdictPolicy + 'static,
        A: ApprovalLedger + 'static,
        L: EffectLedger + 'static,
    {
        Self::from_seams(root, policy, approval, ledger)
    }

    /// The same assembly over the seam trait objects a resolved slot
    /// already carries (the stable-Rust limit [`RunTool::from_seams`]
    /// documents applies here too).
    pub(crate) fn from_seams(
        root: WorkspaceRoot,
        policy: Arc<dyn VerdictPolicy>,
        approval: Arc<dyn ApprovalLedger>,
        ledger: Arc<dyn EffectLedger>,
    ) -> Self {
        Self {
            root,
            guard: GuardChain::new(policy, approval),
            ledger,
        }
    }

    /// Set who answers `ask` verdicts.
    ///
    /// # Panics
    ///
    /// Panics if the decider lock is poisoned.
    pub fn attach_decider(&self, decider: Arc<dyn ApprovalDecider>) {
        self.guard.attach_decider(decider);
    }

    /// The session-aware entry: argument checks and confinement first
    /// (refusals, not effects), then the guard chain, then the ledger
    /// transaction around the write itself. The intent is attributed to
    /// the REAL caller (`ctx.agent`), never a session-derived stand-in.
    fn invoke_for(&self, ctx: &ToolContext, arguments: &serde_json::Value) -> ToolOutcome {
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

        // 1–2. Permission — the guard chain `builtin/run` carries (see
        //      [`GuardChain::authorize`]): the policy verdict, the ask
        //      it yields, and the policy-swap revalidation, all before
        //      anything mutates.
        let hash = operation_hash(&[path, content]);
        let approval = match self.guard.authorize(
            &ctx.session,
            &Self::tool_name(),
            &hash,
            &format!("write `{path}` ({} bytes)", content.len()),
        ) {
            Ok(approval) => approval,
            Err(outcome) => return *outcome,
        };

        // Serialize against every other write/edit on this root (the
        // executor barrier covers one batch; this lock covers the rest),
        // from the ledger intent through the settlement, so the ledger's
        // order and the disk's order cannot invert. The approval ask
        // above waited OUTSIDE the lock: a human thinking must not
        // freeze every other write in the workspace.
        let _write_guard = self.root.write_guard();
        let now = now_millis();
        let transaction = match Transaction::open(
            self.ledger.as_ref(),
            &ctx.session,
            &ctx.agent,
            &hash,
            "builtin/write",
            now,
        ) {
            Ok(transaction) => transaction,
            Err(outcome) => return *outcome,
        };

        // 3. Dispatch-time approval recheck (contract §6): the ledgered
        //    decision must be a terminal allow for the payload being
        //    written, still unexpired, at the moment of dispatch. The
        //    presented digest is RECOMPUTED from the path and content
        //    about to land — the ledger compares it against the hash it
        //    recorded durably (`HashMismatch` otherwise).
        if let Some(approval) = &approval
            && let Err(text) = self.guard.recheck(&ctx.session, approval, &hash, now)
        {
            return refused(&text);
        }

        if let Err(outcome) = transaction.mark_dispatched() {
            return *outcome;
        }
        match write_atomically(&resolved, content) {
            Ok(()) => {
                let status = EffectStatus::Succeeded {
                    receipt: Receipt {
                        kind: "write".to_owned(),
                        evidence: serde_json::json!({ "bytes": content.len() }),
                    },
                };
                if let Err(outcome) = transaction.settle(status) {
                    return *outcome;
                }
                ToolOutcome::Succeeded {
                    value: serde_json::json!({ "bytes": content.len() }),
                    content: vec![ContentBlock::Text {
                        text: format!("wrote {path} ({} bytes)", content.len()),
                    }],
                    provenance: settled_provenance("write", transaction.permit()),
                }
            }
            Err(reason) => {
                let status = EffectStatus::Failed {
                    error: Error::Internal {
                        cause: Arc::new(std::io::Error::other(reason.clone())),
                    },
                };
                if let Err(outcome) = transaction.settle(status) {
                    return *outcome;
                }
                io_failed(&resolved, &reason)
            }
        }
    }
}

/// The `builtin/edit` tool (unique old→new replacement, Rust linted).
/// The rewrite settles through the checkpoint ledger exactly like
/// write, guarded by the same chain (`ask` ⇒ approval → revalidation);
/// the pre-effect read and the ambiguity refusals mutate nothing, so
/// they stay outside the transaction.
pub struct EditTool {
    root: WorkspaceRoot,
    guard: GuardChain,
    ledger: Arc<dyn EffectLedger>,
}

impl std::fmt::Debug for EditTool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EditTool").finish_non_exhaustive()
    }
}

impl EditTool {
    fn tool_name() -> NamespacedName {
        NamespacedName {
            namespace: "builtin".to_owned(),
            name: "edit".to_owned(),
        }
    }

    /// Confine to `root`; settle through the `ledger` seam and guard the
    /// mutation through the `policy` + `approval` seams — any
    /// implementation of each seam (the tool stores the trait objects).
    /// An `ask` verdict rounds to the decider attached with
    /// [`attach_decider`](Self::attach_decider); until then, an `ask`
    /// refuses (deny-by-default, the safe direction).
    #[must_use]
    pub fn new<P, A, L>(
        root: WorkspaceRoot,
        policy: Arc<P>,
        approval: Arc<A>,
        ledger: Arc<L>,
    ) -> Self
    where
        P: VerdictPolicy + 'static,
        A: ApprovalLedger + 'static,
        L: EffectLedger + 'static,
    {
        Self::from_seams(root, policy, approval, ledger)
    }

    /// The same assembly over the seam trait objects a resolved slot
    /// already carries (the stable-Rust limit [`RunTool::from_seams`]
    /// documents applies here too).
    pub(crate) fn from_seams(
        root: WorkspaceRoot,
        policy: Arc<dyn VerdictPolicy>,
        approval: Arc<dyn ApprovalLedger>,
        ledger: Arc<dyn EffectLedger>,
    ) -> Self {
        Self {
            root,
            guard: GuardChain::new(policy, approval),
            ledger,
        }
    }

    /// Set who answers `ask` verdicts.
    ///
    /// # Panics
    ///
    /// Panics if the decider lock is poisoned.
    pub fn attach_decider(&self, decider: Arc<dyn ApprovalDecider>) {
        self.guard.attach_decider(decider);
    }

    /// The session-aware entry: the read and ambiguity checks run first
    /// (they never mutate), then the ledger transaction wraps only the
    /// rewrite. The intent is attributed to the REAL caller
    /// (`ctx.agent`), never a session-derived stand-in.
    fn invoke_for(&self, ctx: &ToolContext, arguments: &serde_json::Value) -> ToolOutcome {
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

        // 1–2. Permission — the guard chain `builtin/run` carries (see
        //      [`GuardChain::authorize`]), asked OUTSIDE the workspace
        //      write lock: a human thinking must not freeze every other
        //      write.
        let hash = operation_hash(&[path, old, new]);
        let approval = match self.guard.authorize(
            &ctx.session,
            &Self::tool_name(),
            &hash,
            &format!("edit `{path}`"),
        ) {
            Ok(approval) => approval,
            Err(outcome) => return *outcome,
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
                let now = now_millis();
                let transaction = match Transaction::open(
                    self.ledger.as_ref(),
                    &ctx.session,
                    &ctx.agent,
                    &hash,
                    "builtin/edit",
                    now,
                ) {
                    Ok(transaction) => transaction,
                    Err(outcome) => return *outcome,
                };

                // 3. Dispatch-time approval recheck (contract §6): the
                //    ledgered decision must be a terminal allow for the
                //    payload being written, still unexpired, at the
                //    moment of dispatch.
                if let Some(approval) = &approval
                    && let Err(text) = self.guard.recheck(&ctx.session, approval, &hash, now)
                {
                    return refused(&text);
                }

                if let Err(outcome) = transaction.mark_dispatched() {
                    return *outcome;
                }
                match replace_atomically(&resolved, &updated) {
                    Ok(()) => {
                        let status = EffectStatus::Succeeded {
                            receipt: Receipt {
                                kind: "edit".to_owned(),
                                evidence: serde_json::json!({ "replaced": 1 }),
                            },
                        };
                        if let Err(outcome) = transaction.settle(status) {
                            return *outcome;
                        }
                        edited_outcome(path, &resolved, &updated, transaction.permit())
                    }
                    Err(reason) => {
                        let status = EffectStatus::Failed {
                            error: Error::Internal {
                                cause: Arc::new(std::io::Error::other(reason.clone())),
                            },
                        };
                        if let Err(outcome) = transaction.settle(status) {
                            return *outcome;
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
        Some(self.invoke_for(ctx, arguments))
    }

    /// `write` carries its own guard chain (policy → `ask` ⇒ approval →
    /// revalidation), so the executor's gate hands an `Ask` verdict to
    /// IT instead of refusing the call closed.
    fn self_gated(&self) -> bool {
        true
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
        Some(self.invoke_for(ctx, arguments))
    }

    /// `edit` carries its own guard chain (policy → `ask` ⇒ approval →
    /// revalidation), so the executor's gate hands an `Ask` verdict to
    /// IT instead of refusing the call closed.
    fn self_gated(&self) -> bool {
        true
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

/// The settled edit presentation. Feedback-agentic (SWE-agent): an edit
/// that breaks the syntax is reported with its location immediately, so
/// the model fixes it in the next call instead of three tool calls
/// later.
fn edited_outcome(
    path: &str,
    resolved: &Path,
    updated: &str,
    permit: &EffectPermit,
) -> ToolOutcome {
    let note = lint_note(resolved, updated);
    let text = match note {
        Some(note) => format!("edited {path}: one span replaced\n{note}"),
        None => format!("edited {path}: one span replaced"),
    };
    ToolOutcome::Succeeded {
        value: serde_json::json!({ "replaced": 1 }),
        content: vec![ContentBlock::Text { text }],
        provenance: settled_provenance("edit", permit),
    }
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
/// with write/edit settling through any implementation of the `ledger`
/// seam and guarding their mutations through the `policy` + `approval`
/// seams (an `ask` rounds to `decider`; `None`, a rejection, or no
/// answer refuses closed). The registry is the CONTRACT seam
/// (`prax_contract::tool::ToolRegistry`): the built-ins register into
/// whatever implementation the host mounted.
///
/// # Errors
///
/// The registry's conflict error when a name is taken.
pub fn register_all(
    registry: &dyn prax_contract::tool::ToolRegistry,
    root: WorkspaceRoot,
    policy: Arc<dyn VerdictPolicy>,
    approval: Arc<dyn ApprovalLedger>,
    ledger: Arc<dyn EffectLedger>,
    decider: Option<Arc<dyn ApprovalDecider>>,
) -> Result<(), Error> {
    register_seams(registry, root, policy, approval, ledger, decider)
}

/// The same registration over the seam trait object a resolved slot
/// already carries (the stable-Rust limit [`RunTool::from_seams`]
/// documents applies here too).
pub(crate) fn register_seams(
    registry: &dyn prax_contract::tool::ToolRegistry,
    root: WorkspaceRoot,
    policy: Arc<dyn VerdictPolicy>,
    approval: Arc<dyn ApprovalLedger>,
    ledger: Arc<dyn EffectLedger>,
    decider: Option<Arc<dyn ApprovalDecider>>,
) -> Result<(), Error> {
    let write = WriteTool::from_seams(
        root.clone(),
        Arc::clone(&policy),
        Arc::clone(&approval),
        Arc::clone(&ledger),
    );
    let edit = EditTool::from_seams(root.clone(), policy, approval, ledger);
    if let Some(decider) = decider {
        write.attach_decider(Arc::clone(&decider));
        edit.attach_decider(decider);
    }
    registry.register(Arc::new(ReadTool { root }))?;
    registry.register(Arc::new(write))?;
    registry.register(Arc::new(edit))?;
    Ok(())
}
