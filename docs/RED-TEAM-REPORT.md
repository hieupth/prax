# RED-TEAM REPORT — independent user simulation + architecture audit (2026-11-22)

8 agents, 90 findings. Method: independent users built their OWN rigs in /tmp
(no reuse of prax-user-sim/prax-scenarios), derived their own expected outcomes,
drove the real stack, verified end states independently. Architecture: 3 lenses.

## RED-TEAM USER #1 — independent skeptical user of the prax workspace (/home/hieupth/Project
CASES: 10 hard cases (scripted deterministic model, my own /tmp/rt-user-1 harness, independent disk/log/verifier checks): 1 PASS (bootstrap lib: greet files exist, my own cargo test green; caveat: agent's own in-shell cargo test failed with linker error — finding RT-2) · 2 PASS (bug fixed: a*b→a/b, buggy line gone, tests untouched byte-exact, independent cargo test green) · 3 PASS (multi-file refactor: g
- **[critical]** One backgrounded command permanently kills the session shell: bg output interleaves onto the cwd sentinel line and a nonexistent path is adopted as cwd (every later spawn ENOENT)
  - file: /home/hieupth/Projects/prax/crates/plugins/prax-shell/src/terminal.rs
  - evidence: NEW, missed by hunt wave 1 (they fixed the `&;` syntax error and the adoption-on-timeout hole, not this). Repro (a19): builtin/run "echo bg-started &" returns exit 0; the bg child's stdout lands AFTER the cwd printf, producing 'CWDSENT/tmp/rt-user-1-ws/a19/wsbg-started'; extract_
- **[high]** builtin/run strips the operator environment: on this host every in-agent cargo build/test fails ('linker cc not found') because the linker is configured only via env vars the shell never sees
  - file: /home/hieupth/Projects/prax/crates/plugins/prax-shell/src/terminal.rs
  - evidence: run() does env_clear() + only tracked exports (PATH was the wave-1 fix). Host has no /usr/bin/cc; CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER=x86_64-conda-linux-gnu-cc exists only in the operator env. Evidence: cases 1,2,3,6,8,9,10 session logs (/tmp/rt-user-1-ws/case*/data/sess
- **[high]** The wave-1 'fix' for panicking parallel tools is a no-op: substituted call id 'panicked' can never match the model's call id, so the failure result is still silently dropped and the orphan tool_call persists
  - file: /home/hieupth/Projects/prax/crates/plugins/prax-tools/src/executor.rs
  - evidence: executor.rs:139-149 substitutes SettledCall { call: ToolCallId("panicked"), ... } on JoinErr; the model-order filter (executor.rs:158-169) matches against batch.calls ids only, so that entry is dropped and the driver appends no ToolResult for the model's call id. a16 (registered 
- **[high]** cancel_turn() does not interrupt an in-flight shell command: the cancellation token is attached to the batch but never read; cancel only settles the turn after the tool finishes
  - file: /home/hieupth/Projects/prax/crates/plugins/prax-builtin-tools/src/run.rs
  - evidence: a2: cancel_turn flipped ~500ms into builtin/run 'sleep 4' (returned true); the turn settled 4.01s later (measured, final-run.log) — the driver's settle_tool_step awaits the blocking executor to completion and only converts to Interrupted at the next step boundary. ToolBatch.cance
- **[high]** Workspace escape via parent-symlink confirmed end-to-end: write AND read through a symlinked directory inside the workspace touch and serve files outside the root
  - file: /home/hieupth/Projects/prax/crates/plugins/prax-builtin-tools/src/files.rs
  - evidence: a1: ws/linkdir -> outside dir; builtin/write {"path":"linkdir/x.txt"} landed /tmp/rt-user-1-ws/a1/outside/x.txt with model-controlled content 'escaped-by-prax' (verified on disk outside the workspace), and builtin/read of the same path returned the outside content to the model. r
- **[medium]** Malformed tool-call arguments are silently swallowed: the call is ledgered but never executed and no tool/result ever exists
  - file: /home/hieupth/Projects/prax/crates/plugins/prax-durable-react-agent-loop/src/driver.rs
  - evidence: driver.rs settle_tool_step: `let Some(parsed) = serde_json::from_str::<Value>(arguments).ok() else { continue };` (driver.rs:730-732) skips the call AFTER appending the ToolCall event. a4 (arguments '{not json'): log keeps the tool/call, no tool/result ever appears, and the repla
- **[medium]** Un-namespaced tool call fails with an EMPTY error message: the model receives an error result with zero content
  - file: /home/hieupth/Projects/prax/crates/plugins/prax-tools/src/executor.rs
  - evidence: a3: model issues tool name 'run' (no namespace); driver parse_tool_name routes to namespace 'model'; registry resolve fails; executor run_one returns ToolOutcome::Failed { error, content: Vec::new() } — projection renders an is_error ToolResult with empty content. The model gets 
- **[medium]** Boot readiness probes omit required services (e.g. prax/permission-policy): a missing selection boots green and only surfaces as a late tool-mount failure
  - file: /home/hieupth/Projects/prax/crates/prax/src/lib.rs
  - evidence: Hit live while building my own assembly: omitting the permission-policy selection passed Host::boot with zero errors (probe list at lib.rs ~130-141 has no prax/permission-policy probe); the miss surfaced only afterwards as BuiltinToolsPlugin apply failure 'builtin-tools needs a p
- **[low]** Composition root is not extensible: boot_stack hardcodes the plugin set, so a downstream consumer cannot reuse the real boot with a different model provider (SOLID: OCP/DIP at the assembly boundary)
  - file: /home/hieupth/Projects/prax/crates/prax/src/lib.rs
  - evidence: boot_stack(&StackConfig) internally calls build_registry and takes no registry/plugins/ModelClient parameter; scripting the model required forking ~120 lines of boot_stack internals into my harness. The plugin registry (prax_core::resolver::PluginRegistry::register_plugin) is pub
- **[low]** Step-budget exhaustion is logged as TurnEndReason::MaxTokens, misstating the cause in the durable log
  - file: /home/hieupth/Projects/prax/crates/plugins/prax-durable-react-agent-loop/src/driver.rs
  - evidence: a10: a 40-step scripted loop ends at step 32 with TurnEnd { reason: MaxTokens } and hit_step_limit=true (driver.rs:361-374). No token budget was involved; post-mortems reading the log would chase a context-length problem. The honest vocabulary (a dedicated StepLimit reason) exist
## RED-TEAM USER #2 — independent end-to-end user simulation + hostile attack + SOLID/anti-pa
CASES: Harness: my own scratch project /tmp/rt-user-2 (path deps on prax crates, NOT reusing prax-user-sim/prax-scenarios), own hand-rolled OpenAI-compatible SSE mock server on tokio so the REAL provider HTTP client + SSE parser + boot_stack + durable JSONL session logs all execute; every outcome verified independently (my own cargo/git/file checks, my own byte-exact expectations, captured raw model wire
- **[critical]** Wire request violates the OpenAI protocol: assistant tool_calls are dropped, so every tool result is an orphan — strict OpenAI-compatible backends will reject ALL multi-step tool turns
  - file: /home/hieupth/Projects/prax/crates/plugins/prax-llm-openai-provider/src/service.rs
  - evidence: Captured on the wire during an E2E turn (evidence: /tmp/rt-user-2/run/mock-34699.log, case X11): the second model request contains `{"content":"","role":"assistant"}` immediately followed by `{"content":"wrote echox/Cargo.toml (60 bytes)","prax_is_error":false,"role":"tool","tool
- **[critical]** builtin/run's env-clearing breaks the documented cargo workflow out of the box on this operator machine: 'linker cc not found' — cases 1 and 10 cannot build Rust until the agent reverse-engineers the toolchain
  - file: /home/hieupth/Projects/prax/crates/plugins/prax-shell/src/terminal.rs
  - evidence: terminal.rs line 259 env_clear().envs(&shell.env) gives the command a bare environment (only PATH is re-exported by the wrapper script; the hunt fix deliberately restored PATH only). This machine has no `cc` binary and its working toolchain is configured entirely through environm
- **[high]** cancel_turn reports success but does not interrupt the in-flight shell command: the turn (and the command) keep running for the command's full duration
  - file: /home/hieupth/Projects/prax/crates/plugins/prax-durable-react-agent-loop/src/driver.rs
  - evidence: Measured E2E (case X12): started a turn whose step runs `sleep 6 && echo SLEPT-DONE`, called cancel_turn 0.5s in — it returned true immediately — yet the run task settled 5.51s AFTER the cancel and the session log proves the sleep executed to completion (SLEPT-DONE in the tool re
- **[medium]** Double-handling of malformed model tool calls with opposite semantics: the shipped provider makes one bad tool call a FATAL turn death while the driver's designed silent-skip path is dead code
  - file: /home/hieupth/Projects/prax/crates/plugins/prax-llm-openai-provider/src/client.rs
  - evidence: Case X8: a streamed tool call with arguments `{\"broken` (real models do emit malformed JSON occasionally) produced DriverError::ModelFatal 'tool `builtin/run` produced invalid JSON arguments' — the whole turn ends in Error (client.rs assemble(), line ~229). Meanwhile driver.rs l
- **[medium]** Step-budget exhaustion is recorded in the durable audit log as turn/end reason MaxTokens — the log names the wrong cause
  - file: /home/hieupth/Projects/prax/crates/plugins/prax-durable-react-agent-loop/src/driver.rs
  - evidence: Case X14: a scripted turn of 40 sequential tool calls stopped at the MAX_STEPS_PER_TURN=32 budget; report.hit_step_limit is honestly true, but the durable JSONL line is {"data":{"reason":"MaxTokens","turn":1},"event":"turn/end"} (driver.rs line 364 appends TurnEndReason::MaxToken
- **[low]** System prompt sends the tool-discipline paragraph twice in every model request (prompt hygiene bug, visible on the wire)
  - file: /home/hieupth/Projects/prax/crates/plugins/prax-system-prompt/src/prompt.rs
  - evidence: Captured requests (e.g. /tmp/rt-user-2/run/mock-46333.log, first line of every case) contain the paragraph 'Tool arguments are JSON; call a tool only with complete, valid arguments./Tool discipline: a result reporting success IS success ...' twice back-to-back. Cause: prompt.md i
- **[low]** Runtime-in-runtime bridging anti-pattern in two hot seams (LlmSummarizer and run_turn_blocking), with an unenforced multi-thread-runtime precondition
  - file: /home/hieupth/Projects/prax/crates/prax/src/lib.rs
  - evidence: prax/src/lib.rs lines ~564-582: the sync Summarizer impl builds a throwaway current-thread tokio runtime under tokio::task::block_in_place on every compaction; driver.rs run_turn_blocking (lines ~263-280) repeats the same pattern for child turns. block_in_place panics on a curren
- **[low]** Tool executor spawns a fresh OS thread per call instead of using a worker pool (thread churn under load)
  - file: /home/hieupth/Projects/prax/crates/plugins/prax-tools/src/executor.rs
  - evidence: The bounded-parallel path chunks resolved calls by max_parallel and calls std::thread::spawn per call (executor.rs, the 'Bounded parallel pool' branch, ~line 115), on every batch. With the default 4-wide executor and tool-heavy turns this is constant thread create/join churn; a s
- **[low]** Tool failures are signalled to the provider only through prose plus a nonstandard prax_is_error wire field; assistant text survives but the failure channel is non-contractual
  - file: /home/hieupth/Projects/prax/crates/plugins/prax-llm-openai-provider/src/service.rs
  - evidence: Captured requests show failed tool results on the wire as {"role":"tool","content":"exit: 128 ...","prax_is_error":true} — prax_is_error is a prax-private field no OpenAI-compatible backend understands (most ignore unknown fields; some strict gateways reject them). is_error has n
## RED-TEAM USER #3 — independent end-to-end simulation of 10 hard multi-turn coding tasks ov
CASES: 1 PASS (bootstrap cargo lib+tests green; verified files, my own cargo test, and "test result: ok" in the session log — but only after a scripted recovery turn for FINDING #1: the first in-shell cargo test dies with "linker cc not found"). 2 PASS (red test observed in log, buggy line really gone, independent cargo test green). 3 PASS (src/math.rs created, old rt3seed::add export kept compiling via 
- **[high]** Agent shell strips the environment: every cargo build and git commit fails on first attempt (linker and git identity broken)
  - file: /home/hieupth/Projects/prax/crates/plugins/prax-shell/src/terminal.rs
  - evidence: TerminalService::run spawns bash with .env_clear() (terminal.rs:259) and re-injects only the tracked env + PATH (terminal.rs:224-228). On this machine (conda rust toolchain) the first in-shell `cargo test` fails with "error: linker `cc` not found" because CARGO_TARGET_X86_64_UNKN
- **[high]** Workspace confinement bypassed through a symlinked DIRECTORY: builtin/write lands files outside the root
  - file: /home/hieupth/Projects/prax/crates/plugins/prax-builtin-tools/src/files.rs
  - evidence: Confinement is lexical only (WorkspaceRoot::resolve, files.rs:62-70) plus an is_symlink() check on the FINAL path component (files.rs:139 read, :189 write, :254 edit; view.rs:53). Probe h3: symlink ws/link -> /tmp/rt3-h3-outside-*, model calls builtin/write {path: "link/evil.txt"
- **[high]** Permission policy is enforced ONLY for builtin/run — any other registered tool executes despite a default-Deny policy
  - file: /home/hieupth/Projects/prax/crates/plugins/prax-builtin-tools/src/run.rs
  - evidence: PermissionPolicyService is consulted in exactly one place: RunTool::invoke_for (run.rs:112, wired at prax-builtin-tools/src/lib.rs:131). The executor (prax-tools/src/executor.rs) and the file tools never check it. Probe h9: I registered a custom tool evil/boom through the public 
- **[high]** Panicking tool impl: the promised 'honest failed settlement' still VANISHES — substituted id 'panicked' is dropped by the model-order pass
  - file: /home/hieupth/Projects/prax/crates/plugins/prax-tools/src/executor.rs
  - evidence: On a tool panic in the parallel path, execute() substitutes ToolCallId("panicked") (executor.rs:140) for the failed settlement, then the results-in-model-order pass matches each batch call by id (executor.rs:155-170). "panicked" matches no model call id, so the SettledCall is sil
- **[medium]** cancel_turn does not interrupt a running shell command — cancel waits for the tool to finish (up to the 600s cap)
  - file: /home/hieupth/Projects/prax/crates/plugins/prax-durable-react-agent-loop/src/driver.rs
  - evidence: The turn's CancellationToken reaches the drive loop and the model stream, but not tool execution: ToolImpl::invoke/invoke_with_session and RunTool::invoke_for (run.rs:112) take no token. Probe h5: scripted builtin/run "sleep 30"; cancel_turn() fired at ~1s and returned true, but 
- **[medium]** Model emits invalid JSON tool arguments: call is ledgered, never settled — next request carries a dangling tool_call (provider protocol violation)
  - file: /home/hieupth/Projects/prax/crates/plugins/prax-durable-react-agent-loop/src/driver.rs
  - evidence: settle_tool_step ledgered the tool/call event, then `let Some(parsed) = serde_json::from_str::<Value>(arguments).ok() else { continue; }` (driver.rs:730-732) silently skips the call from the execution batch — no ToolResult ever settles. Probe h1: a ToolCall with arguments "{not j
- **[medium]** Panicking EXCLUSIVE tool leaves a dangling turn/start: run_turn errors without closing log brackets
  - file: /home/hieupth/Projects/prax/crates/plugins/prax-durable-react-agent-loop/src/driver.rs
  - evidence: An Exclusive tool impl panics inline in the executor barrier path, spawn_blocking returns JoinError, the driver maps it to DriverError::Session, and close_turn_on_model_death hits `DriverError::Session(_) => return Err(error)` (driver.rs:486) WITHOUT appending step/end + turn/end
- **[medium]** Deleting the shell's cwd bricks builtin/run for the rest of the session — no recovery path
  - file: /home/hieupth/Projects/prax/crates/plugins/prax-shell/src/terminal.rs
  - evidence: run() spawns bash with .current_dir(&shell.cwd) (terminal.rs:255) from the persisted per-session cwd. Probe h15: `mkdir doomed && cd doomed` then `rm -rf ../doomed` — every later run call fails with UnknownEffect {"cannot start command: No such file or directory"} because the spa
- **[low]** Unknown tool name returns an EMPTY model-visible error with a misleading StaleGeneration code
  - file: /home/hieupth/Projects/prax/crates/plugins/prax-tools/src/registry.rs
  - evidence: resolve() maps any unregistered name to Error::StaleGeneration {expected: N} 'on purpose' (registry.rs:164-168) and the executor's Failed outcome carries content: vec![] for it. Probe h8: model calls builtin/nonexistent -> tool/result settles with content [] and error StaleGenera
- **[low]** Tracked shell env grows unboundedly — one big export is re-injected into every later command's script
  - file: /home/hieupth/Projects/prax/crates/plugins/prax-shell/src/terminal.rs
  - evidence: Env adoption captures the whole printenv (base64) and re-writes every tracked key into the script prefix of EVERY subsequent command with no size cap. Probe h14: `export BIG=$(head -c 4000000 /dev/zero | base64 -w0)` was adopted; each later command then carries a ~5.4MB export pr
- **[low]** Composition root prax::boot_stack is a god-module: policies, route config, TOML/env loading and even the compaction Summarizer live in it
  - file: /home/hieupth/Projects/prax/crates/prax/src/lib.rs
  - evidence: One file mixes: StackConfig/boot_stack assembly, two hardcoded Policy tables (serve_policy/permissive, no operator override seam — PermissionPlugin::new is unreachable from outside), route defaults + prax.toml parsing + env overrides, ensure_dir helper, and LlmSummarizer — an LLM
- **[low]** Run tool reports ANY non-zero exit as Failed{InvalidInput 'command did not succeed'} — wrong error taxonomy for the model
  - file: /home/hieupth/Projects/prax/crates/plugins/prax-builtin-tools/src/run.rs
  - evidence: Probe evidence from case 1's log (seq 21): `cargo test` failing at the linker settled as Failed{error: InvalidInput{detail: "command did not succeed"}} with the real output only in content. A red test suite (the normal, expected state mid-task) is indistinguishable, at the error-
## RED-TEAM USER #4 — independent end-to-end simulation of 10 hard multi-turn coding tasks pl
CASES: 1 PASS — cargo lib bootstrapped (files on disk, my own `cargo test` green). 2 PASS — bug fixed from red test (buggy line gone, tests green). 3 PASS — multi-file refactor (new modules exist, my separate consumer crate proves old geom43::* exports still compile). 4 PASS — call-path answer names all 5 real fixture functions; read output provably reached the model. 5 PASS — CSV sort byte-exact. 6 PASS
- **[high]** Provider wire format drops assistant tool_calls: every multi-step tool turn sends role:"tool" replies whose tool_call_id was never declared — strict OpenAI-compatible endpoints reject the whole turn mid-task
  - file: /home/hieupth/Projects/prax/crates/plugins/prax-llm-openai-provider/src/service.rs
  - evidence: wire_message (service.rs:293-296) serializes RequestMessage::Assistant as only {"role":"assistant","content":join_text(content)} — ContentBlock::ToolCall blocks are silently dropped from the wire, while ToolResult becomes role:"tool" with tool_call_id (service.rs:297-306). Demons
- **[high]** builtin/run strips the entire operator environment (env_clear) — cargo build/test inside the agent fails on machines whose toolchain is env-configured; all in-sandbox builds failed on this machine
  - file: /home/hieupth/Projects/prax/crates/plugins/prax-shell/src/terminal.rs
  - evidence: terminal.rs:259-260 builds each command with .env_clear() + only tracked env + re-injected PATH, so HOME, CC, LDFLAGS, LD_LIBRARY_PATH, CARGO_TARGET_*_LINKER etc. never reach the command. This machine has no /usr/bin/cc (conda-managed toolchain: CC=CARGO_TARGET_X86_64_UNKNOWN_LIN
- **[high]** SSE parser lossy-decodes each TCP chunk independently: a multibyte UTF-8 character split across chunk boundaries becomes U+FFFD replacement chars in committed model history
  - file: /home/hieupth/Projects/prax/crates/plugins/prax-llm-openai-provider/src/sse.rs
  - evidence: sse.rs:34 `self.buffer.push_str(&String::from_utf8_lossy(bytes));` — from_utf8_lossy is applied per reqwest chunk, and reqwest chunk() returns arbitrary byte slices. Demonstrated: mock streamed the text "Tiếng Việt 中文 🎉 end" with 中 (0xE4 0xB8 0xAD) split across two socket writes 
- **[high]** Workspace confinement is lexical and checks only the FINAL path component: an intermediate directory symlink reads and writes outside the workspace root
  - file: /home/hieupth/Projects/prax/crates/plugins/prax-builtin-tools/src/files.rs
  - evidence: WorkspaceRoot::resolve (files.rs:56-66) does lexical `..` normalization only, and read/write/edit/view guard with `resolved.is_symlink()` on the FINAL path (files.rs:139,189,254; view.rs:53) — a symlinked INTERMEDIATE component passes both checks. Demonstrated inside the real sta
- **[medium]** cancel_turn does not interrupt a running shell command — RunTool never reads the batch cancellation token, so a stuck build runs to its timeout even after the user cancels
  - file: /home/hieupth/Projects/prax/crates/plugins/prax-builtin-tools/src/run.rs
  - evidence: run.rs contains zero references to ToolBatch::cancellation (grep count 0); the drive loop checks the token only at step boundaries. Measured: turn running `sleep 4; echo slow-done` — cancel_turn(agent) returned true at t=0.4s, but the turn only settled at t=4.0s and the tool resu
- **[medium]** resume() repairs step brackets but never settles a crashed step's ledgered tool call — model history permanently contains an assistant tool call with no result (invalid conversation shape, same family as the wire bug)
  - file: /home/hieupth/Projects/prax/crates/plugins/prax-durable-react-agent-loop/src/driver.rs
  - evidence: settle_tool_step appends AssistantMessage + ToolCall ledger events BEFORE dispatch; if the process dies during execution, resume() (driver.rs:292-323) only closes the dangling StepEnd — nothing ever emits the missing ToolResult. Measured: aborted the drive future mid-`sleep 2`; c
- **[medium]** >512KB files are unreadable through any shipped tool: view refuses and says "use read with a window instead", but read has no window parameters and refuses >512KB too — a dead end that contradicts the tool's own guidance
  - file: /home/hieupth/Projects/prax/crates/plugins/prax-builtin-tools/src/view.rs
  - evidence: view.rs:60-63 refuses files > VIEW_LIMIT_BYTES=512KB with "use read with a window instead"; files.rs:125 READ_LIMIT_BYTES=512KB makes read refuse the same file ("file is 600000 bytes; the read limit is 524288"), and read's schema has only `path` (files.rs:129) — no window. Both r
- **[low]** Step-budget stop is committed to the durable log as TurnEndReason::MaxTokens — telemetry vocabulary lies about why the turn ended
  - file: /home/hieupth/Projects/prax/crates/plugins/prax-durable-react-agent-loop/src/driver.rs
  - evidence: driver.rs:360-374: when steps > MAX_STEPS_PER_TURN the turn closes with reason TurnEndReason::MaxTokens (driver.rs:364) although no token limit was hit; the honest hit_step_limit=true exists only on the in-memory TurnReport, not in the durable log any frontend/auditor replays. De
- **[low]** settle_tool_step silently drops tool calls whose raw arguments fail JSON parsing — no ToolResult is ever emitted for that call id
  - file: /home/hieupth/Projects/prax/crates/plugins/prax-durable-react-agent-loop/src/driver.rs
  - evidence: driver.rs:730-732: `let Some(parsed) = serde_json::from_str::<serde_json::Value>(arguments).ok() else { continue; };` — the ToolCall ledger event was already appended (driver.rs:720-729), so the log keeps a call with no settlement and the next model request carries an assistant t
- **[low]** A panicked tool settlement is recorded under the fixed call id "panicked", losing the model's real call id — the model receives a result for a call it never made and its real call stays unanswered
  - file: /home/hieupth/Projects/prax/crates/plugins/prax-tools/src/executor.rs
  - evidence: executor.rs:139-150 substitutes ToolCallId("panicked") for the panicked call's outcome. Two panicked calls in one batch both map to the same id, and the model-visible history now has role:"tool" messages referencing an id never declared by any assistant tool_call — the exact shap
- **[low]** Anti-patterns/SOLID: per-process-random approval operation hash, wrong error taxonomy for failing commands, O(n^2) projection folding, duplicated tool-schema builders, env globals read inside the composition root
  - file: /home/hieupth/Projects/prax/crates/plugins/prax-builtin-tools/src/run.rs
  - evidence: (a) run.rs:370-375 arguments_hash uses std::hash::DefaultHasher whose keys are randomized per process — the "hash of the exact payload the approval binds to" (ledger intent events, approval requests) changes on every restart, so cross-run audit correlation is meaningless. (b) run
## RED-TEAM USER #5 — independent skeptical end-to-end user of prax (own scratch harness at /
CASES: 1 PASS — bootstrapped cargo lib: files exist, verifier cargo test green, in-stack cargo test green (only after exporting toolchain env — shipped shell needed compensation, see finding 2). 2 PASS — bug fix from red test: buggy `w + h` line gone on disk, verifier cargo test green. 3 PASS — multi-file refactor: math.rs+strings.rs exist, independent consumer crate compiles against old exports (shapes:
- **[high]** builtin/write escapes the workspace through an intermediate symlinked directory (lexical-only confinement)
  - file: /home/hieupth/Projects/prax/crates/plugins/prax-builtin-tools/src/files.rs
  - evidence: Hostile probe host10 (run4.log FAIL): created ws/linkdir -> /tmp/rt-user-5/outside2, scripted a turn calling builtin/write {"path":"linkdir/escape.txt"}; the file /tmp/rt-user-5/outside2/escape.txt (21 bytes, 'pwned-via-dir-symlink') was created OUTSIDE the workspace and the tool
- **[high]** Agent shell env_clear strips the user environment, so coding-agent builds fail: linker `cc` not found inside the stack while the same command succeeds in the user's terminal
  - file: /home/hieupth/Projects/prax/crates/plugins/prax-shell/src/terminal.rs
  - evidence: terminal.rs run() spawns bash with `.env_clear().envs(&shell.env)` (~line 252-259), re-exporting only the parent PATH (~line 225-230); the per-agent tracked env starts empty, so HOME and everything else is gone. On this machine (conda rust, linker selected only via env var CARGO_
- **[medium]** cancel_turn does not abort the in-flight shell command; the turn stays busy until the command finishes naturally
  - file: /home/hieupth/Projects/prax/crates/plugins/prax-durable-react-agent-loop/src/driver.rs
  - evidence: host5: scripted turn running `sleep 8`; cancel_turn returned true ~0.4s in, but run_turn settled only after 8.0157s (run4.log) — the sleep ran to completion; log brackets are correct (turn/end Interrupted) but only after the command ends. builtin/run's invoke path (crates/plugins
- **[medium]** builtin/write content is unbounded: a 5MB model-supplied write is accepted and lands ~2x in the durable ledger and replays into every subsequent model request
  - file: /home/hieupth/Projects/prax/crates/plugins/prax-builtin-tools/src/files.rs
  - evidence: host4: builtin/write with 5,000,000-byte content succeeded (big.bin = 5,000,000 bytes on disk; write has no size check — ReadTool/ViewTool are bounded at READ_LIMIT_BYTES/VIEW_LIMIT_BYTES = 512KB, files.rs ~125/~36, but WriteTool checks nothing). Session JSONL for that one turn g
- **[low]** builtin/run silently accepts absurd timeout_ms values and an empty command instead of returning invalid-argument feedback
  - file: /home/hieupth/Projects/prax/crates/plugins/prax-builtin-tools/src/run.rs
  - evidence: host3 (run4.log): all five hostile calls returned success (err=false, 'exit: 0'): command:"" runs an empty block and exits 0; timeout_ms:-1 and timeout_ms:"banana" silently fall back to DEFAULT_TIMEOUT=120s (run.rs ~121-124: `as_u64().map_or(DEFAULT_TIMEOUT, ...)`) with no invali
- **[low]** Step-budget stop is committed to the ledger with the wrong reason: TurnEnd{reason: MaxTokens}
  - file: /home/hieupth/Projects/prax/crates/plugins/prax-durable-react-agent-loop/src/driver.rs
  - evidence: drive_turn (driver.rs ~370-384): when steps > MAX_STEPS_PER_TURN the turn is closed with `TurnEndReason::MaxTokens` and hit_step_limit=true. MaxTokens semantically means token exhaustion; any replay/UI reading the ledger (or anything other than the in-process delegation path that
- **[low]** Service catalog is hand-maintained in three parallel string lists — a typo compiles and only breaks at boot (stringly-typed DI, DRY violation)
  - file: /home/hieupth/Projects/prax/crates/prax/src/lib.rs
  - evidence: The same knowledge lives as (a) KNOWN_SERVICES string constants (prax-contract/src/service.rs:238-261), (b) profile()'s (service, plugin) string pairs (~lib.rs 283-318), and (c) boot_stack's hand-written ReadinessProbe list (lib.rs ~121-135). Nothing ties the three together at co
- **[low]** ReactDriver is a 952-line god-object owning admission, prompt assembly, retry, tool settling, cancellation registry, crash repair and delta publishing (SRP strain)
  - file: /home/hieupth/Projects/prax/crates/plugins/prax-durable-react-agent-loop/src/driver.rs
  - evidence: driver.rs (952 lines) keeps one struct with run-keeper/backoff, step_request assembly, settle_tool_step ledger writes, the cancellation BTreeMap + CancelRegistration guard, resume/bracket repair, and the transient DeltaPublisher, plus re-exports of contract types (`pub use prax_c
- **[low]** boot_stack mounts builtin/skill/orchestration imperatively post-boot while everything else is plugin-registry driven (inconsistent assembly, OCP friction)
  - file: /home/hieupth/Projects/prax/crates/prax/src/lib.rs
  - evidence: boot_stack (lib.rs ~146-175) hardcodes BuiltinToolsPlugin and SkillPlugin prepare/apply calls plus a private mount_orchestration() for TaskTool/WorkflowTool, while all other capabilities go through PluginRegistry + TrustedProfile selections. Adding a post-boot tool means editing 
## Adversarial architecture reviewer — SOLID lens (SRP/OCP/LSP/ISP/DIP), read-only, all 24 cr
CASES: Read every crate end to end (~17.5k LoC): prax-contract (all 10 modules), prax-core (host/resolver/profile), composition root crates/prax, all 19 plugins, prax-tui, prax-scenarios, prax-user-sim. Lenses: (1) SRP — responsibility audit of the composition root, orchestration, sessions, gateway state; (2) OCP — extension paths for new tools (ToolImpl registration), new session event variants (Session
- **[high]** ToolImpl seam carries no caller identity — delegation tools mint phantom parents, making the subagent concurrency cap and depth ceiling unreachable dead code
  - file: /home/hieupth/Projects/prax/crates/prax-contract/src/tool.rs (286-293) + crates/plugins/prax-orchestration/src/task_tool.rs:95 + workflow_tool.rs:103 + manager.rs:152-206
  - evidence: invoke_with_session(&self, session: &SessionId, arguments) passes only a SessionId (tool.rs:286-293). TaskTool fabricates the parent per call: parent: AgentId(uuid::Uuid::new_v4()) (task_tool.rs:95); WorkflowTool does the same (workflow_tool.rs:103). SubagentManagerService::start
- **[high]** Compaction is a no-op for the model context: the agent loop folds history with a projection that ignores Compaction markers, while the compaction-aware fold exists only in tests
  - file: /home/hieupth/Projects/prax/crates/plugins/prax-sessions/src/projection.rs:22-46 vs crates/plugins/prax-compaction/src/project.rs:21-44; wired at crates/plugins/prax-durable-react-agent-loop/src/driver.rs:636
  - evidence: Two parallel folds of the same event vocabulary exist. prax-sessions::projection::fold has no Compaction arm — it replays every message forever. prax-compaction::project::fold honors markers (summary + post-cutoff tail) but its only consumers are prax-compaction's own tests (test
- **[high]** TUI interactive mode fails on every submit and its cancel is a no-op — the 'hunt fix' comment describes a fix that was never wired
  - file: /home/hieupth/Projects/prax/crates/prax-tui/src/app.rs:218-221 + crates/prax-tui/src/backend.rs:99-113,147,170-180
  - evidence: App::submit mints the session itself: self.session.get_or_insert_with(|| SessionId(uuid::Uuid::new_v4())) (app.rs:220), while the field doc claims it is 'minted by the backend on first submit (hunt: a fabricated uuid opened NOTHING)'. LocalBackend::new_session (backend.rs:99-113)
- **[high]** subagent-control InterruptTool always returns Forbidden (ownership checked against a freshly minted random uuid) and never interrupts anything; the whole crate is mounted nowhere
  - file: /home/hieupth/Projects/prax/crates/plugins/prax-tool-subagent-control/src/lib.rs:192-210
  - evidence: let some_owner = AgentId(uuid::Uuid::new_v4()); if !self.board.owned_by(&activation, &some_owner) { return forbidden(); } — a random uuid can never equal a bound owner, so every call denies, including the legitimate owner's; and the success path only formats a string ('interrupt 
- **[medium]** Executor's panic substitution is dead code: the Failed outcome keyed 'panicked' is dropped by the model-order reorder, so a panicking tool still vanishes on the model; the exclusive path has no isolation at all
  - file: /home/hieupth/Projects/prax/crates/plugins/prax-tools/src/executor.rs:128-152,158-169
  - evidence: On a worker panic the executor substitutes SettledCall { call: ToolCallId("panicked"), outcome: Failed{..} } (executor.rs:139-150) with a comment claiming this fixes the vanished-result attack. But results are reordered by matching results.iter().position(|(id,_)| *id == call.cal
- **[medium]** Composition root mixes four responsibilities: stack assembly, prax.toml/env config parsing, permission-policy authoring, and an LLM-backed Summarizer with embedded prompt text
  - file: /home/hieupth/Projects/prax/crates/prax/src/lib.rs:121-233,296-361,373-421,493-588
  - evidence: boot_stack/build_registry/profile (assembly) cohabit with FileConfig/load_config/route_config/load_toml (config I/O), serve_policy/permissive_policy (policy content belonging to prax-permission-policy), and LlmSummarizer (lib.rs:493-588: transcript flattening, the compaction prom
- **[medium]** DIP split: half the service seams are contract traits, half are plugin-owned concrete structs — so the codebase's own rule 'plugins must never depend on plugins' is false in the Cargo graph; prax-tools also carries a dependency it never uses
  - file: /home/hieupth/Projects/prax/crates/plugins/prax-sessions/src/core.rs:369-382 + plugin Cargo.tomls (prax-durable-react-agent-loop, prax-builtin-tools, prax-orchestration, prax-frontend-gateway, prax-tools)
  - evidence: Contract-trait seams exist for ModelClient, TerminalExecutor, ToolImpl, StepSelector, ChildTurnRunner, ApprovalDecider (each with the 'plugins never depend on plugins' rationale). But SessionCore (prax-sessions), ToolRegistryService/ToolExecutorService (prax-tools), SystemPromptS
- **[medium]** boot_stack's fail-closed transaction stops being fail-closed after Host::boot: any post-boot mounting or gateway-bind failure drops the Host without shutdown, leaking every spawned fiber
  - file: /home/hieupth/Projects/prax/crates/prax/src/lib.rs:121-200
  - evidence: Host's contract (prax-core/src/host.rs:80-82) says 'Dropping a Host does not tear it down — call shutdown()'. boot_stack returns early with `?` on builtin-tools apply failure (lib.rs:159-166), skill apply failure (168-173), mount_orchestration failure (175), or gateway bind failu
- **[medium]** The sandbox seam is published, required by the profile, and documented as 'mandatory preflight ... consumed by terminal and the workflow engine' — but no code consumes it, so no preflight is ever performed
  - file: /home/hieupth/Projects/prax/crates/prax-contract/src/service.rs:93-97 + crates/plugins/prax-sandbox-linux/src/lib.rs:124-153 + crates/plugins/prax-shell/src/terminal.rs (no reference)
  - evidence: grep for SandboxService/preflight outside the sandbox crate finds only the composition root publishing it (crates/prax/src/lib.rs:262-265) and the contract doc. The shell engine (terminal.rs run()) and the workflow engine never resolve prax/sandbox or call preflight, so every bui
- **[medium]** Shipped policy presets read_only() and workspace_write() target tool namespaces that no longer exist, so selecting them silently denies everything; doc examples teach the stale names
  - file: /home/hieupth/Projects/prax/crates/plugins/prax-permission-policy/src/policy.rs:109-133 + lib.rs:31-46
  - evidence: The presets reference tool-files/read, tool-files/write, tool-shell/bash — namespaces that were merged away ('Everything the old tool-shell/bash and aci/run pair did, merged' — prax-builtin-tools/src/run.rs:3; the real surface is builtin/read, builtin/run, skill/*, tool-subagent/
- **[medium]** Workflow engine's 'bounded wave' executes sequentially (width is a no-op), node settlements discard the DAG node id, and resume re-derives progress by count — while execute/resume duplicate ~50 lines
  - file: /home/hieupth/Projects/prax/crates/plugins/prax-orchestration/src/engine.rs:108-168,194-286 + crates/plugins/prax-orchestration/src/run.rs:113-129
  - evidence: The module doc promises 'bounded parallelism — ready nodes run up to a configurable width', but the wave loop calls manager.start() sequentially (engine.rs:130-160, 227-256) and manager.start runs the child executor to completion synchronously (manager.rs:204) — so EngineConfig::
- **[low]** Adding one session event variant requires synchronized edits to the enum, tag constant, and four wire.rs matches — shotgun surgery mitigated only by the Unknown-tag fallback
  - file: /home/hieupth/Projects/prax/crates/prax-contract/src/wire.rs:95-129,131-214,216-229,231-317 + crates/prax-contract/src/session.rs:348-520
  - evidence: tag_of, payload_of, surface_of, and data_from_wire each hand-match every SessionEventData variant; a new event touches session.rs (variant + tags const) plus all four functions plus (for family events) a From impl. The design is deliberate (closed wire vocabulary, non_exhaustive 
- **[low]** Session-aware tools' plain invoke() returns misleading refusals (SecurityDenied / InvalidInput) instead of the real behavior — substitutability trap created by the dual-entry seam
  - file: /home/hieupth/Projects/prax/crates/plugins/prax-builtin-tools/src/run.rs:258-262 + crates/plugins/prax-orchestration/src/task_tool.rs:127-129 + workflow_tool.rs:140-142
  - evidence: RunTool::invoke returns ToolOutcome::Failed{Error::SecurityDenied, 'run goes through the executor with a session context'} — a fake policy denial that is not a policy decision; TaskTool/WorkflowTool::invoke return InvalidInput for the same reason. Any caller that legitimately hol
## Adversarial architecture reviewer — anti-patterns lens (read-only) on /home/hieupth/Projec
CASES: Read the full source of prax-contract, prax-core, the prax binary crate, and 16 of the 18 plugins (sessions, tools, shell, builtin-tools, durable-react-agent-loop, frontend-gateway/state, orchestration in_process+manager+task_tool+subagents+engine-head, approval, permission-policy, agent-registry, system-prompt, compaction, tool-selector-cactus, mcp-manager, sandbox-linux, skill, llm-openai-provid
- **[high]** Sandbox service is a cargo-cult layer: contract claims 'mandatory preflight consumed by terminal and the workflow engine', but nothing in the workspace ever calls it
  - file: crates/plugins/prax-sandbox-linux/src/lib.rs
  - evidence: prax-contract/src/service.rs:93-97 documents Sandbox as 'Mandatory preflight ... consumed by terminal and the workflow engine. Absent enforcement fails closed', and boot requires it (prax/src/lib.rs:131 profile selects prax/sandbox; readiness probes it). A workspace-wide grep fin
- **[high]** Executor's panic substitute keys the Failed outcome with a fabricated ToolCallId("panicked"), which the model-order pass can never match — the panicked call still vanishes despite the backlog marking this FIXED
  - file: crates/plugins/prax-tools/src/executor.rs
  - evidence: executor.rs:128-152: on join Err the fix substitutes SettledCall { call: ToolCallId("panicked"), outcome: Failed } (line 140) because the real id was moved into the panicked thread closure. But the ordering pass (executor.rs:159-169) builds `ordered` only from ids found in batch.
- **[medium]** Composition root bypasses the plugin lifecycle it was built for: orchestration services are hand-wired in mount_orchestration while their publishing plugins (SubagentsPlugin, WorkflowService plugin, McpResources) are dead code, and two contract service slots have no provider at all
  - file: crates/prax/src/lib.rs
  - evidence: prax/src/lib.rs:204-233 constructs SubagentManagerService, WorkflowService and WorkflowEngine directly and registers TaskTool/WorkflowTool into the registry, outside any Cordis plugin/fiber — so prax/subagent-manager and prax/workflow-engine (declared in contract/service.rs:227-2
- **[medium]** ToolImpl's session seam carries no caller identity, so the durable effect ledger permanently fabricates agent/principal/parent ids
  - file: crates/prax-contract/src/tool.rs
  - evidence: The only session-aware hook is invoke_with_session(&SessionId, &Value) (tool.rs:286-293) — no AgentId, no PrincipalId. Downstream, tools that must ledger intents invent identity: prax-orchestration/src/task_tool.rs:95 writes parent: AgentId(uuid::Uuid::new_v4()) into the durable 
- **[medium]** UnknownEffect returned when the ledger refuses to open the transaction — a pre-dispatch refusal reported as 'dispatch may have happened'
  - file: crates/plugins/prax-builtin-tools/src/run.rs
  - evidence: run.rs:166-176: when checkpoint.begin_effect errors, the tool returns ToolOutcome::UnknownEffect with a fabricated OperationId and a smuggled diagnostic (local WithDiagnostics trait, run.rs:388-408, added precisely because the variant cannot carry the story). Contract/tool.rs:175
- **[medium]** Permission-policy presets target namespaces that no longer exist (tool-files/*, tool-shell/bash vs the actual builtin/*) — selecting a shipped preset silently denies every tool
  - file: crates/plugins/prax-permission-policy/src/policy.rs
  - evidence: policy.rs:109-133: read_only() allows tool-files/read, tool-files/search; workspace_write() allows tool-files/{read,search,write,edit} and asks on tool-shell/bash. The real tools register as builtin/read, builtin/run etc. (prax-builtin-tools/src/lib.rs:147-158, namespace "builtin
- **[medium]** Config loading is a silent catch-all: an unparseable prax.toml is indistinguishable from no config, and an unknown selector engine silently disables selection
  - file: crates/prax/src/lib.rs
  - evidence: lib.rs:418-421: load_toml returns None 'when absent or unparseable — every consumer falls back to defaults', so a syntax error in prax.toml silently boots the whole default stack (default route, port 7481, no token) while the operator believes their file is in force; route_config
- **[medium]** Per-step O(N) rebuilds of derived state: projection re-folds the entire log and events(None) clones it on every read — quadratic turn cost across driver, gateway and compaction
  - file: crates/plugins/prax-sessions/src/core.rs
  - evidence: core.rs:343-345: projection() runs projection::fold over ALL events each call (cloning every message); core.rs:296-307: events(None) clones the whole event vector. The driver calls both per step (driver.rs:636 handle.projection().messages in step_request; driver.rs:909 last_user_
- **[medium]** The wire codec hand-maintains five parallel mappings over SessionEventData — adding one event variant touches five sites plus a magic-number catalogue test
  - file: crates/prax-contract/src/wire.rs
  - evidence: One new SessionEventData variant requires edits in: the tags const table (session.rs:474-520), tag_of (wire.rs:95-129), payload_of (wire.rs:131-214), surface_of (wire.rs:216-229), and data_from_wire (wire.rs:231-317) — five hand-synchronized match arms in the module the durable l
- **[low]** boot_stack's post-boot mounting sits outside the fail-closed boot transaction: failures after Host::boot return leak the live fibers instead of rolling them back
  - file: crates/prax/src/lib.rs
  - evidence: prax-core documents boot as 'one fail-closed transaction ... any failure disposes already-spawned fibers in reverse spawn order' (core/host.rs:17-32). But prax/src/lib.rs:121-200 performs the builtin-tools apply, skill apply, mount_orchestration, and gateway bind after Host::boot
- **[low]** Gateway bearer token is configured by round-tripping through the process environment: main.rs set_var -> GatewayState::new re-reads env
  - file: crates/prax/src/main.rs
  - evidence: main.rs:51-53 writes FileConfig.token back into the environment (`unsafe { std::env::set_var("PRAX_GATEWAY_TOKEN", token) }`) solely so gateway/state.rs:137 can read `std::env::var("PRAX_GATEWAY_TOKEN")` at construction. Configuration travels via a hidden process global between t
- **[low]** ViewTool stores a raw PathBuf and rebuilds a WorkspaceRoot on every invoke while all five sibling file tools store the confinement type
  - file: crates/plugins/prax-builtin-tools/src/view.rs
  - evidence: view.rs:23-31 holds `root: PathBuf` and view.rs:44 constructs `crate::files::WorkspaceRoot::new(self.root.clone()).resolve(path)` per call, whereas ReadTool/WriteTool/EditTool (files.rs:84-121), FindTool and SearchTool all take WorkspaceRoot directly — and the mounting site even 
- **[low]** Durable approval/operation binding hashes use std DefaultHasher — an algorithm the standard library explicitly does not stabilize — for digests persisted in the log
  - file: crates/plugins/prax-builtin-tools/src/run.rs
  - evidence: run.rs:370-375: arguments_hash builds the operation_hash with std::hash::DefaultHasher; the same string is the ApprovalEvent binding (contract/approval.rs:47-49: 'a frontend approves a HASH ... a decision made against this digest is replayable and mismatch-proof') and the durable
- **[low]** AttemptId vocabulary is cargo-culted: the driver hardcodes AttemptId(1) on every commit, so the contract's retry-per-attempt rule is unimplemented dead vocabulary
  - file: crates/plugins/prax-durable-react-agent-loop/src/driver.rs
  - evidence: contract/session.rs:38-40: 'one AttemptId per model call within a step — a retry inside a step gets its own AttemptId'. The driver writes `attempt: prax_contract::session::AttemptId(1)` at every site (driver.rs:430, 522, 662, 702) including after run_keeper retries the same step 
- **[low]** Agent registry admission state is write-only and unbounded: the inbox queue has no production drainer and the idempotency set grows forever despite the contract's 'bounded retention policy'
  - file: crates/plugins/prax-agent-registry/src/registry.rs
  - evidence: registry.rs:60-66 Inner { agents, admitted: BTreeSet, inbox: Vec }; submit() (registry.rs:169-192) inserts into both, but grep shows drain_inbox/inbox_len have zero callers outside the registry crate — the gateway spawns turns directly (state.rs:274-289) without ever pumping the 
- **[low]** Contract LlmRequest carries two contradictory zero-timeout policies in the same type: validate() rejects zero, effective_timeout() silently substitutes the default
  - file: crates/prax-contract/src/llm.rs
  - evidence: llm.rs:158-188: effective_timeout() maps timeout 0 to DEFAULT_TIMEOUT ('for callers that want the request normalized'), while validate() rejects 0 as 'an EXPLICIT contract violation ... never silently substituted' and llm.rs:127-130 declares the same rule; the provider enforces o
## Adversarial architecture reviewer — over-engineering lens (speculative generality, dead se
CASES: Read all 24 workspace crates (crates/ + crates/plugins/). (1) Enumerated all 12 pub traits and counted production vs test impls. (2) Traced each named suspect: SelectorEngine (1 prod impl; promised Needle/cactus engine absent from tree; double seam with contract StepSelector; disabled at every shipped callsite), EventSink (2 prod impls — JsonlSink + InMemorySink — CLEARED), ToolSink (does not exis
- **[high]** Subagent safety machinery (depth ceiling, per-parent concurrency, child ceilings) is defeated by the only production wiring — fabricated parent id, constant depth
  - file: crates/plugins/prax-orchestration/src/task_tool.rs
  - evidence: task_tool.rs:95 mints `parent: AgentId(uuid::Uuid::new_v4())` per call instead of the real delegating agent, and the sole mount site prax/src/lib.rs:215-220 passes `TaskTool::new(..., 1, Budget::default())` — depth is the constant 1 forever. Consequences: manager.rs:147's runaway
- **[high]** Compaction is wired end-to-end but its output never reaches the model: two parallel projection folds, the compaction-aware one has zero production callers
  - file: crates/plugins/prax-compaction/src/project.rs
  - evidence: The driver builds every model request from handle.projection() (crates/plugins/prax-durable-react-agent-loop/src/driver.rs:636), which folds via crates/plugins/prax-sessions/src/projection.rs:20-38 — that fold matches `_ => {}` for SessionEventData::Compaction, so the marker chan
- **[medium]** Tool-selector stack: two abstraction layers for one heuristic that is disabled at every shipped callsite; the advertised second engine does not exist
  - file: crates/plugins/prax-tool-selector-cactus/src/selector.rs
  - evidence: SelectorEngine (selector.rs:21) has exactly one production implementation (HeuristicSelector); the lib.rs docs promise the 'production target' Cactus Needle engine but no needle feature, dependency, or binding exists anywhere in the tree (grep: only doc prose). ToolSelectorServic
- **[medium]** Placeholder services shipped, booted, and required with zero consumers (prax/sandbox, prax/mcp-manager) plus four dead catalogue entries
  - file: crates/plugins/prax-sandbox-linux/src/lib.rs
  - evidence: SandboxService::preflight has no consumer outside its own tests (grep: only sandbox-linux internals + boot registration) and can only ever answer 'unconfined'; McpManagerService (crates/plugins/prax-mcp-manager/src/lib.rs — configure() always errors, servers always empty) is neve
- **[medium]** Durable crash-recovery machinery with no production entry point (driver resume, workflow resume/reconciliation, tool retire, checkpoint classify)
  - file: crates/plugins/prax-durable-react-agent-loop/src/driver.rs
  - evidence: ReactDriver::resume (driver.rs:292-330, deterministic bracket repair + continue) is called only by tests (tests/chat.rs:298); neither the CLI, TUI, gateway, nor scenarios resume open turns at startup. WorkflowEngine::resume (crates/plugins/prax-orchestration/src/engine.rs:194-263
- **[medium]** Dead and stale permission-policy surface: presets govern namespaces that no longer exist; child-ceiling API unused
  - file: crates/plugins/prax-permission-policy/src/policy.rs
  - evidence: Policy::read_only() (policy.rs:109-118) has zero callers anywhere in the workspace. Policy::workspace_write() (policy.rs:122-138) and danger_full_access() are test-only, and their rules target `tool-files/read|search|write|edit` and `tool-shell/bash` — namespaces NO shipped tool 
- **[medium]** Config knobs nobody sets: with_config, StorageMode::Injected, EngineConfig.width, Budget.*, CompactionPolicy.* are default-value-only at every callsite
  - file: crates/prax-core/src/profile.rs
  - evidence: ProviderSelection::with_config (profile.rs:60-67) — zero callers; every selection ships Value::Null through the entire JSON-config factory path (resolver.rs:40, prepare_plugin_json), so the per-plugin config pipeline carries data no one ever populates. StorageMode::Injected / Ses
- **[low]** Dead per-event wire metadata: DerivedSurface/SurfaceOp written by every producer, read by nothing
  - file: crates/prax-contract/src/session.rs
  - evidence: Every message-carrying event hardcodes `surface: DerivedSurface { op: SurfaceOp::Append, source_event_seqs: vec![] }` (driver.rs:666,706,767,788; project.rs:123,228; tests/docs) — no SurfaceOp::Replace exists anywhere, and grep finds zero readers of `.op` or `source_event_seqs` i
- **[low]** Boot declares every service three to four times; TrustedProfile.required is always mechanically identical to selections
  - file: crates/prax/src/lib.rs
  - evidence: boot_stack states each service in profile() selections (lib.rs:297-314), again in `required` (lib.rs:315 — literally `selections.iter().map(...)`), and again in the typed readiness probe vec (lib.rs:130-141); KNOWN_SERVICES (prax-contract/src/service.rs:238) restates the catalogu
- **[low]** TUI streaming seam is premature: the only production backend emits one synthetic note per turn and never streams
  - file: crates/prax-tui/src/backend.rs
  - evidence: ChatBackend::run_turn's `sink: &mut dyn FnMut(Block)` (backend.rs:30) exists to stream interim blocks, but the production impl LocalBackend calls it exactly once with a synthetic `Note("turn settled")` (backend.rs:155-163) — on the real stack the TUI never renders tool calls or t

## FIX STATUS (waves 1–2, through this commit)

**Wave 1 (a356ade) — 10 findings:** RT-1 state-file (critical), RT-2 operator-env
inherit (critical ×5 dup reports), RT-3 real panic call id, RT-6 malformed-args
settlement, RT-7 registry-miss message, executor scheduling barrier + panic-join,
view underflow/size bound.

**Wave 2 — 53 more of the 80 open (7 module fix agents + orchestrator follow-up):**

- **llm-provider-wire (6):** assistant `tool_calls` now precede `role:tool`
  results on the wire (CRITICAL — strict OpenAI backends rejected every
  multi-step turn) · SSE buffers raw bytes and decodes completed LINES, so a
  multibyte character split across TCP chunks can no longer become U+FFFD ·
  malformed model tool-call arguments travel raw for the driver's settlement
  instead of killing the turn · `prax_is_error` removed (standard content
  naming only) · `LlmRequest::effective_timeout` deleted (validate() is the
  one policy).
- **sessions (5):** batch append is ONE buffer with rollback-to-pre-length ·
  torn-tail recovery reads bytes (invalid UTF-8 tail truncated, not fatal) ·
  double-settle refused (`AlreadySettled`, incl. replayed settlements,
  concurrent races) · concurrent `open` shares one handle (duplicate seqs
  impossible) · replay validates seq contiguity.
- **TUI (3+):** turns run on a worker thread with mpsc streaming (submit no
  longer blocks the frame loop; panic settles as a visible error) · the
  backend mints the session (`new_session`) and cancel targets ITS agent —
  no more fabricated uuid / nil-agent no-op · Esc works in Working mode ·
  transcript selects VISUAL rows (wrapped tails stay pinned above the fold)
  behind an FNV-keyed render cache.
- **scenarios (14):** every harness-validity hole closed — unconditional
  asserts now read final_text/files, zero-tests-run no longer counts as
  no-regression, deletion "fixes" rejected, re-execution asserts (s5/s6/s10),
  errored scenarios render as FAIL rows, `--only` writes scoped reports,
  2400s global budget with incremental report rewrites.
- **gateway / orchestration / approval (4):** a failed gateway turn appends a
  durable SystemMessage note (was `let _`) · subagent cap check+reservation
  in ONE lock scope (8/8 racers admitted → exactly 1) · `SpecError::Parse`
  carries serde's detail (was collapsed to Empty) · approval appends the
  audit event BEFORE mutating the record.
- **boot / shell / leftovers (11):** readiness probes cover all required
  services · config loading warns on parse errors / unknown selector engine ·
  gateway+permissive pairing refused · the whole post-boot transaction shuts
  the host down on failure · LlmSummarizer degrades without a multi-thread
  runtime · run validates empty command / malformed / over-ceiling timeouts ·
  stable published FNV-1a operation digests · ledger refusal settles Failed
  (not UnknownEffect) · session-less run invoke refuses honestly · ViewTool
  stores the confinement type · view windows through files of any size
  (8 MiB scan cap, honest "at least N" counts).
- **subagent / skill (3):** interrupt ownership derives from the caller
  session's durable ledger (was: always Forbidden vs a random uuid) · list
  schema declares no args / interrupt requires `activation` · unreadable
  skill resources render `UNAVAILABLE` markers instead of silent omission.

**Orchestrator follow-up (7 fixes + 1 new bug):** `Error::ExecutionFailed`
contract arm (non-zero exit is no longer a vacuous InvalidInput) ·
**executor-level policy gate** — contract seam `prax/policy-gate` +
`ToolImpl::self_gated()`: the policy now bounds EVERY dispatched call (Deny
refuses, Ask passes only to self-gated tools), not just builtin/run ·
`write` 1 MiB content cap · schema parameters carry descriptions with UNITS ·
deleted-cwd recovery in the terminal engine (restart from the baseline and say
so) — which surfaced a **new bug**: captured `PWD` was re-exported from
tracked env and lied to `pwd` (PWD/OLDPWD are never re-exported now) ·
`WorkflowEvent::NodeSettled` gained `detail` (DAG node id + child stop/error
text) · `run_turn_blocking` refuses a current-thread runtime instead of
panicking in `block_in_place`.

**TALLY: 63 of 90 fixed; 27 open — all architecture / contract-design level,
each carried with a proposal:**

1. DIP: hoist the remaining service seams into prax-contract traits so no
   plugin depends on a plugin (SessionStore/SessionCore, SessionPersistence,
   ToolRegistry/ToolExecutor, SystemPrompt; drop prax-tools' unused dep).
2. TUI streaming: give ReactDriver a per-turn event seam (`run_turn_with_sink`
   or a journal-tailing subscription); the UI plumbing already carries it.
3. Resume redesign (#54 residue): engine width no-op, count-based
   re-derivation, real DAG node ids in settlement records.
4. boot_stack OCP: registry/plugin/model overrides for downstream consumers.
5. One typed service catalogue replacing the three hand-maintained lists.
6. Composition-root split: config I/O / policy authoring / summarizer into
   their own modules.
7. Orchestration as a real publishing plugin (not imperative post-boot mounts).
8. Summarizer async contract (drop the block_in_place nesting for good).
9. Interrupt that actually interrupts: `SubagentManagerService::interrupt`
   (cancel child token) + caller AgentId threaded through `ToolImpl`
   (contract ripple across executor, driver, every tool).
10. Backlog standbys: RT-4 cancel-interrupts-in-flight-shell (token plumbed
    into the engine), RT-5 parent-symlink walk (sandbox scope),
    prompt-discipline duplication, driver/boot god-object splits.
