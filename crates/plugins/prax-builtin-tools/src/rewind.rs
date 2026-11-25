//! `builtin/rewind` — undo the session's recent file mutations. Every
//! `builtin/write`/`edit` intent carries a BEFORE-snapshot
//! ([`FileSnapshot`] on `OperationEvent::Intent`); this tool lists the
//! rewritable operations (most recent first) and restores the chosen
//! one's snapshot.
//!
//! Honesty boundaries, stated:
//! - a rewind restores exactly the recorded BEFORE state — anything the
//!   shell or an external process did to the file is not in any
//!   snapshot and is simply overwritten;
//! - a snapshot whose prior content exceeded the cap (`truncated`) is
//!   NOT restorable and never offered: writing back a partial prefix
//!   would corrupt the file;
//! - "already rewound" is tracked DURABLY, in the session ledger (an
//!   additive [`SessionEventData::Rewound`] marker), not in memory — the
//!   refusal survives a restart, and an older build still loads the log
//!   (the marker is ignorable-unknown to it);
//! - the restore itself settles through the checkpoint ledger like any
//!   other effectful file tool (intent → dispatch → settle). It carries
//!   NO ask-guard chain on purpose: it undoes operations that already
//!   passed the guard chain when they ran, and gating the operator's
//!   undo behind the same ask again would strand the escape hatch in the
//!   serve posture. The restore is idempotent (same prior bytes, same
//!   result), so every partial-failure edge below is retry-safe.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::sync::Arc;

use prax_contract::error::{EffectStatus, Error, Receipt};
use prax_contract::ledger::EffectLedger;
use prax_contract::llm::ContentBlock;
use prax_contract::session::{
    FileSnapshot, OperationEvent, OperationId, SessionEventData, SessionId, SessionStore,
    now_millis,
};
use prax_contract::tool::{
    Provenance, Scheduling, ToolContext, ToolDefinition, ToolImpl, ToolOutcome,
};

use crate::effect::{Transaction, arguments_hash};
use crate::files::{WorkspaceRoot, replace_atomically};
use crate::invalid;

/// How many operations the listing offers (most recent first). A
/// session's full history stays in the log; the model works in the
/// recent window.
const MAX_LISTED: usize = 20;

/// One rewritable operation: its id, the tool that mutated the file, the
/// path as the call named it, and the snapshot to restore.
#[derive(Debug, Clone)]
struct Rewritable {
    operation: OperationId,
    policy: String,
    snapshot: FileSnapshot,
}

/// The `builtin/rewind` tool.
pub struct RewindTool {
    sessions: Arc<dyn SessionStore>,
    root: WorkspaceRoot,
    ledger: Arc<dyn EffectLedger>,
}

impl std::fmt::Debug for RewindTool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RewindTool").finish_non_exhaustive()
    }
}

impl RewindTool {
    /// Build over the session-store seam (the ledger to read and mark),
    /// the confined root (a restore path escapes nowhere), and the
    /// effect ledger (the restore settles as its own transaction).
    #[must_use]
    pub fn new(
        sessions: Arc<dyn SessionStore>,
        root: WorkspaceRoot,
        ledger: Arc<dyn EffectLedger>,
    ) -> Self {
        Self {
            sessions,
            root,
            ledger,
        }
    }

