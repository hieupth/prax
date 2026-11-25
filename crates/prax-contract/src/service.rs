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
//!
//! # The catalogue
//!
//! [`CATALOGUE`] is the single source of truth for the §2 core service
//! names. A name is written exactly once — in its marker's `Service::NAME`
//! impl — and every derived list projects from the table: [`KNOWN_SERVICES`]
//! (what profile validation accepts), [`required_for_posture`] (what the
//! boot transaction requires per posture), and, in the composition root,
//! the readiness-probe and provider-selection lists. Hand-maintained
//! parallel lists drifted before (a readiness-probe gap booted green and
//! surfaced later as a tool-mount failure); the table plus its drift tests
//! are the guard.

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

/// The contract terminal seam (`prax/terminal-executor`): run one
/// command in an agent's shell context. The `terminal` plugin publishes
/// it over its concrete engine; the built-in command tool consumes it —
/// never the shell crate itself (audit V-12).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TerminalExecutorBridge;

/// The background-registry seam (`prax/background-registry`): tracked
/// long-running shell tasks — spawn with a task id, read status and
/// output tail, kill the group. The `terminal` plugin publishes it
/// beside the terminal-executor seam; the built-in command tools
/// consume it (audit V-12 pattern).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct BackgroundRegistryBridge;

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

/// Stable child activations with cancellation and correlated terminal
/// results (§7). Published by `subagents`; consumed by tool-subagent,
/// subagent control, and workflow.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SubagentManager;

/// The verdict-policy seam (`prax/verdict-policy`): decide, seal, and
/// recheck the decision a self-gated tool runs its own guard chain on.
/// The permission plugin publishes it beside its concrete service; the
/// built-in command tool consumes it. Contract-owned so the tool never
/// depends on the policy plugin.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct VerdictPolicyBridge;

/// The child-ceiling seam (`prax/child-ceiling`): the delegation
/// ceiling — the effective verdict for admitting a child at one tool.
/// The permission plugin publishes it beside its concrete service; the
/// composition root wires it as the orchestration ceiling at boot.
/// Contract-owned so the orchestration crate never depends on the
/// policy plugin.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ChildCeilingBridge;

/// The approval-ledger seam (`prax/approval-ledger`): durable approval
/// records — request, decide at most once, dispatch-time recheck. The
/// approval plugin publishes it beside its concrete service; the asking
/// tool consumes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ApprovalLedgerBridge;

/// The effect-ledger seam (`prax/effect-ledger`): the intent → dispatch →
/// settlement transaction every external effect settles through. The
/// checkpoint-policy plugin publishes it beside its concrete service;
/// the effectful built-in tools consume it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct EffectLedgerBridge;

/// The sandbox-preflight seam (`prax/sandbox-preflight`): the preflight
/// answer for one command, or its refusal. The sandbox plugin publishes
/// it beside its concrete service; the command tool consumes it
/// optionally and states its absence when nothing is mounted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SandboxPreflightBridge;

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

impl Service for ChildCeilingBridge {
    const NAME: &'static str = "prax/child-ceiling";
}

impl Service for BackgroundRegistryBridge {
    const NAME: &'static str = "prax/background-registry";
}

impl Service for ApprovalLedgerBridge {
    const NAME: &'static str = "prax/approval-ledger";
}

impl Service for EffectLedgerBridge {
    const NAME: &'static str = "prax/effect-ledger";
}

impl Service for SandboxPreflightBridge {
    const NAME: &'static str = "prax/sandbox-preflight";
}

impl Service for Compactor {
    const NAME: &'static str = "prax/compactor";
}

// ---------------------------------------------------------------------------
// The catalogue — one table, every derived list (contract §2)
//
// The markers above are the typed API; this table is their data projection.
// One row per §2 service: the rendezvous name, the kind it names, and what
// the boot transaction requires. Every boot-side list — `KNOWN_SERVICES`,
// `required_for_posture`, and the composition root's probe and selection
// lists — derives from this table, never re-lists a name.
// ---------------------------------------------------------------------------

