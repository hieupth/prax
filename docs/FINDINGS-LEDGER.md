# FINDINGS LEDGER — verify-loop triage (living document)

Tracks the verify loop's finding sources: confirmed rounds, deferred notes
from fix agents, and the design-level backlog. Updated per wave.

## Verify rounds

| Round | Confirmed | Fixed in | Note |
|---|---|---|---|
| R1 (8 lenses) | 37 | 1baffe8 | 4 refuted |
| R2 (5 lenses) | 13 | fff8c25 | 1 refuted |
| SOLID lens | 7 | f559f28 | 2 refuted |
| R3 (17 finders, 6 lanes) | 71 + 14 ledger items | ce08868 | 4 refuted; the diff-seams lens died on rate limits (its file scope re-reviewed by later rounds) |
| R4 (8 finders) | 12 | ccea696 | 1 refuted; caught 2 bugs introduced by earlier fixes |
| R5 FINAL (7 finders) | 5 | 366b0b4 | 2 refuted; red-team rig A: 0 defects; regression/mutation: 0 |
| R6 CLOSING (3 finders) | **0** | — | **CONVERGED.** Round-5 fixes verified (mutation twin re-run), gateway/tools diff verified, battery 541 green, scenarios 10/10 |

Final tree: HEAD 366b0b4 · 541 tests green (×2) · clippy -D warnings clean ·
fmt clean · scenarios GLM 10/10 (four consecutive runs: ce08868, ccea696 ×2,
366b0b4) · user-sim 13/13 · every plugin depends on prax-contract only.

Honest caveats: (1) the R3 diff-seams lens died on API rate limits — its file
scope was re-reviewed by the R3 fix agents and the R4/R5 lenses, but never by
its own dedicated lens; (2) the design/roadmap list below (D1–D10) is proposals,
not defects — documented, needs decisions, does not block convergence; (3) the
scenario suite is model-dependent (GLM) — one doc-constraint flake was observed
across five full runs and passed on rerun.

## Commits (this batch)

b7fed25 W1 contract/wire · af5ef33 W2 runtime · 0c1eb16 W3 architecture ·
1baffe8 R1 fixes · fff8c25 R2 fixes · f559f28 SOLID wave · ce08868 R3 fixes ·
ccea696 R4 fixes · 366b0b4 R5 fixes.

## Fixed in this wave (R3 confirmed + ledger B-items)

sessions: create_with_id race, stale-snapshot duplicate-seq appends
(tail-validated atomic append), compaction cutoff race (commit-time guard),
corrupt-log panic, log-path O_NOFOLLOW + fd-based truncation, 0600/0700
modes, directory fsync, torn-tail repair-before-append, honest classify id.
driver: orphan evidence scan (no false "interrupted" over landed child
effects), closed-turn orphan repair at admission, real principal/workspace
into the prompt, step numbering resumed, malformed-args text.
orchestration: truncated child no longer settles Completed, workflow resume
reachable (run id surfaced + node outcomes returned), failed-wave siblings
settled, FNV-1a spec digest, stale crate docs, width=0 refused, workflow
ceiling wired, dead RunHandle.digest, Interrupted terminal.
builtin-tools: dispatch recheck binds the recomputed payload digest (was
self-comparison), spawn failure settles Failed, decider sees the ledgered
summary, contract clock, real ledger actor (ctx.agent), "exit: cancelled".
gateway/llm/shell: truncate char-boundary panic, pending-approvals reflects
terminal state, SSE subscribe-before-read (catch-up race), bearer
case-insensitive + constant-time compare + token privatized, dead
ApprovalTimeout removed, honest env-read doc, shell captures only the
EXPORT DELTA (operator env no longer copied into the state file).
contract/catalogue: prax/filesystem + prax/mcp-resources removed,
prax/llm + prax/workflow-engine made honest (doc/demise), AgentRegistry::
session and ToolRegistry::retire removed from traits, run_cancellable
default honors its contract clause, SubagentResult and dead surface
variants removed (durability judged per-variant against git history),
ProviderSelection::with_config removed, ROW_EVIDENCE catalogue test.
tui: arrow/Home/End cursor movement, unicode-width caret/windowing, tool
bodies filled at settlement, dead code cluster, workspace dep pins.
misc: policy presets retargeted to real namespaces, registry resolve race
closed + stale retire tokens refuse, write-only inbox removed, honest
dedup docs, skill frontmatter delimiting, rig claim fixed, unknown --only
is a CLI error, config pure-core tests, unused workspace dep rows removed.

## Still open — design-level (each with its proposal; needs a decision, not a bug)

D1  Approval digest strengthening: FNV-1a-64 stays for old digests; new
    approvals could move to SHA-256/blake3 behind a versioned digest field.
    [contract ledger.rs + builtin-tools]
D2  Live per-result tool-body streaming in the TUI (needs TurnEvent::
    ToolResult in contract/driver). Done(Err) turns do not fill bodies.
D3  Idle k/j transcript scrolling needs a dedicated scroll mode (Input
    mode types k/j as text). Help text currently states the boundary.
D4  Catalogue collapse: approval/permission-policy/checkpoint/sandbox each
    carry a bridge row beside their legacy name. ROW_EVIDENCE test now
    forces evidence per row; collapse when the gateway/composition root
    resolve the slots alone.
D5  CancelCause::Shutdown/Deadline/Ancestor unreferenced;
    WorkflowStop::Cancelled / WorkflowNodeOutcome::Cancelled have no
    producer until a cancel path for workflows exists (contract vocabulary
    for that roadmap; serde-additive removal is NOT possible for durable
    variants without an Unknown fallback).
D6  Concurrency hardening deferred by design: TOCTOU file confinement
    (openat2 when the sandbox seam grows dirfds), process-group escape
    (setsid), manager-level ceiling + restart depth derivation, recovery
    of interruptable activations after restart, NeedsReconciliation
    operator flow, undelivered-message retry queue in the gateway,
    per-path (cross-instance) write mutex.
D7  Wire family-parse strictness (tag/variant mismatch refused as BadWire)
    and the cross-version escape-line skew (version-gated demotion).
D8  drive_turn (~120 lines) further split — the SRP lens for this scope
    died on rate limits in R3; re-run in the next round.
D9  prax-shell publishes no concrete service anymore (seam only) — its
    plugin crate docs and BootStage::PostBoot wording still reference the
    old dual publication; prose cleanup.
D10 TurnError Debug shape changed (contract now owns the error); no test
    pins the old rendering — leave unless a consumer complains.

## Observations (no action)

R1 stash-stack incident (resolved; gates verified the tree) · tmpfs cleanups
(17 GiB scratch targets removed; probe builds moved to ~/.cache) · PARTIAL
marker appears on mid-run scenario report snapshots by design · rustc 1.100
downcast quirk through &Box<dyn Any> (documented in executor.rs; upstream).