    /// The session's rewritable file operations, most recent first:
    /// write/edit intents that captured a restorable snapshot, whose
    /// effect settled Succeeded, and that no `Rewound` marker has undone
    /// yet. (A truncated snapshot is never offered — a faithful restore
    /// is impossible.)
    fn rewritable(&self, session: &SessionId) -> Result<Vec<Rewritable>, String> {
        let handle = self
            .sessions
            .open(session)
            .map_err(|error| error.to_string())?;
        let mut found: Vec<Rewritable> = Vec::new();
        let mut settled: BTreeSet<uuid::Uuid> = BTreeSet::new();
        let mut rewound: BTreeSet<uuid::Uuid> = BTreeSet::new();
        for event in handle.events(None) {
            match event.data {
                SessionEventData::Operation(OperationEvent::Intent {
                    operation,
                    policy,
                    before: Some(snapshot),
                    ..
                }) if !snapshot.truncated
                    && matches!(policy.0.as_str(), "builtin/write" | "builtin/edit") =>
                {
                    found.push(Rewritable {
                        operation,
                        policy: policy.0,
                        snapshot,
                    });
                }
                SessionEventData::Operation(OperationEvent::Settled {
                    operation,
                    status: EffectStatus::Succeeded { .. },
                }) => {
                    settled.insert(operation.0);
                }
                SessionEventData::Rewound { operation } => {
                    rewound.insert(operation.0);
                }
                _ => {}
            }
        }
        found.retain(|entry| {
            settled.contains(&entry.operation.0) && !rewound.contains(&entry.operation.0)
        });
        found.reverse();
        found.truncate(MAX_LISTED);
        Ok(found)
    }
}

impl ToolImpl for RewindTool {
    fn definition(&self) -> ToolDefinition {
        crate::named_tool(
            "rewind",
            "Undo a recent file write/edit: call with no arguments to \
             LIST the rewritable operations (most recent first), then \
             pass `operation` to restore that file's recorded BEFORE \
             state",
            &[(
                "operation",
                "string",
                "The operation id to undo (from the list); omit to list",
            )],
            &[],
        )
        .with_scheduling(Scheduling::Exclusive)
    }

    fn invoke(&self, _arguments: serde_json::Value) -> ToolOutcome {
        invalid(
            "rewind needs a session context (it reads and marks the \
             session's ledger); it cannot run session-less",
        )
    }

    fn invoke_with_session(
        &self,
        ctx: &ToolContext,
        arguments: &serde_json::Value,
    ) -> Option<ToolOutcome> {
        let entries = match self.rewritable(&ctx.session) {
            Ok(entries) => entries,
            Err(reason) => {
                return Some(invalid(&format!("rewind could not read the log: {reason}")));
            }
        };
        let Some(requested) = arguments
            .get("operation")
            .and_then(|value| value.as_str())
            .map(str::to_owned)
        else {
            return Some(list_outcome(&entries));
        };
        let Ok(parsed) = requested.parse::<uuid::Uuid>() else {
            return Some(invalid(&format!(
                "rewind: `operation` must be an operation id from the \
                 list (a UUID), got {requested:?}"
            )));
        };
        let entry = match entries.iter().find(|entry| entry.operation.0 == parsed) {
            Some(entry) => entry.clone(),
            None => {
                return Some(invalid(&format!(
                    "rewind: operation {requested} is not rewritable (not a \
                     write/edit with a snapshot, not settled succeeded, \
                     already rewound, or beyond the recent window) — list \
                     first"
                )));
            }
        };
        Some(self.restore(ctx, &entry))
    }

    fn self_gated(&self) -> bool {
        false
    }
}

/// The listing: the model's menu of what it can undo.
fn list_outcome(entries: &[Rewritable]) -> ToolOutcome {
    let mut text = if entries.is_empty() {
        "no rewritable file operations in this session".to_owned()
    } else {
        format!(
            "{} rewritable file operation(s), most recent first:",
            entries.len()
        )
    };
    for (index, entry) in entries.iter().enumerate() {
        let state = match entry.snapshot.inline.as_deref() {
            None => "file absent before",
            Some("") => "file empty before",
            Some(_) => "prior content recorded",
        };
        let _ = writeln!(
            text,
            "\n{}. {} {} {} ({state})",
            index + 1,
            entry.operation.0,
            entry.policy,
            entry.snapshot.path,
        );
    }
    // The structured mirror of the text menu: the TUI's `/rewind` slash
    // picks the latest operation from it through this SAME tool invoke
    // path instead of re-deriving the ledger walk.
    let entries_json: Vec<serde_json::Value> = entries
        .iter()
        .map(|entry| {
            serde_json::json!({
                "operation": entry.operation.0,
                "policy": entry.policy,
                "path": entry.snapshot.path,
            })
        })
        .collect();
    ToolOutcome::Succeeded {
        value: serde_json::json!({ "rewritable": entries.len(), "entries": entries_json }),
        content: vec![ContentBlock::Text { text }],
        provenance: rewind_provenance(None),
    }
}

