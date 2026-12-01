# 0004. Every UI only through the gateway

- Status: settled for now on 2026-12-01. The owner: "tôi nghĩ những phần này tạm chốt như vậy,
  nếu trong quá trình implement mà bị thiếu hay ko phù hợp thì chúng ta sẽ thiết kế tiếp ở các
  sprint sau". What is missing or unfit is designed in the sprint that meets it. Nothing in
  this ADR has been run.
- Date: 2026-11-29 (stated as absolute), reconfirmed for v2 on 2026-12-01
- Decided by: the owner. Where the agent first proposed something else, the text says so.

## Context

The owner set this invariant on 2026-11-29 and rejected every exception to it. In v1's final
state the TUI was already a gateway client: its dependencies were `prax-gateway-client` and
`prax-contract` plus UI crates, and it could run in its own process. The owner's first layout
put the gateway in `crates/core/api` and the TUI under `crates/plugins/ui`; both were moved for
this invariant.

## Decision

### 1. The invariant, and the ways to run `prax`

Every program outside the engine that needs the agent reaches it only through the gateway, over
HTTP + SSE. Nothing else does: a plugin inside the engine goes through cordis (ADR 0001, point
1.3), and a command that only reads or writes configuration files needs no gateway.

| Command | What runs |
|---|---|
| `prax --tui` | The instance and the TUI in one process. The TUI connects over HTTP + SSE on loopback like any client; nothing bypasses the gateway. `prax` hands it the address and the token in memory, once the gateway is Active (ADR 0001, point 1.5). |
| `prax -p "<prompt>"` | The instance and a one-shot client through the gateway. The client sends the prompt, prints the session's records as plain lines on stdout, and `prax` tears the instance down when the turn ends. |
| `prax` with neither | The instance and its gateway, waiting for clients. That is what tests drive and what a future web UI connects to. |

- In v1, `-p` ran in-process, which was an exception to the invariant. Through the gateway it
  needs the gateway up, so it fails where v1's did not if the gateway cannot start. A port
  assigned by the operating system removes the one usual cause. What it buys is one path for
  every test and one entry into a running instance.
- The agent's readings, put to the owner and not objected to: leaving the TUI stops the
  instance, as in v1 where each process owned its engine, and a turn in flight is stopped and
  closed in the session log (ADR 0009). While the TUI owns the terminal, the instance's logs go
  to the log file and not to the screen.
- Left to the permission ADR: `-p` has no screen to ask for an approval on.

### 2. A client

A client is a program that talks to the gateway from outside: the TUI, `user-simulation`,
`scenarios`, a future web UI.

