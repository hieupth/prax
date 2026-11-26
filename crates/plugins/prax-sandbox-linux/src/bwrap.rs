//! The bubblewrap engine: real OS-level confinement, beside the
//! honest-unconfined M1 engine.
//!
//! # What this module is
//!
//! The smallest REAL step past M1's honest-unconfined posture: when the
//! operator selects `bwrap` mode, commands stop being merely CLAIMED
//! unconfined and run inside a bubblewrap (bwrap) mount + PID + IPC
//! namespace — the filesystem is read-only except the workspace root
//! and the data dir, the device tree is a fresh minimal `/dev`
//! (standard device nodes only — never the host's writable `/dev`,
//! `/dev/shm` included), `/tmp` is a private tmpfs, and the process,
//! IPC, and (unless opted in) network namespaces are unshared. The
//! refusal rules do not change: a machine without the bwrap binary
//! refuses to select the engine — at boot, at plugin prepare, and at
//! every preflight — instead of confining nothing while saying it does.
//!
//! # How enforcement reaches execution
//!
//! The landed seams carry exactly one thing to compose: the command
//! string. [`BwrapSandboxService`] builds ONE argv ([`bwrap_argv`])
//! that both the preflight evidence and the execution path carry, so
//! the receipt can never claim a confinement the executor is not
//! applying:
//!
//! - the sandbox seam (`SandboxPreflight::preflight_command`) returns
//!   an `enforced: true` report whose evidence names the engine, the
//!   mode, and the argv — the ledger receipt an operator audits is
//!   that evidence, stamped by the landed `builtin/run` consumption;
//! - the terminal seam (`BwrapExecutor`, a [`TerminalExecutor`]
//!   wrapper) rewrites every command into
//!   `<argv> -- bash -c '<command>'` before the real executor spawns
//!   it. The boot wires this wrapper over the shell engine's
//!   publication when `bwrap` mode is selected (composition root
//!   wiring; plugins never depend on plugins).
//!
//! A consequence is stated rather than hidden: the shell engine tracks
//! `cd`/`export` state in the bash it spawns OUTSIDE the namespace, so
//! under bwrap mode each command starts at the workspace root and
//! exports do not persist across commands — chains them in one command
//! (the confined namespace is fresh each time, which is the point).
//!
//! # How to check this module
//!
//! ```text
//! cargo test -p prax-sandbox-linux
//! cargo clippy -p prax-sandbox-linux --all-targets -- -D warnings
//! ```

use std::path::PathBuf;
use std::sync::Arc;

use prax_contract::sandbox::{EnforcementReport, SandboxError, SandboxMode, SandboxPreflight};
use prax_contract::session::AgentId;
use prax_contract::terminal::{TerminalExecutor, TerminalFailure, TerminalOutput};
use prax_contract::tool::CancellationToken;

use crate::SandboxPluginError;

/// The canonical bubblewrap binary this engine probes.
pub const BWRAP_BIN: &str = "/usr/bin/bwrap";

/// The engine name the preflight evidence carries, so an operator can
/// tell claimed from proven confinement.
pub const ENGINE_NAME: &str = "bwrap";

/// The contract mode this engine enforces: filesystem writes restricted
/// to the workspace root and the data dir — everything else read-only.
pub const ENFORCED_MODE: &str = "workspace-write";

/// The confinement engine a boot wires. `prax.toml [sandbox] mode`
/// names it: `"unconfined"` (the default — today's honest report) or
/// `"bwrap"` (this module's engine).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum SandboxEngine {
    /// The honest-unconfined engine: every report says OS isolation is
    /// NOT enforced, and the operator opted in explicitly.
    #[default]
    Unconfined,
    /// The bubblewrap engine: commands run confined to the workspace
    /// root + data dir (read-only elsewhere), with PID and IPC
    /// namespaces unshared — and the network too, unless opted in.
    Bwrap {
        /// Keep the network namespace shared (`[sandbox] share_net`);
        /// the default keeps confined commands off the network.
        share_net: bool,
        /// The bubblewrap binary to probe. The canonical default is
        /// [`BWRAP_BIN`]; tests point this at an absent path to prove
        /// the refusal.
        bwrap_path: PathBuf,
    },
}