fn rewind_provenance(operation: Option<OperationId>) -> Provenance {
    Provenance {
        provider: "builtin/rewind".to_owned(),
        operation,
        policy: Some(prax_contract::error::PolicyRef("builtin/rewind".to_owned())),
    }
}

impl RewindTool {
    /// Restore one entry's snapshot, as its own ledgered effect. Failure
    /// edges, in order: a pre-dispatch refusal (confinement, io) settles
    /// failed with nothing changed; the restore is idempotent, so even
    /// the unknown edges stay retry-safe.
    fn restore(&self, ctx: &ToolContext, entry: &Rewritable) -> ToolOutcome {
        // Confinement first (a refusal, not an effect): the snapshot's
        // path must still resolve inside THIS root.
        let Ok(resolved) = self.root.resolve(&entry.snapshot.path) else {
            return crate::files::escape();
        };
        // The workspace write lock, held from the restore through the
        // durable marker: same-path writes cannot interleave with it.
        let _write_guard = self.root.write_guard();
        let now = now_millis();
        let payload = format!("rewind {}", entry.operation.0);
        let transaction = match Transaction::open(
            self.ledger.as_ref(),
            &ctx.session,
            &ctx.agent,
            &arguments_hash(&payload),
            "builtin/rewind",
            None,
            now,
        ) {
            Ok(transaction) => transaction,
            Err(outcome) => return *outcome,
        };
        if let Err(outcome) = transaction.mark_dispatched() {
            return *outcome;
        }
        // The restore itself. `inline: None` means the file did NOT
        // exist: remove it rather than write an empty file over the
        // absence.
        let restored = match entry.snapshot.inline.as_deref() {
            None => match std::fs::remove_file(&resolved) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(error.to_string()),
            },
            Some(content) => replace_atomically(&resolved, content),
        };
        match restored {
            Ok(()) => {}
            Err(reason) => {
                let error = Error::Internal {
                    cause: Arc::new(std::io::Error::other(reason.clone())),
                };
                return transaction.settle_before_dispatch(
                    error,
                    format!(
                        "the restore failed, so the file may be unchanged \
                         ({reason})"
                    ),
                    "the restore-failure settlement could not be recorded",
                );
            }
        }
        if let Err(outcome) = transaction.settle(EffectStatus::Succeeded {
            receipt: Receipt {
                kind: "rewind".to_owned(),
                evidence: serde_json::json!({
                    "operation": entry.operation.0,
                    "path": entry.snapshot.path,
                }),
            },
        }) {
            return *outcome;
        }
        // The durable "already rewound" marker: appended after the
        // settlement so a refused settlement (the honest unknown) leaves
        // the operation retryable — the restore is idempotent, which is
        // exactly what makes that safe.
        let handle = match self.sessions.open(&ctx.session) {
            Ok(handle) => handle,
            Err(error) => {
                return invalid(&format!(
                    "the restore landed but the rewound marker could not be \
                     appended ({error}); a later rewind of this operation \
                     is not refused"
                ));
            }
        };
        if let Err(error) = handle.append(
            vec![SessionEventData::Rewound {
                operation: entry.operation.clone(),
            }],
            now_millis(),
        ) {
            return invalid(&format!(
                "the restore landed but the rewound marker could not be \
                 appended ({error}); a later rewind of this operation is \
                 not refused"
            ));
        }
        let state = match entry.snapshot.inline.as_deref() {
            None => "removed (the file did not exist before)".to_owned(),
            Some(content) => format!("restored to its prior {} bytes", content.len()),
        };
        ToolOutcome::Succeeded {
            value: serde_json::json!({
                "operation": entry.operation.0,
                "path": entry.snapshot.path,
            }),
            content: vec![ContentBlock::Text {
                text: format!(
                    "rewound {} on {} — {state}",
                    entry.operation.0, entry.snapshot.path,
                ),
            }],
            provenance: rewind_provenance(Some(entry.operation.clone())),
        }
    }
}
