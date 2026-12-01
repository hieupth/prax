# 0015. The gateway token

- Status: accepted by the owner on 2026-12-02 ("đồng ý"), with rule 8 added on the owner's word
  that an OIDC plugin will come: "Sau này sẽ bổ sung thêm một plugin OIDC để xác thực thông qua
  Zitadel hoặc Keycloak". Nothing in it has been run.
- Date: 2026-12-01
- Decided by: the owner. The owner raised it: "tôi quên mất vụ token của gateway cũng là 1 vấn
  đề quan trọng cần thiết kế".

## Context

Why it matters: whoever holds a token of the gateway is the user, for that instance. That
program can send a prompt, read every session, and answer a permission question. A token that
leaks is remote control of what the agent may do on the machine.

v1 (the revert branch): `StackConfig` had "the gateway's static bearer token (serve mode only);
`None` leaves the listener open. Handed to the gateway as data — nothing is written back into
the process environment". Its `Debug` printed the presence of the token and never its value.
`--tui` bound "an EPHEMERAL loopback port" and minted "a token when the operator configured
none — its listener is never open, and the value never reaches stdout, argv, or the
environment": "128 bits of uuid randomness, hex-encoded". A configured token came from the
environment, `PRAX_GATEWAY_TOKEN`. And "permissive ... Pairing this with `gateway: true` is
refused at boot — a reachable listener that auto-approves `builtin/run` is the posture the
gateway exists to gate."

`deepseek-harness` at `39163dd` (`packages/host/authentication-token`, read on 2026-12-01): "Open
the tokenized launch URL to sign a browser Cookie, then continue accessing the application with
that Cookie. API clients exchange the same process token through `/connect` for their
independent connection credentials." `GET /` with the launch token answers 303 with a Cookie; a
wrong credential is 401. Cookies are signed, bound to the authority, and live 30 days. "Plain
HTTP transports bearer Cookies without encryption."

## Decision

1. **Every request to the gateway carries a token. There is no exception.** The gateway refuses
   with 401 before it reads anything else in the request. A listener without a token does not
   exist. (v1 could leave its listener open. That is dropped.)
2. **A token has one of two origins.**
   - **Minted.** When none is configured, the gateway mints one for the life of the process:
      random, from the operating system, 128 bits or more. It never leaves the process. `prax`
      hands it to `--tui` and to `-p` in memory. It is never printed, never in the arguments of
      a process, never in the environment. The port is assigned by the operating system, on
      loopback. (v1's `--tui`.)
   - **Configured.** The operator sets it, by environment variable or by flag (ADR 0013). It is
      what lets another process connect: the tests, and later a web UI. A short one is refused
      at boot.
3. **On the wire** it is the `Authorization: Bearer` header of every request, the event stream
   included. Never in a URL, because URLs are logged. For a browser later, a cookie exchange as
   in `deepseek-harness`, because a browser's event source cannot set a header. Not in
   milestone 1.
4. **One token is the user.** Milestone 1 has one kind of token. A token that may only watch,
   and not answer, belongs with access for several users (ADR 0004, part 11).
5. **A secret goes in, and never out.** The gateway token, the model key and every other secret
   that `prax` reads reach their plugin through the plan and go no further. They are not in the
   environment of a command the agent runs, not in a log, not in an error, not in what
   `--dump-plan` prints. The environment of a command is assembled through one operation of
   `contract`, on which every plugin that holds a secret removes its own variable. (In v1 the
   token sat in `PRAX_GATEWAY_TOKEN`, a variable that a command would inherit. A build script in
   a repository could read it and approve its own permission questions.)
6. **Loopback only.** The gateway listens on `127.0.0.1`. Another machine reaches it only through
   a reverse proxy (ADR 0004).
7. **Three layers, three questions.** The token says who may act as the user (this ADR).
   Permission says what the agent may do (ADR 0011). The sandbox says what a command can touch
   (ADR 0006). `--dangerously-skip-permissions` does not touch the token. With it, whoever holds
   the token can run anything on the machine, inside the sandbox. v1 refused a gateway together
   with a permissive policy at boot. prax allows it on loopback, because the token is no longer
   optional and a minted token never leaves the process.
   Rule 8 was agreed by the owner on 2026-12-02.
8. **The check of a credential goes through cordis, so another way to authenticate is a plugin
   and not a change to the gateway.** Added on 2026-12-02, when the owner said that a plugin for
   OIDC will come, to authenticate through Zitadel or Keycloak. The gateway turns a request into
   one question, asked as a cordis query: which principal does this credential belong to? The
   built-in token answers for its own tokens. A plugin for OIDC will answer for the tokens that
   its provider issues. The first answer wins, and when nobody answers the request is refused
   with 401. The question is one definition in `contract` (ADR 0001, point 1.3), and there is no
   registry of providers to write: the listeners of the query are the providers.
   `deepseek-harness` has the same shape: plugins "register `AuthenticationProvider` objects",
   and authentication tries "registrations in order and using the first success".

## Later: a plugin for OIDC

The owner's word on 2026-12-02. Not designed here; it gets its own ADR when its milestone is
planned. What follows from what is already decided:

- Zitadel and Keycloak are both providers of OIDC, so one plugin that speaks the standard, by
  discovery document and signing keys, serves both.
- A user is then a principal, a subject at one issuer. "One token is the user" (rule 4) gives
  way to several users, which is the access for several users of ADR 0004, part 11: who owns a
  session, and who may answer its permission questions.
- The built-in token of this ADR stays for one person on one machine.
- OIDC needs HTTPS for its redirects and its tokens, so the reverse proxy of ADR 0004 comes
  first.
- A client of prax presents the access token of its provider where the built-in token would go.

## Details for the sprint

- The minimum length of a configured token, and how it is compared.
- The checks on `Host` and `Origin` in front of the token (ADR 0004, part 3).
- How a test passes its own token.
- How a second process attaches to a running instance, when something needs it.

## Not built

- Nothing.