impl SandboxEngine {
    /// The bubblewrap engine over the canonical binary, network
    /// unshared — the `[sandbox] mode = "bwrap"` default.
    #[must_use]
    pub fn bwrap() -> Self {
        Self::Bwrap {
            share_net: false,
            bwrap_path: PathBuf::from(BWRAP_BIN),
        }
    }
}

/// Everything the engine needs to answer AND to confine: the two
/// read-write bind roots, the binary, and the network choice. The boot
/// assembles it from the stack's workspace and data dirs plus the
/// [`SandboxEngine::Bwrap`] fields.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BwrapConfig {
    /// The workspace root, bound read-write: the directory the agent
    /// is supposed to be able to change.
    pub workspace: PathBuf,
    /// The data dir, bound read-write: durable sessions live here.
    pub data_dir: PathBuf,
    /// Whether the network namespace stays shared with the host.
    pub share_net: bool,
    /// The bubblewrap binary to execute.
    pub bwrap_path: PathBuf,
}

/// The bubblewrap argv prefix: every mount and namespace flag through
/// the unshare choices, WITHOUT the trailing `-- <command argv>` —
/// callers append the confined command themselves. This is the ONE
/// argv: the preflight evidence carries it verbatim and the executor
/// composes the command onto it, so receipt and enforcement cannot
/// drift.
///
/// The shape is the approved M2 minimal step: `--ro-bind / /` (the
/// world read-only), `--dev /dev` (a FRESH minimal device tree — the
/// standard nodes a build needs, `/dev/null` among them — never the
/// host's writable `/dev`, `/dev/shm` included), `--proc /proc`,
/// `--tmpfs /tmp` (a private, empty tmpfs), read-write binds for the
/// workspace and data dirs, `--die-with-parent`, and the namespace
/// subset PID + IPC + network-or-`--share-net`.
#[must_use]
pub fn bwrap_argv(config: &BwrapConfig) -> Vec<String> {
    let workspace = config.workspace.display().to_string();
    let data_dir = config.data_dir.display().to_string();
    let mut argv = Vec::with_capacity(20);
    argv.push(config.bwrap_path.display().to_string());
    let flag_words: [&[&str]; 4] = [
        &["--ro-bind", "/", "/"],
        &["--dev", "/dev"],
        &["--proc", "/proc"],
        &["--tmpfs", "/tmp"],
    ];
    for words in flag_words {
        argv.extend(words.iter().map(|word| (*word).to_owned()));
    }
    for root in [workspace, data_dir] {
        argv.extend(
            ["--bind", root.as_str(), root.as_str()]
                .into_iter()
                .map(String::from),
        );
    }
    argv.push("--die-with-parent".to_owned());
    argv.push("--unshare-pid".to_owned());
    argv.push("--unshare-ipc".to_owned());
    argv.push(
        if config.share_net {
            "--share-net"
        } else {
            "--unshare-net"
        }
        .to_owned(),
    );
    argv
}

/// Why the bubblewrap engine refused to be selected. Selection is the
/// fail-closed moment: an engine that cannot prove its binary exists —
/// or cannot prepare the directories it will bind — is never selected.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum BwrapSelectError {
    /// The bubblewrap binary is absent: the engine refuses instead of
    /// confining nothing.
    #[error(
        "bubblewrap `{path}` is absent — install bubblewrap or keep \
         [sandbox] mode = \"unconfined\""
    )]
    BinaryAbsent {
        /// The path that was probed.
        path: PathBuf,
    },
    /// The read-write bind roots could not be prepared on this host.
    #[error("cannot prepare the sandbox bind roots: {0}")]
    BindRoots(#[source] std::io::Error),
}

/// The bubblewrap confinement engine: answers the sandbox preflight
/// with PROVEN confinement and carries the one argv both the evidence
/// and the executor compose.
pub struct BwrapSandboxService {
    /// The engine's posture, with canonicalized bind roots.
    config: BwrapConfig,
    /// The argv prefix ([`bwrap_argv`] over [`config`](Self::config)).
    argv: Vec<String>,
}

