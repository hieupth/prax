//! Typed Cordis [`Service`] declarations (contract §2).
//!
//! Each marker ties a Prax service contract to its Cordis rendezvous name
//! under the [`PREFIX`] namespace. One selected implementation publishes each
//! single-provider service in the applicable realm; plugins must not publish
//! competing definitions of the same interface (§1). These are semantic
//! contracts, not claims about concrete crate or symbol names — concrete
//! implementations live in their plugins and are composed by the
//! composition root.
//!
//! # Naming
//!
//! `prax/<kebab-name>` mirrors the plugin ids documented in
//! `docs/plugins/`. A publication is valid only while its Cordis generation
//! and realm remain active; stale consumers fail with
//! [`StaleGeneration`](crate::error::Error::StaleGeneration) instead of
//! acting through a replacement.
//!

use cordis_core::Service;

/// Namespace prefix of every Prax service contract name.
pub const PREFIX: &str = "prax";

/// Registry of live agents: create/resume, inbox admission, scoped cancel,
/// live agent handles. Published by the `agent-registry` plugin; consumed by
/// the gateway and subagents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AgentRegistry;

/// One reversible factory lease binding a driver implementation into the
/// registry; retired by owner generation. Published by
/// `durable-react-agent-loop`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AgentDriverFactory;

/// Sole owner of ordered session facts and their model-facing projection
/// (§4). Published by the `session` plugin; consumed by the loop,
/// persistence, approval, and child/workflow records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SessionStore;

/// Pure per-step system prompt assembly and tool schema admission.
/// Published by the `system-prompt` plugin; consumed by the loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SystemPrompt;

/// Tool schema registration leases, guarded invocation, and generation-owned
/// registrations (§5). Published by the `tools` plugin. The registry does
/// not require the executor — no cycle (§2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ToolRegistry;

/// Guarded dispatch and ordered settlement of tool batches (§5). Published
/// by `tool-executor-native`; consumed by the loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ToolExecutor;

/// Normalized streaming and assembled results from one provider route
/// (§3). Published by `llm-openai-provider` beside
/// [`ModelClient`]; no core consumer resolves it yet — the loop reads
/// the model through the [`ModelClient`] seam. Kept as an
/// informational publication: operators and diagnostics tools can
/// resolve the provider service by name without a compile-time
/// dependency on the provider plugin.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Llm;

/// The per-turn model seam (`prax/model-client`): the agent loop's
/// ONLY view of a provider. The LLM plugin publishes it over the same
/// routes it publishes `prax/llm`; a different provider crate can
/// publish its own under the same name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ModelClient;

/// The `ask` verdict bridge (`prax/approval-decider`): whoever can
/// route a pending approval to a human publishes this slot; the bash
/// tool consumes it. Contract-owned so neither side depends on the
/// other.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ApprovalDeciderBridge;

/// The executor's pre-dispatch gate (`prax/policy-gate`): the
/// permission plugin publishes it; the tool executor consumes it so
/// EVERY dispatched call passes the policy boundary — not only the
/// tools that carry their own guard chain. Contract-owned so the
/// executor never depends on the policy plugin.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PolicyGateBridge;

/// The contract terminal seam (`prax/terminal-executor`): run one
/// command in an agent's shell context. The `terminal` plugin publishes
/// it over its concrete engine; the built-in command tool consumes it —
/// never the shell crate itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TerminalExecutorBridge;

/// The background-registry seam (`prax/background-registry`): tracked
/// long-running shell tasks — spawn with a task id, read status and
/// output tail, kill the group. The `terminal` plugin publishes it
/// beside the terminal-executor seam; the built-in command tools
/// consume it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct BackgroundRegistryBridge;

/// Mandatory preflight and typed OS enforcement proof (§6). The name of
/// the `sandbox-linux` publication — the
/// [`crate::sandbox::SandboxPreflightSlot`] alone (the engine is an
/// implementation detail; absent enforcement fails closed).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Sandbox;

/// Effective permission ceilings for principal, workspace, lineage, tool and
/// exact args (§6). The name of the `permission-policy` publication, which
/// stays CONCRETE by exception: the host's mode switch resolves the live
/// policy handle under this name, so the verdict-policy seam keeps its own
/// [`VerdictPolicyBridge`] row beside it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PermissionPolicy;

/// Durable exact-operation approval records, decided at most once (§6).
/// The name of the `approval` plugin's publication — which since the seam
/// collapse is the [`crate::approval::ApprovalLedgerSlot`] alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Approval;

/// Session recovery and checkpoints: exclusive write lease and flush barrier
/// (§4). Published by `session-persistence-jsonl`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SessionPersistence;

