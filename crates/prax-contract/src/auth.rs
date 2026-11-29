//! Caller identity and admission vocabulary (contract §1).

// ---------------------------------------------------------------------------
// GROUP — CALLER & ADMISSION
//
// Function: the outer edge of the system (the gateway): who is asking
// (`PrincipalId`), which resources the command may touch (`WorkspaceId`),
// and whether this exact ask has arrived before (`CommandId`, the
// idempotency key).
//
// Situation: a user hits "send" in the frontend. The request crosses a
// flaky network, times out client-side, and the frontend retries — two
// identical "do this" messages arrive at the gateway.
//
// Mechanism:
// 1. The gateway authenticates the connection and mints `PrincipalId`
//    (who is asking). Every command re-checks it; access is never
//    inferred from which plugin realm forwarded the message.
// 2. The command carries its `WorkspaceId` — the only set of resources it
//    may touch. Being able to *see* a workspace is not permission to act
//    in it (that is a policy decision, bound per operation by an
//    `ApprovalId` — see the approval module).
// 3. Admission mints a `CommandId`, unique per principal + target +
//    action. First arrival: recorded, executed. The retry carries the
//    same CommandId, is recognized as a duplicate, and starts nothing.
// ---------------------------------------------------------------------------

/// Authorized caller of a command. Access is checked on every command and
/// effect, never inferred from the principal's identity.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct PrincipalId(
    /// Opaque principal name issued by the gateway's authentication layer.
    pub String,
);

/// Workspace whose resources a command may touch. Scope visibility is not
/// authorization.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct WorkspaceId(
    /// Opaque workspace name.
    pub String,
);

/// Idempotency key of one external command. Unique per authenticated
/// principal + target + action, with a bounded retention policy.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct CommandId(
    /// Opaque command key minted by the admission layer.
    pub String,
);
