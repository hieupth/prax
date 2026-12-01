# 0006. Cross-platform, pure-Rust tools and shell

- Status: accepted on 2026-12-01. Items 1, 3 and 4 are the owner's answers. Item 2 was accepted
  with the sandbox, whose rule 6 is "no helper program". The shape of the sandbox was accepted
  too, with the owner's addition: "sẽ test trước linux sandbox trong giai đoạn đầu". The
  points listed at the end are details for the sprints.
- Date: 2026-12-01
- Decided by: the owner

## Context

The owner: "Tools, shell ưu tiên viết thuần rust để hỗ trợ đa nền tảng". In v1 the shell engine
spawned `bash` and used `nix` at 26 call sites, and the sandbox relied on the external binary
`bwrap`; both ran on Linux only. View, search and edit were already in-process Rust.

## Decision

1. Target platforms: Linux, macOS, Windows.
2. "Pure Rust" means no external helper program is shipped or required: not `bwrap`,
   `sandbox-exec`, `setsid`, `script`, `grep` or `ripgrep`. View, search, edit, create, the
   process engine and the sandbox are Rust code that reaches the platform through Rust crates.
3. The shell is a Rust engine that owns processes, working directory, environment, timeouts,
   child-tree termination and background tasks. Commands execute in the operating system's
   shell: bash or zsh on Linux and macOS, PowerShell on Windows.
4. The edit guardrail runs in process (ADR 0003).

Item 2 spells out the owner's "pure Rust" from the options the owner chose (the OS's shell, no
external linter). A stricter reading with no platform FFI at all is not possible for a sandbox.

## Sandbox

The owner asked on 2026-12-01: "sandbox như thế nào? làm sao để sandbox đc trên cả linux, macos
và windows?"

What it is here: a boundary that the operating system puts around the commands the agent runs
and everything they start. The tools that run inside the prax process (`view`, `edit`) do not
pass through it. Permission governs those (ADR 0011).

There is no mechanism common to the three systems. What three harnesses do, read on
2026-12-01 in `packages/sandbox` of `deepseek-harness` and in the documentation of the other
two:

| Harness | Linux | macOS | Windows |
|---|---|---|---|
| `deepseek-harness` | bubblewrap, then Landlock | Seatbelt | A restricted token and ACL entries, reported `partial` |
| Claude Code | bubblewrap, in a network namespace | Seatbelt | None on native Windows: "To use the sandbox on a Windows machine, run Claude Code inside a WSL2 distribution." |
| Codex | bubblewrap, or a bundled helper that needs unprivileged user namespaces | Seatbelt, "out of the box" | "The native Windows sandbox" in PowerShell. The page read does not name its mechanism. |

What `deepseek-harness` decided (the READMEs of `sandbox`, `sandbox-local` and the notes of
2026-07-06 and 2026-08-08):
- Three modes: `read-only`, `workspace-write` and `danger-full-access`.
- File effects are the whole vocabulary: "the seam expresses no network, process, syscall,
  device, or credential restrictions."
- It fails closed. A mode that no backend can enforce fails with `SANDBOX_UNAVAILABLE` instead
  of running the command unconfined.
- Every call reports `full` or `partial` enforcement.
- A denied command may be retried once, one mode wider, after the user approves.
- Windows: `CreateRestrictedToken` with `WRITE_RESTRICTED`, the token lowered to Low integrity,
  and ACEs added to the workspace and a private temp directory. Reads stay those of the
  caller, so no read grant is needed. That is why it rejected AppContainer. It is `partial`,
  because an NTFS hard link aliases one file across paths. It costs an ACL change on the
  workspace, which "walks every descendant immediately — tens of seconds on large workspaces".
- The sandbox mode is one knob and the approval policy is another. Sandbox and permission are
  independent.

Claude Code: the sandbox is opt-in. By default, "when the platform doesn't support the sandbox
or the dependency check at startup fails, Claude Code runs commands without sandboxing";
`sandbox.failIfUnavailable` makes it exit instead. In its bypass mode, "The sandbox still
applies in bypass mode — the mode only changes approvals, not the boundary".

The agent's proposal, accepted by the owner on 2026-12-01 with one addition, that the Linux
sandbox is tested first:
1. **One interface, three backends.** `sandbox` in `plugins/runtime` answers "run this command
   under this mode" with how to start it, or an error. The shell plugin asks it for every
   command.
2. **Three modes**, the names all three harnesses share.
3. **Sandbox and permission are two independent knobs.** `--dangerously-skip-permissions` turns
   off the questions only. The sandbox stays. Whoever wants no sandbox selects
   `danger-full-access`.
4. **Fail closed**, as `deepseek-harness` does.
5. **A denied command may be retried once, one mode wider, after the user approves.** That
   approval goes through the permission layer of ADR 0010.
6. **Under rule 2 of this ADR, nothing is a helper program.** Linux calls Landlock for files
   and seccomp for the network, without bubblewrap: no private process namespace, and a kernel
   of at least 5.13. macOS applies Seatbelt from the prax process before it starts the command.
   Windows calls the restricted token and Job Object APIs directly and reports `partial`.

- **The Linux sandbox is built first**, and its tests are the proof of it. The owner on
  2026-12-01: "sẽ test trước linux sandbox trong giai đoạn đầu", and then "Ko thí nghiệm", so
  there is no experiment apart from the build. Hypothesis: prax can confine a command in
  process, with no helper program. Landlock lets it write only in the workspace and a temp
  directory, and seccomp stops it from opening a network socket. Check 9 of milestone 1 is the
  proof. If it fails, the owner decides between shipping without a sandbox on that kernel and
  allowing a helper program, which would change rule 2 of this ADR.
- The network is restricted on Linux and macOS, the agent's proposal that the owner did not
  object to. `deepseek-harness` does not restrict it, the other two harnesses do, and a
  restricted token on Windows cannot.
- Orphan tracking on macOS has no subreaper. Process-tree ownership on Windows has no process
  groups, and the Job Object is the candidate.
- How macOS and Windows are verified: this machine runs Linux only. Their sandbox backends
  come in the milestone for those platforms.

Not read in `deepseek-harness`: the READMEs of `sandbox-windows-acl`, `bash-sandbox`,
`pwsh-sandbox` and `fs-sandbox`, and `docs/subsystems/sandbox.md`. Not built: any of it.

## Consequences

- Nothing has to be installed beside prax for the tools to work.
- Three backends for the shell engine and the sandbox are new work.
- Without bubblewrap, Linux has a weaker boundary than `deepseek-harness`, whose commands
  cannot see the processes of the machine.