/// The data projection of a §2 service kind: which typed marker a
/// catalogue name belongs to. One variant per marker;
/// [`ServiceName::name`] carries the marker's rendezvous name as data, so
/// a const table can be keyed by kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ServiceName {
    /// The [`AgentRegistry`] marker.
    AgentRegistry,
    /// The [`AgentDriverFactory`] marker.
    AgentDriverFactory,
    /// The [`SessionStore`] marker.
    SessionStore,
    /// The [`SystemPrompt`] marker.
    SystemPrompt,
    /// The [`ToolRegistry`] marker.
    ToolRegistry,
    /// The [`ToolExecutor`] marker.
    ToolExecutor,
    /// The [`Llm`] marker.
    Llm,
    /// The [`ModelClient`] marker.
    ModelClient,
    /// The [`ApprovalDeciderBridge`] marker.
    ApprovalDeciderBridge,
    /// The [`PolicyGateBridge`] marker.
    PolicyGateBridge,
    /// The [`TerminalExecutorBridge`] marker.
    TerminalExecutorBridge,
    /// The [`BackgroundRegistryBridge`] marker.
    BackgroundRegistryBridge,
    /// The [`Sandbox`] marker.
    Sandbox,
    /// The [`PermissionPolicy`] marker.
    PermissionPolicy,
    /// The [`Approval`] marker.
    Approval,
    /// The [`SessionPersistence`] marker.
    SessionPersistence,
    /// The [`CheckpointPolicy`] marker.
    CheckpointPolicy,
    /// The [`FrontendGateway`] marker.
    FrontendGateway,
    /// The [`McpManager`] marker.
    McpManager,
    /// The [`SubagentManager`] marker.
    SubagentManager,
    /// The [`VerdictPolicyBridge`] marker.
    VerdictPolicyBridge,
    /// The [`ChildCeilingBridge`] marker.
    ChildCeilingBridge,
    /// The [`ApprovalLedgerBridge`] marker.
    ApprovalLedgerBridge,
    /// The [`EffectLedgerBridge`] marker.
    EffectLedgerBridge,
    /// The [`SandboxPreflightBridge`] marker.
    SandboxPreflightBridge,
    /// The [`Compactor`] marker.
    Compactor,
}

impl ServiceName {
    /// The kind's rendezvous name, read from its marker — the one place
    /// each name is written.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::AgentRegistry => AgentRegistry::NAME,
            Self::AgentDriverFactory => AgentDriverFactory::NAME,
            Self::SessionStore => SessionStore::NAME,
            Self::SystemPrompt => SystemPrompt::NAME,
            Self::ToolRegistry => ToolRegistry::NAME,
            Self::ToolExecutor => ToolExecutor::NAME,
            Self::Llm => Llm::NAME,
            Self::ModelClient => ModelClient::NAME,
            Self::ApprovalDeciderBridge => ApprovalDeciderBridge::NAME,
            Self::PolicyGateBridge => PolicyGateBridge::NAME,
            Self::TerminalExecutorBridge => TerminalExecutorBridge::NAME,
            Self::BackgroundRegistryBridge => BackgroundRegistryBridge::NAME,
            Self::Sandbox => Sandbox::NAME,
            Self::PermissionPolicy => PermissionPolicy::NAME,
            Self::Approval => Approval::NAME,
            Self::SessionPersistence => SessionPersistence::NAME,
            Self::CheckpointPolicy => CheckpointPolicy::NAME,
            Self::FrontendGateway => FrontendGateway::NAME,
            Self::McpManager => McpManager::NAME,
            Self::SubagentManager => SubagentManager::NAME,
            Self::VerdictPolicyBridge => VerdictPolicyBridge::NAME,
            Self::ChildCeilingBridge => ChildCeilingBridge::NAME,
            Self::ApprovalLedgerBridge => ApprovalLedgerBridge::NAME,
            Self::EffectLedgerBridge => EffectLedgerBridge::NAME,
            Self::SandboxPreflightBridge => SandboxPreflightBridge::NAME,
            Self::Compactor => Compactor::NAME,
        }
    }
}