/// The effect-transaction rules (§4): durable intent, dispatch barrier,
/// one settlement. The name of the checkpoint plugin's publication —
/// the [`crate::ledger::EffectLedgerSlot`] alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CheckpointPolicy;

/// Authenticated, workspace-authorized gateway operations for external
/// clients (§8). Published by `server-gateway`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FrontendGateway;

/// MCP connection lifecycle over trusted config (§7). Published by
/// `mcp-manager`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct McpManager;

/// Stable child activations with cancellation and correlated terminal
/// results (§7). Published by `subagents`; consumed by tool-subagent,
/// subagent control, and workflow.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SubagentManager;

/// The verdict-policy seam (`prax/verdict-policy`): decide, seal, and
/// recheck the decision a self-gated tool runs its own guard chain on.
/// The permission plugin publishes the [`crate::tool::VerdictPolicySlot`]
/// under this name. It keeps a row of its own — the one seam that did
/// NOT collapse into its plugin's legacy name — because that legacy name
/// (`prax/permission-policy`) must keep carrying the concrete live
/// policy handle the host's mode switch resolves. Contract-owned so the
/// tool never depends on the policy plugin.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct VerdictPolicyBridge;

/// The compactor seam (`prax/compactor`): decide whether a session
/// crossed the threshold, and compact it now. The `compaction` plugin
/// publishes it; the gateway consumes it optionally (post-turn
/// maintenance, never fatal), so no posture requires it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Compactor;

impl Service for AgentRegistry {
    const NAME: &'static str = "prax/agent-registry";
}

impl Service for AgentDriverFactory {
    const NAME: &'static str = "prax/agent-driver-factory";
}

impl Service for SessionStore {
    const NAME: &'static str = "prax/session-store";
}

impl Service for SystemPrompt {
    const NAME: &'static str = "prax/system-prompt";
}

impl Service for ToolRegistry {
    const NAME: &'static str = "prax/tool-registry";
}

impl Service for ToolExecutor {
    const NAME: &'static str = "prax/tool-executor";
}

impl Service for Llm {
    const NAME: &'static str = "prax/llm";
}

impl Service for ModelClient {
    const NAME: &'static str = "prax/model-client";
}

impl Service for ApprovalDeciderBridge {
    const NAME: &'static str = "prax/approval-decider";
}

impl Service for PolicyGateBridge {
    const NAME: &'static str = "prax/policy-gate";
}

impl Service for TerminalExecutorBridge {
    const NAME: &'static str = "prax/terminal-executor";
}

impl Service for Sandbox {
    const NAME: &'static str = "prax/sandbox";
}

impl Service for PermissionPolicy {
    const NAME: &'static str = "prax/permission-policy";
}

impl Service for Approval {
    const NAME: &'static str = "prax/approval";
}

impl Service for SessionPersistence {
    const NAME: &'static str = "prax/session-persistence";
}

impl Service for CheckpointPolicy {
    const NAME: &'static str = "prax/checkpoint-policy";
}

impl Service for FrontendGateway {
    const NAME: &'static str = "prax/frontend-gateway";
}

impl Service for McpManager {
    const NAME: &'static str = "prax/mcp-manager";
}

impl Service for SubagentManager {
    const NAME: &'static str = "prax/subagent-manager";
}

impl Service for VerdictPolicyBridge {
    const NAME: &'static str = "prax/verdict-policy";
}

impl Service for BackgroundRegistryBridge {
    const NAME: &'static str = "prax/background-registry";
}

impl Service for Compactor {
    const NAME: &'static str = "prax/compactor";
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The markers are the typed API the runtime resolutions key on:
    /// every name stays in the `prax/` namespace and no two markers
    /// share a rendezvous name.
    #[test]
    fn service_names_live_in_the_prax_namespace() {
        let names = [
            AgentRegistry::NAME,
            AgentDriverFactory::NAME,
            SessionStore::NAME,
            SystemPrompt::NAME,
            ToolRegistry::NAME,
            ToolExecutor::NAME,
            Llm::NAME,
            ModelClient::NAME,
            ApprovalDeciderBridge::NAME,
            PolicyGateBridge::NAME,
            TerminalExecutorBridge::NAME,
            BackgroundRegistryBridge::NAME,
            Sandbox::NAME,
            PermissionPolicy::NAME,
            Approval::NAME,
            SessionPersistence::NAME,
            CheckpointPolicy::NAME,
            FrontendGateway::NAME,
            McpManager::NAME,
            SubagentManager::NAME,
            VerdictPolicyBridge::NAME,
            Compactor::NAME,
        ];
        assert_eq!(names.len(), 22, "the §2 core marker count");
        for name in names {
            assert!(
                name.starts_with(PREFIX),
                "{name} is outside the {PREFIX} namespace"
            );
        }
        let mut sorted = names.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), names.len(), "duplicate service names");
    }
}