- It reaches the gateway through the gateway's `client` crate, a library and not a program, and
  depends on `contract` for the types carried on the wire. On no other plugin crate and on no
  engine crate. Cordis is in its dependency tree through `contract`. (An earlier draft said a
  client does not depend on cordis. That was the agent's error, corrected on 2026-12-01.)
- The client half and the TUI are plain Rust, with no cordis `Context`. Decided by the owner on
  2026-12-01, over the agent's advice to make the TUI a Cordis tree. `deepseek-harness` makes
  its browser client a Cordis tree; the wire is the same either way.
- `core/prax` depends on `clients/tui` for the `--tui` entry (ADR 0005, rules 1 and 3).
- Not built: whether the TUI loop and the engine share one tokio runtime without one blocking
  the other.

### 3. Three crates

`crates/plugins/gateway/` holds three sibling crates, accepted by the owner on 2026-12-01:
`protocol` (envelopes, stream frames, event frames, error codes), `client` (the client half) and
`server` (the host half, the cordis plugin). `crates/clients/` holds only `tui`. One Rust crate
cannot be two-sided the way the packages of `deepseek-harness` are. The payloads inside the
envelopes are the `contract` types.

### 4. The protocol

**It imitates `deepseek-harness` at `39163dd`, in full, and is carried over SSE.** The owner on
2026-12-01: "Đừng làm gọn lại, hãy bắt chước nó đi. Chúng ta nên định nghĩa protocol dựa trên nó
trong crates gateway của chúng ta", then "chúng ta tạm thời chỉ học chuẩn của nó thôi, còn
chúng ta nên ở lại SSE. Sau này mỗi instance prax chạy chúng ta sẽ có 1 origin riêng chứ ko dồn
hết 1 instance". `39163dd` is the head of the local clone, dated 2026-11-13. The agent had
advised a reduced version and a WebSocket, and withdrew both.

**The wire is JSON.** The owner asked whether it could be protobuf, so that clients in other
languages could talk to prax. Protobuf describes the shape of messages and generates code for
many languages. It does not describe the behaviour of a protocol, which is written by hand in
every language with or without it. It does not fit what is decided: SSE carries text, the wire
imitates the JSON of `deepseek-harness`, the stream carries the JSONL records, and one
definition in `contract` holds the door and the `ui` mark, which protobuf cannot express.

**Goal (the owner, 2026-12-01): the wire has a published description, so that a client can be
written in another language.** The way agreed: the types in `contract` yield a JSON Schema,
other languages generate theirs from it, and the link-time table lists every `ui` operation. The
command that prints the description is built when a client in a second language exists, and not
before.

**Where each layer of `deepseek-harness` lives in prax** (part 1, agreed on 2026-12-01):

| Layer there | In prax |
|---|---|
| `webserver` | `gateway/server` |
| `connection`, two-sided | Its types in `gateway/protocol`, its host half in `server`, its client half in `client` |
| `gateway`, two-sided | Its frames in `protocol`, its host half in `server`, its client half in `client` |
| `typert` | Replaced by the line on the definition and the macro (section 5) |
| `remotes`, the allowlist of forwarded events | Replaced by the `ui` mark |
| controllers, the business APIs | None. The plugins of prax provide the operations through `contract`, and the gateway calls a service or listens to an event as any plugin does |

The session-side code of a client lives in `gateway/client`.

**The carrier is SSE.** HTTPS is skipped for now and the ceiling of about six connections per
origin is accepted (the owner, 2026-12-01). Two rules go with SSE; the agent proposed them and
part 5 below designs them: each client holds one SSE connection and every logical stream rides
on it, told apart by `streamId`; and a frame leans on no field of SSE (`id:`, `event:`,
`retry:`) and travels only in `data:`, so that a later WebSocket carrier stays cheap.

**A deployment goes behind a reverse proxy** (the owner's plan, 2026-12-01). It is the shape
`deepseek-harness` documents in `docs/user/guide/public-deployments.md`: the process serves on
a loopback port and knows nothing about the address browsers use; the proxy in front owns the
public host name, TLS and the path prefix. That guide asks for:
- `--trusted-host`, which names the authority browsers use. The fence admits loopback, the
  listener's own bind address and the named authorities. Under any other `Host` every API call
  is 403, "however correct the proxy is".
- `--public-url`, which only advertises the address and admits nothing.
- A proxy that preserves the browser-facing `Host`, strips the mount prefix, forwards upgrades,
  rewrites the cookie scope and redirects the bare mount.
- A listening port restricted to the proxy or its network, because neither the fence nor the
  URL protects it.
- `deepseek-harness` never obtains or renews a certificate.

So the connection part of the protocol carries three things from the start: the trusted-host
setting, the public URL, and proxy-friendly event headers (a periodic keep-alive line, and the
header that tells a proxy not to buffer). A proxy that serves HTTPS speaks HTTP/2 to browsers,
so the accepted ceiling goes away for them.

### 5. Declaring an operation

The owner ruled out a fixed list of methods on 2026-12-01: "việc lập danh sách cố định ko phải
là điều tốt. Plugin cũng đã có contract, service và event rồi. Làm sao để tinh gọn đây?".
`deepseek-harness` has no central list either: the mark sits on the method (`@Remote`), and an
unmarked method "cannot be called through `ctx.remote`". None of this has been run.

- **One definition, said once.** An operation is defined once in `contract`, and on that
  definition one line names the door for plugins and whether a UI may use it. The names and the
  syntax are illustrative: `#[op(service)]` for plugins only; `#[op(service, ui)]` when a UI may
  call it; `#[op(event)]` when only plugins are told; `#[op(event, ui)]` when a UI is told too.
- **The door is said on the definition.** ADR 0001, point 1.3 first had the plugin choose it
  when it registers; amended there on 2026-12-01. The two conditions of that point stand.
- **Whether a UI may answer is read, not listed.** An event with an output is answerable, which
  is the `waterfall` of `deepseek-harness`; one without is one-way, its `emit`.
- **Why the `ui` mark is opt-in.** `contract` also holds operations between plugins that a UI
  must not reach. A shell operation reached directly from a UI would skip the permission check.
- **The client writes no code per operation:** `client.call::<Prompt>(args)`.
- **A macro writes the few lines per operation.** They cannot be avoided: cordis hands out the
  arguments of an event only to code that names its type (`on::<E>`, `emit::<E>`), and its
  observation API records only that a dispatch happened.
- **The entries reach the gateway by collection at compile time** (the owner, 2026-12-01, over
  registration at start, which needs the gateway up first). Each definition with `ui`
  contributes one entry to a table that is in the binary, and the gateway reads the table when
  it starts. A plugin disabled in configuration leaves its definitions there with no provider,
  so a call fails. Two crates do this with linker sections: `linkme` 0.3.38 documents Linux,
  macOS and Windows; `inventory` 0.3.25 documents Linux on its front page. Neither is chosen or
  tried, and the table must be proved on each platform in a sprint. `linkme` notes that
  JetBrains's Rust IDE misparses a slice declaration.
- **Two defaults of the agent, put to the owner and not objected to.** The name on the wire is
  read from where the definition stands, so `Prompt` under `contract/session` is
  `session/prompt`, as `deepseek-harness` posts to `/api/<namespace>/<method>`. And the fields
  of the definition are the named arguments.
- Where the macro lives is a layout question (ADR 0005).

### 6. A call

Agreed on 2026-12-01, from `rpc.ts`, `client/rpc.ts`, `remote-error-codes.ts`,
`docs/api-gateway.md` and the gateway README of `deepseek-harness`.

- A call is `POST /api/<name>` with `{"type":"client-request","rpcId","method","payload"}`, and
  the payload holds only `{ "args": { ... } }`. The answer is
  `{"type":"server-response","rpcId","result":{"ok":true,"value"}}` or
  `{"ok":false,"error":{"code","message","details"}}` in the same envelope.
- The client mints `rpcId` and the answer echoes it. A mismatch is a transport failure.
- A business failure rides HTTP 200 inside `error`. Another status is a transport failure or a
  refusal at the door.
- The gateway checks `args` name for name and value for value before it calls anything.
- No per-call timeout was found in the code of `deepseek-harness`. A call waits until it
  returns or the client goes away. A dropped request cancels the handler, and the client
  answers `gateway/cancelled` when its own caller aborts.
- Error codes. `deepseek-harness` declares each gateway code with its details in one map, and a
  business package owns its own codes. The codes prax answers with for a call:
  `gateway/bad-request`, `gateway/method-unavailable`, `gateway/service-unavailable`,
  `gateway/input-invalid`, `gateway/internal`, `gateway/cancelled`. Others come with later
  parts: `gateway/peer-disposed`, `gateway/interactions-forbidden`,
  `gateway/invocation-unavailable` in parts 3 and 11, and `gateway/protocol`,
  `gateway/uplink-overflow`, `gateway/carrier-lost` in part 5. Not producible without `typert`:
  `gateway/binding-invalid`, `gateway/context-failed`, `gateway/context-not-found`,
  `gateway/context-unavailable`, `gateway/provider-mismatch`, `gateway/signature-invalid`,
  `gateway/result-invalid`, `gateway/ambiguous-endpoint`, `gateway/definition-unavailable`. Its
  three `lookup` codes become business codes in prax, because the plugin that provides an
  operation resolves a session id itself. A plugin names a business code `<area>/<name>`.

## To design in the sprint that implements it

The parts not yet agreed, in the order they build on each other, with what is already known.

3. **Trust and identity.** There: the fence on `Host` (loopback, the listener's own bind
   address, `trustedHosts`) and on `Origin` (the same authority), `sec-fetch-site: cross-site`
   refused, 403 and 401; authentication that admits a `Peer` with a `principal` and
   `interactions` of `answer` or `none`; for browsers, a token plugin with cookies and signed
   entry URLs. To decide: the two settings of section 4, and which of the browser pieces prax
   needs. The token itself is ADR 0015, which the owner raised on 2026-12-01.
4. **Connection generation and retries.** There: `$events` is the only source of a generation;
   the first item is `ready` with a `clientId`; a warning at 3 s and giving up at 15 s; retries
   with jitter under caps of 0.5, 1, 2, 4, 8 and 10 s; `offline` and `online` of the browser.
   To decide: the same on SSE, where opening `$events` is opening the connection.
5. **Streams on SSE.** There: one multiplexed socket; the client frames `open`, `item`, `end`
   and `cancel`; the host frames `item`, `error` and `end`; an inbox of 262144 bytes; a ping
   every 2 s; `permessage-deflate`. To decide: `open` and `cancel` by POST, an uplink by POST
   or none, a keep-alive line in place of the heartbeat, the two rules of section 4, and how a
   method that streams is declared.
7. **Forwarded events.** There: the frames `ready`, `emit {event, args}`, `waterfall {eventId,
   agentId, request}` and `cancel {eventId}`; the client answers by `$events/result` with
   `clientId`, `eventId` and an outcome; the first answer wins; a pending one is replayed to a
   new generation; a notice is not replayed. In prax the definitions marked `ui` replace the
   allowlist.
8. **The three stream kinds on the client.** There: `RemoteStream` retries once on
   `gateway/carrier-lost`; `RemoteSnapshotStream` opens with one snapshot, then deltas;
   `RemoteJournalStream` follows before it pages, and removes overlap and repairs a gap. To
   decide: their shape as plain Rust.
9. **The session journal.** There: `follow` sends a complete snapshot first and on every
   reconnect ("the protocol has no `afterSeq`"); `page` and `events` read a window clipped on
   message boundaries; `control` is a snapshot stream; a read never wakes an agent. To decide
   with ADR 0009: the records, and whether a reconnect sends a snapshot or replays after a
   cursor.
10. **Content and binary.** There: the content blocks `text`, `reasoning`, `image`, `file`,
    `tool-call`, `tool-addition`, `tool-removal`; an image sent once as base64 inside the prompt,
    then carried as a reference and read back with `session.attachment`; a file uploaded first
    and named in the prompt by a receipt; a binary result as multipart; exact `GET`, `HEAD` and
    `POST` routes with buffered or streaming bodies. To decide: prax's blocks, the limits, the
    routes.
11. **Remote access for several users**: peers and principals. The owner is asked whether it is
    in at all.
12. **The list of prax's own methods.** Milestone 1 needs to create and list sessions, send a
    prompt, cancel, read a session's records, and receive and answer an approval.

Also left: cancelling a call in flight on the cordis side; yielding a JSON Schema from a type
the macro writes.

## Background

**How the protocol was chosen.** The owner first asked which standard the gateway's HTTP calls
follow, so that SSE, images and files are supported. Two connections were separated: prax to
the model server speaks the OpenAI-compatible Chat Completions API with streaming, and that is
the only place "OpenAI-compatible" applies. A UI to the gateway does not. v1's gateway carried
text only: HTTP routes for commands, SSE for session events and for approvals, replay after a
`seq` cursor, a bearer token, loopback. ACP (agentclientprotocol.com) was left as a possible
bridge for editors: JSON-RPC over stdio, with Streamable HTTP still a draft.

**What was read in `deepseek-harness`**, at `39163dd` on 2026-12-01: `docs/api-gateway.md`,
`docs/user/guide/public-deployments.md`, the READMEs of `client/connection`, `api/gateway`,
`api/remotes` and `dsh-host-webserver`, the notes of 2026-07-19, 2026-08-04 and 2026-08-18, the
first 75 lines of the note of 2026-09-19, and the sources `rpc.ts`, `client/rpc.ts`,
`stream-protocol.ts`, `remote-error-codes.ts`, the content-block types and the session
attachment command. Its layers, in its own order `remotes → gateway → connection → webserver`:

| Layer | Does |
|---|---|
| `webserver` | HTTP; forwards `/api/*` to one handler; registers one WebSocket upgrade route per exact path; knows no frame. |
| `connection` | RPC envelopes; Host/Origin checks; authentication that admits a `Peer`; a connection generation whose only source is `$events`; binary results as multipart; exact `GET`, `HEAD`, `POST` routes with buffered or streaming bodies. |
| `gateway`, host half | Typed method calls, with `args` checked and access decided per Peer. Streams multiplexed on one WebSocket, `/api/remote.mux`, each with a client-to-host uplink. Forwards the host's Cordis events; the client answers by `$events/result`. |
| `gateway`, client half | `ctx.remote`: typed methods; `$stream()`; `$on()`. |
| `typert` | How a typed remote method is declared and generated at build time into descriptors and schemas. |
| `remotes` | The allowlist of forwarded events, each `emit` or `waterfall`; which methods the client mounts. |
| controllers | Business APIs, each with a host half, a client half and its own wire types. |

Facts that carry over: the gateway and connection packages are two-sided and share one protocol
file; events and content blocks on the wire are the core types; the protocol has no version
number; the protocol changed twice within a month (SSE on 2026-07-19, two WebSockets on
2026-08-04, one multiplexed WebSocket on 2026-08-18).

**Why `deepseek-harness` runs streams on WebSocket.** The owner asked.
- 2026-08-04: its web UI held two SSE responses per tab. An HTTP/1.1 browser allows about six
  connections per origin, so a few tabs starved the other requests. It weighed one multiplexed
  WebSocket, moving the calls onto the socket, a network SSE fallback and relying on HTTP/2, and
  chose two WebSockets that carry only the downlink.
- 2026-08-18: every stream moved onto one multiplexed WebSocket, the design it had rejected two
  weeks earlier. Its UI opens several streams at once: a journal for each session it follows,
  one for control state, one for the workspace.
- 2026-09-19: every stream gained a client-to-host uplink, for typing into a web terminal.
The first reason is a browser limit. The later two are what SSE cannot do. Its model side still
streams over SSE.

**What other harnesses use**, checked on 2026-12-01:

| Harness | Carrier of events | Source |
|---|---|---|
| OpenHands agent server | WebSocket, with HTTP beside it; no SSE | its documentation, the agent server guide |
| Codex `app-server` | stdio by default; `--listen ws://IP:PORT` is "experimental and unsupported"; SSE is not mentioned | its documentation |
| opencode | `GET /api/event`, one HTTP endpoint that streams events; no WebSocket for events | its server documentation; the content type was not read |
| ACP | stdio | agentclientprotocol.com |
| Claude Agent SDK | stdio, newline-delimited JSON | not checked |
| MCP | its "HTTP+SSE" transport was replaced by Streamable HTTP | not checked |

There is no common carrier.

**The agent's critique on SSE, and the owner's answer.**
- One origin per instance settles contention between instances. The limit that hit
  `deepseek-harness` is inside one origin, and one origin per instance does not prevent it.
  Hence the rule of one SSE connection per client.
- The owner objected that a local gateway can run HTTPS with a self-signed certificate. True;
  the agent had described a default as a limit. Three things keep a self-signed certificate from
  lifting the ceiling by itself: TLS only enables HTTP/2, and the server must speak it too
  (`deepseek-harness` has a `tls` option but serves HTTP/1.1; for prax nothing is built); no
  browser trusts a self-signed certificate (web.dev: "Browsers don't trust you as a certificate
  authority, so they'll show warnings you need to bypass manually", and it recommends `mkcert`
  over openssl); and prax's own clients would have to trust it. web.dev again: "Most of the
  time, `http://localhost` behaves like HTTPS for development purposes". The owner then skipped
  HTTPS and accepted the ceiling.
- What SSE does not give: the uplink of a stream, which `deepseek-harness` uses only for a web
  terminal; the ping and pong heartbeat; and frame compression.

## Not read, not checked

- Not read in `deepseek-harness`: the notes on Typert remote method calls (2026-08-02), remote
  event delivery (2026-08-10), the connect handshake (2026-10-09) and peers and remote access
  (2026-10-12); the README of `session-controller`.
- Not checked: whether a reverse proxy buffers one SSE connection that carries several streams
  or times out an idle one; whether axum, hyper and rustls serve HTTP/2 to a browser behind a
  self-signed certificate; whether Cargo features could keep one two-sided crate isolated under
  a workspace build (the agent expects not); whether the default model endpoint accepts image
  input; AG-UI and A2A.

## Consequences

- The wire protocol is the only coupling between a UI and the engine; a second UI needs no
  engine code.
- Every UI feature is an operation marked `ui` in `contract` first.
- A part that is only designed here may turn out unfit when built; it is then redesigned in the
  sprint that meets it, by the owner's decision.