/// What the boot transaction requires of a catalogue service.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum BootStage {
    /// The boot fails unless a provider resolves — in every posture.
    Always,
    /// The boot fails unless a provider resolves — serve posture only:
    /// the gateway pair, for which no headless boot registers a provider.
    ServeOnly,
    /// Not required by the boot transaction: published by post-boot
    /// mounting or resolved by name on demand. Part of the validated
    /// catalogue, never of the boot requirement.
    PostBoot,
}

/// One row of the §2 catalogue: the rendezvous name, the kind it names,
/// and what the boot transaction requires of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CatalogueEntry {
    /// Cordis rendezvous name (`prax/…`) — the kind's marker `NAME`.
    pub name: &'static str,
    /// The service kind this name is the rendezvous for.
    pub kind: ServiceName,
    /// What the boot transaction requires of the service.
    pub stage: BootStage,
}

impl CatalogueEntry {
    /// A row whose name derives from the kind: a name is never written
    /// twice.
    const fn new(kind: ServiceName, stage: BootStage) -> Self {
        Self {
            name: kind.name(),
            kind,
            stage,
        }
    }
}

/// Row count of the catalogue, pinned to the table type.
const CATALOGUE_LEN: usize = CATALOGUE.len();

/// The §2 core catalogue: the single source of truth for Prax service
/// names. [`KNOWN_SERVICES`], [`required_for_posture`], and every
/// boot-side list in the composition root project from this table.
/// Extension plugins may declare their own names; the catalogue is the
/// required core set the Host's profile validation accepts.
pub const CATALOGUE: [CatalogueEntry; 26] = [
    CatalogueEntry::new(ServiceName::AgentRegistry, BootStage::Always),
    CatalogueEntry::new(ServiceName::AgentDriverFactory, BootStage::Always),
    CatalogueEntry::new(ServiceName::SessionStore, BootStage::Always),
    CatalogueEntry::new(ServiceName::SystemPrompt, BootStage::Always),
    CatalogueEntry::new(ServiceName::ToolRegistry, BootStage::Always),
    CatalogueEntry::new(ServiceName::ToolExecutor, BootStage::Always),
    // `prax/llm` is published beside the model seam but resolved by
    // nothing yet: informational, never boot-required.
    CatalogueEntry::new(ServiceName::Llm, BootStage::PostBoot),
    CatalogueEntry::new(ServiceName::ModelClient, BootStage::Always),
    CatalogueEntry::new(ServiceName::ApprovalDeciderBridge, BootStage::ServeOnly),
    CatalogueEntry::new(ServiceName::PolicyGateBridge, BootStage::PostBoot),
    CatalogueEntry::new(ServiceName::TerminalExecutorBridge, BootStage::Always),
    // Published by the terminal plugin beside the executor seam,
    // consumed post-boot by the built-in command tools: like the other
    // execute-time seams, never boot-required.
    CatalogueEntry::new(ServiceName::BackgroundRegistryBridge, BootStage::PostBoot),
    CatalogueEntry::new(ServiceName::Sandbox, BootStage::Always),
    CatalogueEntry::new(ServiceName::PermissionPolicy, BootStage::Always),
    CatalogueEntry::new(ServiceName::Approval, BootStage::Always),
    CatalogueEntry::new(ServiceName::SessionPersistence, BootStage::Always),
    CatalogueEntry::new(ServiceName::CheckpointPolicy, BootStage::Always),
    CatalogueEntry::new(ServiceName::FrontendGateway, BootStage::ServeOnly),
    CatalogueEntry::new(ServiceName::McpManager, BootStage::Always),
    CatalogueEntry::new(ServiceName::SubagentManager, BootStage::PostBoot),
    CatalogueEntry::new(ServiceName::VerdictPolicyBridge, BootStage::PostBoot),
    // Unlike the execute-time seams above, the delegation ceiling is
    // consumed at BOOT time: the composition root wires it into the
    // orchestration plugin, and a boot without it is refused.
    CatalogueEntry::new(ServiceName::ChildCeilingBridge, BootStage::Always),
    CatalogueEntry::new(ServiceName::ApprovalLedgerBridge, BootStage::PostBoot),
    CatalogueEntry::new(ServiceName::EffectLedgerBridge, BootStage::PostBoot),
    CatalogueEntry::new(ServiceName::SandboxPreflightBridge, BootStage::PostBoot),
    CatalogueEntry::new(ServiceName::Compactor, BootStage::PostBoot),
];