impl std::fmt::Debug for BwrapSandboxService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BwrapSandboxService")
            .field("config", &self.config)
            .field("argv", &self.argv)
            .finish()
    }
}

impl cordis_core::Service for BwrapSandboxService {
    const NAME: &'static str = <prax_contract::service::Sandbox as cordis_core::Service>::NAME;
}

impl BwrapSandboxService {
    /// Select the engine: probe the binary, prepare and canonicalize
    /// the bind roots. This is the fail-closed moment — absent binary
    /// or unpreparable roots refuse the selection instead of confining
    /// nothing.
    ///
    /// # Errors
    ///
    /// [`BwrapSelectError::BinaryAbsent`] when the bubblewrap binary
    /// does not exist; [`BwrapSelectError::BindRoots`] when the
    /// workspace or data dir cannot be created or canonicalized.
    pub fn select(config: BwrapConfig) -> Result<Self, BwrapSelectError> {
        let BwrapConfig {
            workspace,
            data_dir,
            share_net,
            bwrap_path,
        } = config;
        if !bwrap_path.exists() {
            return Err(BwrapSelectError::BinaryAbsent { path: bwrap_path });
        }
        // bwrap's `--bind` needs its source paths to exist; the roots
        // are created here, at selection, so the failure is loud at
        // boot instead of on the first confined command.
        std::fs::create_dir_all(&workspace).map_err(BwrapSelectError::BindRoots)?;
        std::fs::create_dir_all(&data_dir).map_err(BwrapSelectError::BindRoots)?;
        let workspace = std::fs::canonicalize(workspace).map_err(BwrapSelectError::BindRoots)?;
        let data_dir = std::fs::canonicalize(data_dir).map_err(BwrapSelectError::BindRoots)?;
        let config = BwrapConfig {
            workspace,
            data_dir,
            share_net,
            bwrap_path,
        };
        Ok(Self {
            argv: bwrap_argv(&config),
            config,
        })
    }

    /// The engine's posture (canonicalized bind roots included).
    #[must_use]
    pub fn config(&self) -> &BwrapConfig {
        &self.config
    }

    /// The ONE argv prefix: what the evidence carries verbatim and the
    /// executor composes commands onto.
    #[must_use]
    pub fn argv(&self) -> &[String] {
        &self.argv
    }

    /// The binary probe, re-run at every answer: a binary that vanishes
    /// mid-session flips the engine fail-closed instead of letting a
    /// command past a namespace it can no longer build.
    fn binary_present(&self) -> bool {
        self.config.bwrap_path.exists()
    }

    /// The preflight answer for one execution under the engine's
    /// workspace-write posture. Never overclaims and never silently
    /// downgrades: modes this engine does not enforce are refused with
    /// [`SandboxError::NotEnforceable`], and so is everything once the
    /// binary is gone.
    ///
    /// # Errors
    ///
    /// [`SandboxError::NotEnforceable`] for any mode this engine does
    /// not enforce, and for every mode when the binary is absent.
    pub fn preflight(&self, mode: &SandboxMode) -> Result<EnforcementReport, SandboxError> {
        if !self.binary_present() {
            return Err(SandboxError::NotEnforceable { mode: *mode });
        }
        match mode {
            SandboxMode::WorkspaceWrite => Ok(EnforcementReport {
                enforced: true,
                details: format!(
                    "confined by bubblewrap ({ENFORCED_MODE}): the filesystem is \
                     read-only except the workspace and data dir; the device tree \
                     is a fresh minimal /dev (standard device nodes only — not \
                     the host's); /tmp is a private tmpfs; pid and ipc \
                     namespaces are unshared; the network is {}",
                    if self.config.share_net {
                        "shared ([sandbox] share_net)"
                    } else {
                        "unshared"
                    }
                ),
                evidence: serde_json::json!({
                    "engine": ENGINE_NAME,
                    "mode": ENFORCED_MODE,
                    "enforcement": "bubblewrap mount+pid+ipc namespace",
                    "enforced": true,
                    "bwrap_path": self.config.bwrap_path.display().to_string(),
                    "share_net": self.config.share_net,
                    "workspace": self.config.workspace.display().to_string(),
                    "data_dir": self.config.data_dir.display().to_string(),
                    "argv": self.argv,
                }),
            }),
            // `Unconfined` (this engine never answers for unconfined
            // execution), `ReadOnly`, and any mode a newer contract
            // adds: fail closed.
            _ => Err(SandboxError::NotEnforceable { mode: *mode }),
        }
    }

