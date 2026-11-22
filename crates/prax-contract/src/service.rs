//! Typed Cordis [`Service`] declarations (contract §2).
//!
//! Each marker ties a Prax service contract to its Cordis rendezvous name
//! under the [`PREFIX`] namespace. One selected implementation publishes each
//! single-provider service in the applicable realm; plugins must not publish
//! competing definitions of the same interface (§1). These are semantic
//! contracts, not claims about concrete crate or symbol names — concrete
//! implementations live in their plugins and are composed by the Host.
//!
//! # Naming
//!
//! `prax/<kebab-name>` mirrors the plugin ids documented in
//! `docs/plugins/`. A publication is valid only while its Cordis generation
//! and realm remain active; stale consumers fail with
//! [`StaleGeneration`](crate::error::Error::StaleGeneration) instead of
//! acting through a replacement.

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
/// (§3). Published by `llm-openai-provider`; consumed by the loop.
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
/// other (audit V-06).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ApprovalDeciderBridge;

/// The executor's pre-dispatch gate (`prax/policy-gate`): the
/// permission plugin publishes it; the tool executor consumes it so
/// EVERY dispatched call passes the policy boundary — not only the
/// tools that carry their own guard chain. Contract-owned so the
/// executor never depends on the policy plugin.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PolicyGateBridge;

/// Owner-scoped persistent Linux subprocess/PTY state (§6). Published by
/// `terminal-linux`; consumed by the shell tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Terminal;

/// The contract terminal seam (`prax/terminal-executor`): run one
/// command in an agent's shell context. The `terminal` plugin publishes
/// it over its concrete engine; plugins that run commands (the ACI
/// tools) consume it — never the shell crate itself (audit V-12).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TerminalExecutorBridge;

/// File read/write/edit/search with bounded payloads and explicit
/// permissions (§6). Published by `tool-files` or an internal provider seam.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Filesystem;

/// Mandatory preflight and typed OS enforcement proof (§6). Published by
/// `sandbox-linux`; consumed by terminal and the workflow engine. Absent
/// enforcement fails closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Sandbox;

/// Effective permission ceilings for principal, workspace, lineage, tool and
/// exact args (§6). Published by `permission-policy`; consumed by tools,
/// terminal, MCP, delegation and the gateway.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PermissionPolicy;

/// Durable exact-operation approval records, decided at most once (§6).
/// Published by the `approval` plugin; consumed by tools and the gateway.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Approval;

/// Session recovery and checkpoints: exclusive write lease and flush barrier
/// (§4). Published by `session-persistence-jsonl`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SessionPersistence;

/// Dispatch barriers and resume decisions for loop/executor/workflow (§4).
/// Published by `session-checkpoint-policy`.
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

/// Scoped read/lookup tools over MCP resources with bounded instructions
/// (§7). Published by `mcp-resources`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct McpResources;

/// Stable child activations with cancellation and correlated terminal
/// results (§7). Published by `subagents`; consumed by tool-subagent,
/// subagent control, and workflow.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SubagentManager;

/// One active selected engine per required realm, orchestrating child
/// activations only (§7). Published by `workflow-engine-linux` through the
/// `workflow` plugin.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WorkflowEngine;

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

impl Service for Terminal {
    const NAME: &'static str = "prax/terminal";
}

impl Service for TerminalExecutorBridge {
    const NAME: &'static str = "prax/terminal-executor";
}

impl Service for Filesystem {
    const NAME: &'static str = "prax/filesystem";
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

impl Service for McpResources {
    const NAME: &'static str = "prax/mcp-resources";
}

impl Service for SubagentManager {
    const NAME: &'static str = "prax/subagent-manager";
}

impl Service for WorkflowEngine {
    const NAME: &'static str = "prax/workflow-engine";
}

/// Service names of the §2 core catalogue, for host-side profile validation.
/// Extension plugins may declare their own names; this list is the required
/// core set the Host must be able to resolve providers for.
pub const KNOWN_SERVICES: &[&str] = &[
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
    Terminal::NAME,
    TerminalExecutorBridge::NAME,
    Filesystem::NAME,
    Sandbox::NAME,
    PermissionPolicy::NAME,
    Approval::NAME,
    SessionPersistence::NAME,
    CheckpointPolicy::NAME,
    FrontendGateway::NAME,
    McpManager::NAME,
    McpResources::NAME,
    SubagentManager::NAME,
    WorkflowEngine::NAME,
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_names_live_in_the_prax_namespace() {
        assert_eq!(KNOWN_SERVICES.len(), 23, "catalogue drift vs docs §2");
        for name in KNOWN_SERVICES {
            assert!(
                name.starts_with(PREFIX),
                "{name} is outside the {PREFIX} namespace"
            );
        }
        let mut sorted = KNOWN_SERVICES.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(
            sorted.len(),
            KNOWN_SERVICES.len(),
            "duplicate service names"
        );
    }
}