/// All catalogue names, in catalogue order.
const fn catalogue_names() -> [&'static str; CATALOGUE_LEN] {
    let mut names = [""; CATALOGUE_LEN];
    let mut index = 0;
    while index < CATALOGUE_LEN {
        names[index] = CATALOGUE[index].name;
        index += 1;
    }
    names
}

/// Count of rows required at boot in the headless posture: every
/// `Always` row.
const fn headless_required_len() -> usize {
    let mut count = 0;
    let mut index = 0;
    while index < CATALOGUE_LEN {
        if matches!(CATALOGUE[index].stage, BootStage::Always) {
            count += 1;
        }
        index += 1;
    }
    count
}

/// The boot-required names in the headless posture, in catalogue order.
const fn headless_required_names() -> [&'static str; headless_required_len()] {
    let mut names = [""; headless_required_len()];
    let mut index = 0;
    let mut filled = 0;
    while index < CATALOGUE_LEN {
        let entry = &CATALOGUE[index];
        if matches!(entry.stage, BootStage::Always) {
            names[filled] = entry.name;
            filled += 1;
        }
        index += 1;
    }
    assert!(
        filled == names.len(),
        "headless projection out of step with its count"
    );
    names
}

/// Count of rows required at boot in the serve posture: every `Always`
/// row plus the gateway pair.
const fn serve_required_len() -> usize {
    let mut count = 0;
    let mut index = 0;
    while index < CATALOGUE_LEN {
        if !matches!(CATALOGUE[index].stage, BootStage::PostBoot) {
            count += 1;
        }
        index += 1;
    }
    count
}

/// The boot-required names in the serve posture, in catalogue order.
const fn serve_required_names() -> [&'static str; serve_required_len()] {
    let mut names = [""; serve_required_len()];
    let mut index = 0;
    let mut filled = 0;
    while index < CATALOGUE_LEN {
        let entry = &CATALOGUE[index];
        if !matches!(entry.stage, BootStage::PostBoot) {
            names[filled] = entry.name;
            filled += 1;
        }
        index += 1;
    }
    assert!(
        filled == names.len(),
        "serve projection out of step with its count"
    );
    names
}

/// Boot-required names in the headless posture (no gateway).
static HEADLESS_REQUIRED: [&str; headless_required_len()] = headless_required_names();

/// Boot-required names in the serve posture (gateway up): the headless
/// set plus the gateway pair.
static SERVE_REQUIRED: [&str; serve_required_len()] = serve_required_names();

/// The projected catalogue names, in catalogue order — the set of §2 core
/// names the Host's profile validation accepts for a selection.
/// Boot-required is a subset of this; see [`required_for_posture`].
pub const KNOWN_SERVICES: &[&str] = &catalogue_names();