    /// Answer the preflight question for ONE command execution under
    /// the engine's workspace-write posture — the hook the command
    /// executor calls before dispatch. Acceptance carries the argv the
    /// execution will actually run under, so the ledger receipt names
    /// the engine, the mode, and the exact confinement.
    ///
    /// # Errors
    ///
    /// [`SandboxError::NotEnforceable`] when the binary is absent
    /// (fail closed, never a downgrade).
    pub fn preflight_command(&self, command: &str) -> Result<EnforcementReport, SandboxError> {
        // The command executes under the engine's one enforced mode,
        // and the mode preflight carries the fail-closed refusals —
        // route through it so both answers can never drift apart.
        let mut report = self.preflight(&SandboxMode::WorkspaceWrite)?;
        report.details = format!("command preflight: {}", report.details);
        report.evidence["command"] = serde_json::Value::String(command.to_owned());
        Ok(report)
    }
}

/// The same engine through the CONTRACT seam: the command tool
/// preflights through `SandboxPreflight` and never names this crate.
/// Forwards to the inherent sibling (inherent methods win name
/// resolution, so the forwarding cannot recurse).
impl SandboxPreflight for BwrapSandboxService {
    fn preflight_command(&self, command: &str) -> Result<EnforcementReport, SandboxError> {
        self.preflight_command(command)
    }
}

/// Single-quote a value for safe bash embedding: every embedded `'`
/// becomes `'\''`, so `$()`, `${}`, and backticks stay INERT. The same
/// quoting rule the shell engine uses for its own script parts.
fn shell_quoted(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// The terminal seam wearing the namespace: rewrites every command into
/// the bubblewrap invocation (the ONE argv, then `-- bash -c
/// '<command>'`) before the inner executor sees it. The inner executor
/// keeps every property it owns — process groups, timeouts, bounded
/// output, cancellation; this wrapper adds ONLY the namespace.
pub struct BwrapExecutor {
    /// The executor whose spawn this wrapper confines.
    inner: Arc<dyn TerminalExecutor>,
    /// The ONE argv prefix, from the engine that recorded it as
    /// evidence.
    argv: Vec<String>,
}

impl std::fmt::Debug for BwrapExecutor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The inner executor is a trait object (no Debug); its identity
        // is not diagnosable here, so the struct finishes non-exhaustive
        // after the argv it composes.
        f.debug_struct("BwrapExecutor")
            .field("argv", &self.argv)
            .finish_non_exhaustive()
    }
}

impl BwrapExecutor {
    /// Wrap `inner`: every command it is asked to run will execute
    /// inside the namespace `argv` builds.
    #[must_use]
    pub fn new(inner: Arc<dyn TerminalExecutor>, argv: Vec<String>) -> Self {
        Self { inner, argv }
    }

    /// The confined command: the shell-quoted argv, then `-- bash -c`
    /// with the shell-quoted command. The result is ONE bash command
    /// line — the inner engine embeds it into its wrapper script the
    /// same way it would embed the bare command.
    #[must_use]
    pub fn wrap_command(&self, command: &str) -> String {
        let mut line = self
            .argv
            .iter()
            .map(|arg| shell_quoted(arg))
            .collect::<Vec<_>>()
            .join(" ");
        line.push_str(" -- bash -c ");
        line.push_str(&shell_quoted(command));
        line
    }
}

impl TerminalExecutor for BwrapExecutor {
    fn run(
        &self,
        agent: &AgentId,
        command: &str,
        timeout: std::time::Duration,
    ) -> Result<TerminalOutput, TerminalFailure> {
        self.inner.run(agent, &self.wrap_command(command), timeout)
    }

    fn run_cancellable(
        &self,
        agent: &AgentId,
        command: &str,
        timeout: std::time::Duration,
        token: &CancellationToken,
    ) -> Result<TerminalOutput, TerminalFailure> {
        self.inner
            .run_cancellable(agent, &self.wrap_command(command), timeout, token)
    }
}