/// The services the Host's boot transaction must resolve providers for,
/// per posture: `permissive` is the headless posture; the serve posture
/// adds the gateway pair (`frontend-gateway`, `approval-decider`). The
/// readiness probe set is the same projection — the composition root
/// probes exactly what this returns, and its drift test pins that.
/// Catalogue-ordered.
#[expect(
    clippy::fn_params_excessive_bools,
    reason = "the approved catalogue helper takes the posture flag directly"
)]
#[must_use]
pub const fn required_for_posture(permissive: bool) -> &'static [&'static str] {
    if permissive {
        &HEADLESS_REQUIRED
    } else {
        &SERVE_REQUIRED
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_names_live_in_the_prax_namespace() {
        assert_eq!(KNOWN_SERVICES.len(), 26, "catalogue drift vs docs §2");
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

    #[test]
    fn catalogue_rows_cover_every_kind_exactly_once() {
        // Kind→row bijection: each catalogue row carries its kind's
        // marker name (a name is never written twice), and each kind has
        // exactly one row — a marker added to the vocabulary without a
        // row would have no projection carrying it.
        for kind in [
            ServiceName::AgentRegistry,
            ServiceName::AgentDriverFactory,
            ServiceName::SessionStore,
            ServiceName::SystemPrompt,
            ServiceName::ToolRegistry,
            ServiceName::ToolExecutor,
            ServiceName::Llm,
            ServiceName::ModelClient,
            ServiceName::ApprovalDeciderBridge,
            ServiceName::PolicyGateBridge,
            ServiceName::TerminalExecutorBridge,
            ServiceName::BackgroundRegistryBridge,
            ServiceName::Sandbox,
            ServiceName::PermissionPolicy,
            ServiceName::Approval,
            ServiceName::SessionPersistence,
            ServiceName::CheckpointPolicy,
            ServiceName::FrontendGateway,
            ServiceName::McpManager,
            ServiceName::SubagentManager,
            ServiceName::VerdictPolicyBridge,
            ServiceName::ChildCeilingBridge,
            ServiceName::ApprovalLedgerBridge,
            ServiceName::EffectLedgerBridge,
            ServiceName::SandboxPreflightBridge,
            ServiceName::Compactor,
        ] {
            let rows: Vec<_> = CATALOGUE
                .iter()
                .filter(|entry| entry.kind == kind)
                .collect();
            assert_eq!(
                rows.len(),
                1,
                "kind {kind:?} must have exactly one catalogue row"
            );
            assert_eq!(
                rows[0].name,
                kind.name(),
                "row name must be the kind's marker name"
            );
        }
    }

    #[test]
    fn required_postures_project_the_boot_stages() {
        let headless = required_for_posture(true);
        let serve = required_for_posture(false);

        // Serve adds exactly the gateway pair; headless never requires
        // it — no headless boot registers a provider for it.
        assert!(
            !headless.contains(&FrontendGateway::NAME),
            "headless boots do not require the gateway"
        );
        assert!(
            !headless.contains(&ApprovalDeciderBridge::NAME),
            "headless boots do not require the ask decider"
        );
        assert!(
            serve.contains(&FrontendGateway::NAME) && serve.contains(&ApprovalDeciderBridge::NAME),
            "serve boots require the gateway pair"
        );
        assert_eq!(
            serve.len(),
            headless.len() + 2,
            "serve adds exactly the gateway pair"
        );

        // Post-boot services never gate a boot: the built-in tools'
        // seams ride beside the concrete services their plugins already
        // publish, so the boot requires only those; the compactor is
        // optional for its one consumer (the gateway), and `prax/llm`
        // is informational (published beside the model seam, resolved
        // by nothing yet) in every posture.
        for name in [
            Llm::NAME,
            PolicyGateBridge::NAME,
            SubagentManager::NAME,
            VerdictPolicyBridge::NAME,
            ApprovalLedgerBridge::NAME,
            EffectLedgerBridge::NAME,
            SandboxPreflightBridge::NAME,
            BackgroundRegistryBridge::NAME,
            Compactor::NAME,
        ] {
            assert!(!headless.contains(&name), "{name} is not boot-required");
            assert!(!serve.contains(&name), "{name} is not boot-required");
        }

        // Both projections stay inside the catalogue.
        for name in headless.iter().chain(serve.iter()) {
            assert!(
                CATALOGUE.iter().any(|entry| entry.name == *name),
                "required name {name} is not a catalogue row"
            );
        }
    }

    /// Evidence registry for the over-contracting verdict that is still
    /// pending (round-3 ledger): for every catalogue row, either a real
    /// publisher (the plugin key that publishes it, per the composition
    /// root's profile) or a documented consumer that resolves it. A row
    /// whose evidence is removed must re-justify itself here or leave
    /// the catalogue — the next collapse is driven by this table.
    const ROW_EVIDENCE: [(&str, &str); 26] = [
        (
            "prax/agent-registry",
            "publisher: agent-registry plugin (boot selection); gateway + subagents resolve",
        ),
        (
            "prax/agent-driver-factory",
            "publisher: agent-loop plugin (boot selection); orchestration resolves",
        ),
        (
            "prax/session-store",
            "publisher: session plugin (boot selection); loop + persistence resolve",
        ),
        (
            "prax/system-prompt",
            "publisher: system-prompt plugin (boot selection); loop resolves",
        ),
        (
            "prax/tool-registry",
            "publisher: tools plugin (boot selection); executor + built-ins resolve",
        ),
        (
            "prax/tool-executor",
            "publisher: tool-executor plugin (boot selection); loop resolves",
        ),
        (
            "prax/llm",
            "publisher: llm plugin (boot selection); informational — no core resolver yet",
        ),
        (
            "prax/model-client",
            "publisher: llm plugin (boot selection); the loop's only provider seam",
        ),
        (
            "prax/approval-decider",
            "publisher: gateway plugin (serve posture); the bash tool resolves",
        ),
        (
            "prax/policy-gate",
            "publisher: permission plugin, beside its concrete service; executor resolves",
        ),
        (
            "prax/terminal-executor",
            "publisher: terminal plugin (boot selection); the run tool resolves",
        ),
        (
            "prax/background-registry",
            "publisher: terminal plugin, beside the executor seam; run + task_output tools resolve",
        ),
        (
            "prax/sandbox",
            "publisher: sandbox plugin (boot selection); enforcement proof for consumers",
        ),
        (
            "prax/permission-policy",
            "publisher: permission-policy plugin (boot selection); tools + gateway resolve",
        ),
        (
            "prax/approval",
            "publisher: approval plugin (boot selection); tools + gateway resolve",
        ),
        (
            "prax/session-persistence",
            "publisher: persistence plugin (boot selection); flush barrier for consumers",
        ),
        (
            "prax/checkpoint-policy",
            "publisher: checkpoint-policy plugin (boot selection); resume decisions",
        ),
        (
            "prax/frontend-gateway",
            "publisher: gateway plugin (serve posture); external clients",
        ),
        (
            "prax/mcp-manager",
            "publisher: mcp-manager plugin (boot selection); MCP lifecycle",
        ),
        (
            "prax/subagent-manager",
            "publisher: orchestration plugin (post-boot); control tools resolve",
        ),
        (
            "prax/verdict-policy",
            "publisher: permission plugin, beside its concrete service; command tool resolves",
        ),
        (
            "prax/child-ceiling",
            "publisher: permission plugin, beside its concrete service; the composition root wires it as the delegation ceiling",
        ),
        (
            "prax/approval-ledger",
            "publisher: approval plugin, beside its concrete service; asking tool resolves",
        ),
        (
            "prax/effect-ledger",
            "publisher: checkpoint-policy plugin, beside its concrete service; effectful tools resolve",
        ),
        (
            "prax/sandbox-preflight",
            "publisher: sandbox plugin, beside its concrete service; command tool resolves",
        ),
        (
            "prax/compactor",
            "publisher: compaction plugin (gateway posture); gateway resolves optionally",
        ),
    ];

    #[test]
    fn every_catalogue_row_carries_publisher_or_consumer_evidence() {
        for entry in CATALOGUE {
            let evidence = ROW_EVIDENCE
                .iter()
                .find(|(name, _)| *name == entry.name)
                .unwrap_or_else(|| {
                    panic!(
                        "catalogue row {} has no publisher/consumer evidence entry",
                        entry.name
                    )
                });
            assert!(
                evidence.1.starts_with("publisher:") || evidence.1.starts_with("consumer:"),
                "evidence for {} must name a publisher or a consumer",
                entry.name
            );
        }
        // No stale evidence: every entry names a live catalogue row.
        for (name, _) in ROW_EVIDENCE {
            assert!(
                CATALOGUE.iter().any(|entry| entry.name == name),
                "stale evidence for {name}: the row left the catalogue"
            );
        }
    }
}