/// The cordis plugin publishing the bubblewrap engine. Selection
/// happens at prepare: a machine without the binary refuses here, and
/// the boot fails loudly, never downgrades.
#[derive(Clone, Debug)]
pub struct BwrapSandboxPlugin {
    /// The engine posture this plugin publishes.
    config: BwrapConfig,
}

/// Prepared input: the sealed engine.
#[derive(Debug)]
pub struct BwrapSandboxInput {
    /// The selected engine.
    pub service: Arc<BwrapSandboxService>,
}

/// Failure while selecting the engine at prepare.
#[derive(Debug, thiserror::Error)]
#[error("bubblewrap sandbox plugin failed: {0}")]
pub struct BwrapSandboxPluginError(pub BwrapSelectError);

impl BwrapSandboxPlugin {
    /// Publish the bubblewrap engine for `config`.
    #[must_use]
    pub fn new(config: BwrapConfig) -> Self {
        Self { config }
    }
}

impl cordis_core::Plugin for BwrapSandboxPlugin {
    type Config = ();
    type Input = BwrapSandboxInput;
    type PrepareError = BwrapSandboxPluginError;
    type ApplyError = SandboxPluginError;

    fn prepare(&self, (): ()) -> Result<BwrapSandboxInput, Self::PrepareError> {
        let service =
            BwrapSandboxService::select(self.config.clone()).map_err(BwrapSandboxPluginError)?;
        Ok(BwrapSandboxInput {
            service: Arc::new(service),
        })
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "Cordis `Plugin::apply` is async; publication is synchronous"
    )]
    async fn apply(
        &self,
        ctx: cordis_core::Context,
        input: &BwrapSandboxInput,
    ) -> Result<(), Self::ApplyError> {
        // Seam-only publication, exactly like the unconfined sibling:
        // the slot carries the legacy rendezvous `prax/sandbox`; the
        // concrete engine is not a publication. Move-and-coerce,
        // because `Arc::clone` would infer T before the unsizing
        // coercion and fail to typecheck.
        let preflight = Arc::clone(&input.service);
        let preflight: Arc<dyn SandboxPreflight> = preflight;
        let _preflight_publication = ctx
            .provide(Arc::new(prax_contract::sandbox::SandboxPreflightSlot {
                preflight,
            }))
            .map_err(|error| SandboxPluginError(error.to_string()))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An absent binary is the portable refusal fixture: a path that
    /// does not exist on any machine that runs these tests.
    fn absent_path() -> PathBuf {
        std::env::temp_dir().join(format!(
            "prax-bwrap-absent-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ))
    }

    fn config_with(bwrap_path: PathBuf) -> BwrapConfig {
        BwrapConfig {
            workspace: std::env::temp_dir().join(format!(
                "prax-bwrap-ws-{}-{}",
                std::process::id(),
                uuid::Uuid::new_v4().simple()
            )),
            data_dir: std::env::temp_dir().join(format!(
                "prax-bwrap-data-{}-{}",
                std::process::id(),
                uuid::Uuid::new_v4().simple()
            )),
            share_net: false,
            bwrap_path,
        }
    }

    /// RED (pc3): the refusal test — a machine without the binary
    /// refuses the engine at selection, at plugin prepare, and at
    /// preflight, instead of confining nothing. Runs everywhere; the
    /// binary need not exist.
    #[test]
    fn bwrap_mode_refused_when_binary_absent() {
        let config = config_with(absent_path());
        let error = BwrapSandboxService::select(config.clone())
            .expect_err("an absent binary refuses selection");
        let BwrapSelectError::BinaryAbsent { path } = error else {
            panic!("the refusal names the binary: {error:?}");
        };
        assert_eq!(path, config.bwrap_path, "the refusal names the probed path");

        let plugin_error = cordis_core::Plugin::prepare(&BwrapSandboxPlugin::new(config), ())
            .expect_err("an absent binary refuses the plugin's prepare");
        assert!(
            plugin_error.to_string().contains("is absent"),
            "the prepare refusal is loud and names the problem: {plugin_error}"
        );
    }

    /// The argv is the approved M2 shape: the world read-only, a fresh
    /// minimal device tree (never the host's writable /dev), proc
    /// visible, a private tmpfs for /tmp, the two rw bind roots,
    /// die-with-parent, and the pid+ipc (+net unless opted in)
    /// unshares. Everything downstream — evidence and executor — rides
    /// this one function.
    #[test]
    fn the_argv_matches_the_approved_shape() {
        let config = BwrapConfig {
            workspace: PathBuf::from("/ws root"),
            data_dir: PathBuf::from("/data"),
            share_net: false,
            bwrap_path: PathBuf::from(BWRAP_BIN),
        };
        assert_eq!(
            bwrap_argv(&config),
            vec![
                "/usr/bin/bwrap".to_owned(),
                "--ro-bind".to_owned(),
                "/".to_owned(),
                "/".to_owned(),
                "--dev".to_owned(),
                "/dev".to_owned(),
                "--proc".to_owned(),
                "/proc".to_owned(),
                "--tmpfs".to_owned(),
                "/tmp".to_owned(),
                "--bind".to_owned(),
                "/ws root".to_owned(),
                "/ws root".to_owned(),
                "--bind".to_owned(),
                "/data".to_owned(),
                "/data".to_owned(),
                "--die-with-parent".to_owned(),
                "--unshare-pid".to_owned(),
                "--unshare-ipc".to_owned(),
                "--unshare-net".to_owned(),
            ],
            "the exact approved argv, network unshared by default"
        );
        let shared = bwrap_argv(&BwrapConfig {
            share_net: true,
            ..config
        });
        assert_eq!(
            shared.last().map(String::as_str),
            Some("--share-net"),
            "share_net opts the network namespace back in"
        );
    }

    /// A fake inner executor that records what it was asked to run —
    /// the composition is provable without bubblewrap installed.
    struct RecordingExecutor {
        commands: std::sync::Mutex<Vec<String>>,
    }

    impl RecordingExecutor {
        fn new() -> Self {
            Self {
                commands: std::sync::Mutex::new(Vec::new()),
            }
        }

        fn received(&self) -> Vec<String> {
            self.commands
                .lock()
                .expect("recording executor lock poisoned")
                .clone()
        }
    }

    impl TerminalExecutor for RecordingExecutor {
        fn run(
            &self,
            _agent: &AgentId,
            command: &str,
            _timeout: std::time::Duration,
        ) -> Result<TerminalOutput, TerminalFailure> {
            self.commands
                .lock()
                .expect("recording executor lock poisoned")
                .push(command.to_owned());
            Ok(TerminalOutput {
                output: String::new(),
                exit_code: Some(0),
                timed_out: false,
                truncated: false,
                cancelled: false,
            })
        }
    }

    /// The executor composes the ONE argv around the command —
    /// shell-quoted, including a command carrying single quotes — and
    /// forwards cancellation to the inner executor. Runs everywhere.
    #[test]
    fn the_executor_composes_the_argv_around_the_command() {
        let config = BwrapConfig {
            workspace: PathBuf::from("/ws root"),
            data_dir: PathBuf::from("/data"),
            share_net: false,
            bwrap_path: PathBuf::from(BWRAP_BIN),
        };
        let argv = bwrap_argv(&config);
        let inner = Arc::new(RecordingExecutor::new());
        let executor = BwrapExecutor::new(Arc::<RecordingExecutor>::clone(&inner), argv);

        let sneaky = "echo 'it isn'; $(touch /etc/owned) `id`";
        let composed = executor.wrap_command(sneaky);
        assert!(
            composed.starts_with("'/usr/bin/bwrap' '--ro-bind' '/' '/'"),
            "the argv leads, shell-quoted element by element: {composed}"
        );
        assert!(
            composed.contains("'--die-with-parent'"),
            "die-with-parent rides the composed line: {composed}"
        );
        assert!(
            composed.ends_with("-- bash -c 'echo '\\''it isn'\\''; $(touch /etc/owned) `id`'",),
            "the command rides bash -c, quote-escaped inert: {composed}"
        );

        let agent = AgentId(uuid::Uuid::new_v4());
        executor
            .run(&agent, sneaky, std::time::Duration::from_secs(1))
            .expect("the fake answers");
        executor
            .run_cancellable(
                &agent,
                "echo ho",
                std::time::Duration::from_secs(1),
                &CancellationToken::new(),
            )
            .expect("the fake answers the cancellable path too");
        assert_eq!(
            inner.received(),
            vec![composed, executor.wrap_command("echo ho")],
            "both paths compose through the ONE argv"
        );
    }

    /// RED (pc3): the enforced-evidence test — a selected engine
    /// answers `enforced: true` with evidence naming the engine, the
    /// mode, and the exact argv, so the ledger receipt tells claimed
    /// from proven confinement. Skips honestly where bubblewrap is not
    /// installed (the composition itself is proven above, everywhere).
    #[test]
    fn bwrap_preflight_records_enforced_evidence() {
        if !PathBuf::from(BWRAP_BIN).exists() {
            eprintln!(
                "skip: {BWRAP_BIN} is absent on this machine; the enforced \
                 path is compile-verified and its composition is proven by \
                 the_executor_composes_the_argv_around_the_command"
            );
            return;
        }
        let service = BwrapSandboxService::select(config_with(PathBuf::from(BWRAP_BIN)))
            .expect("the canonical binary selects");
        let report = service
            .preflight_command("echo hi")
            .expect("a selected engine answers for one command");
        assert!(report.enforced, "bwrap mode is PROVEN confinement");
        assert_eq!(
            report.evidence["engine"], ENGINE_NAME,
            "the evidence names the engine"
        );
        assert_eq!(
            report.evidence["mode"], ENFORCED_MODE,
            "the evidence names the enforced mode"
        );
        assert_eq!(
            report.evidence["command"], "echo hi",
            "the evidence names exactly what was preflighted"
        );
        assert_eq!(
            report.evidence["argv"],
            serde_json::to_value(service.argv()).expect("the argv serializes"),
            "the evidence carries the argv the execution composes onto"
        );
        assert!(
            report.details.contains("bubblewrap"),
            "the details name the mechanism: {}",
            report.details
        );

        // Fail closed on everything the engine does not enforce.
        for mode in [SandboxMode::Unconfined, SandboxMode::ReadOnly] {
            let error = service
                .preflight(&mode)
                .expect_err("an unenforced mode is refused, not downgraded");
            assert!(
                matches!(error, SandboxError::NotEnforceable { .. }),
                "got {error:?} for {mode:?}"
            );
        }
    }

    /// A minimal REAL executor for the namespace proof: spawn bash,
    /// capture both streams. Not the shell engine — just enough bash
    /// to prove the namespace blocks what it claims to block.
    struct BareBashExecutor;

    impl TerminalExecutor for BareBashExecutor {
        fn run(
            &self,
            _agent: &AgentId,
            command: &str,
            _timeout: std::time::Duration,
        ) -> Result<TerminalOutput, TerminalFailure> {
            let output = std::process::Command::new("bash")
                .arg("-c")
                .arg(command)
                .output()
                .map_err(|error| TerminalFailure::Spawn(error.to_string()))?;
            let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
            text.push_str(&String::from_utf8_lossy(&output.stderr));
            Ok(TerminalOutput {
                output: text,
                exit_code: output.status.code(),
                timed_out: false,
                truncated: false,
                cancelled: false,
            })
        }
    }

    /// RED (pc3): the enforcement proof — a command that writes outside
    /// the workspace fails inside the namespace and leaves NOTHING on
    /// the host, while writes inside the workspace and the data dir
    /// land. Runs the REAL bubblewrap; skips honestly where the binary
    /// is absent.
    #[test]
    fn a_command_writes_outside_the_workspace_and_bwrap_blocks_it() {
        if !PathBuf::from(BWRAP_BIN).exists() {
            eprintln!(
                "skip: {BWRAP_BIN} is absent on this machine; the namespace \
                 test needs the real bubblewrap to prove confinement"
            );
            return;
        }
        let service = BwrapSandboxService::select(config_with(PathBuf::from(BWRAP_BIN)))
            .expect("the canonical binary selects");
        let executor = BwrapExecutor::new(Arc::new(BareBashExecutor), service.argv().to_vec());
        let agent = AgentId(uuid::Uuid::new_v4());
        let config = service.config();

        // Outside the two rw roots (and outside the private tmpfs):
        // the write must fail visibly and leave NOTHING on the host.
        let blocked = executor
            .run(
                &agent,
                "printf blocked > /etc/prax-bwrap-confinement-probe",
                std::time::Duration::from_secs(30),
            )
            .expect("the confined command spawns");
        assert_ne!(
            blocked.exit_code,
            Some(0),
            "a write outside the workspace must fail: {blocked:?}"
        );
        assert!(
            !std::path::Path::new("/etc/prax-bwrap-confinement-probe").exists(),
            "the blocked write must not have landed on the host"
        );

        // Inside the workspace: the write lands and is host-visible.
        let in_workspace = config.workspace.join("prax-bwrap-allowed.txt");
        let allowed = executor
            .run(
                &agent,
                &format!(
                    "printf ok > {}",
                    shell_quoted(&in_workspace.display().to_string())
                ),
                std::time::Duration::from_secs(30),
            )
            .expect("the confined command spawns");
        assert_eq!(
            allowed.exit_code,
            Some(0),
            "a write inside the workspace must succeed: {allowed:?}"
        );
        assert_eq!(
            std::fs::read_to_string(&in_workspace).ok().as_deref(),
            Some("ok"),
            "the workspace write is host-visible"
        );

        // Inside the data dir: the write lands too.
        let in_data = config.data_dir.join("prax-bwrap-data.txt");
        let data_write = executor
            .run(
                &agent,
                &format!(
                    "printf d > {}",
                    shell_quoted(&in_data.display().to_string())
                ),
                std::time::Duration::from_secs(30),
            )
            .expect("the confined command spawns");
        assert_eq!(
            data_write.exit_code,
            Some(0),
            "a write inside the data dir must succeed: {data_write:?}"
        );
        assert!(in_data.exists(), "the data dir write is host-visible");
    }

    /// RED (fx3): the argv must not bind the host's whole `/dev`
    /// writably — the old shape (`--dev-bind /dev /dev`) exposed the
    /// host device tree (the world-writable `/dev/shm` included) while
    /// the receipt claimed the filesystem was read-only except the two
    /// bind roots. The minimal fresh device tree (`--dev /dev`, standard
    /// device nodes only — a build's `/dev/null` among them) is what
    /// ships. Runs everywhere: pure argv composition.
    #[test]
    fn the_argv_binds_no_writable_full_dev() {
        let config = BwrapConfig {
            workspace: PathBuf::from("/ws"),
            data_dir: PathBuf::from("/data"),
            share_net: false,
            bwrap_path: PathBuf::from(BWRAP_BIN),
        };
        let argv = bwrap_argv(&config);
        for window in argv.windows(3) {
            assert!(
                !(window[0] == "--dev-bind" && window[1] == "/dev"),
                "no writable host /dev bind may ship, got {argv:?}"
            );
        }
        assert!(
            argv.windows(2)
                .any(|pair| pair[0] == "--dev" && pair[1] == "/dev"),
            "the minimal fresh device tree is bound instead: {argv:?}"
        );
    }

    /// RED (fx3): the receipt wording must match what is actually
    /// bound — it names the fresh minimal device tree, never a blanket
    /// read-only-except-two-roots claim that the writable host /dev
    /// broke. Runs everywhere: selection probes existence only, so a
    /// probe file stands in for the binary.
    #[test]
    fn the_receipt_wording_matches_the_binds() {
        let probe = std::env::temp_dir().join(format!(
            "prax-bwrap-probe-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::write(&probe, b"").expect("probe file");
        let service = BwrapSandboxService::select(config_with(probe.clone()))
            .expect("an existing binary selects");
        let report = service
            .preflight_command("echo hi")
            .expect("a selected engine answers for one command");
        assert!(
            report.details.contains("minimal /dev"),
            "the receipt names the device tree as actually bound: {}",
            report.details
        );
        std::fs::remove_file(probe).ok();
    }
}
