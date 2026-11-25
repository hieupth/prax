# prax-llm-openai-provider

The model transport: streaming chat-completions over any
OpenAI-compatible endpoint (GLM/z.ai by default, config-driven routes).

## Hard rules

- **One POST per attempt** — a stream that dies mid-flight is a typed
  `TransportClosed` failure; completing by re-POSTing is forbidden.
- **`[DONE]` is the terminal frame** — close without it fails even if a
  finish reason was seen.
- **Failures are typed** — `RateLimited` (with `Retry-After` hint),
  `ContextOverflow` (compact, don't retry), `Unauthorized`,
  `InvalidRequest`. The provider never retries; the agent loop's
  run-keeper owns that decision.
- **Tool calls assemble with validation** — fragments join by call index;
  assembled arguments must be valid JSON before the call is executable.

## Module map

| Module | Contains | Key item |
|---|---|---|
| [`routes`] | Named endpoints from the profile | `Routes::glm_default()` |
| [`sse`] | The two-rule stream parser | `SseParser` |
| [`client`] | Attempt assembly | `Attempt::assemble` |
| [`service`] | POST + status mapping | `LlmService::stream` |

## Check it yourself

```sh
cargo test -p prax-llm-openai-provider
cargo test -p prax-llm-openai-provider -- --ignored   # live GLM (GLM_API_KEY)
```

Tests run against a scripted local SSE server — no network needed.

## Prompt caching

OpenAI-compatible prefix caching is implicit: there are no explicit
cache-marker fields on this wire (strict gateways reject unknown fields
outright). The contract is a byte-identical prefix across consecutive
requests of one turn — the caller keeps the system prompt (identity,
workspace instructions, skill catalogue) at the head and only appends
history; this transport preserves that order and serializes
deterministically (key-sorted JSON, no volatile field on the wire). The
prefix test in `service.rs` pins it.

## Fallback model

`prax.toml [llm] fallback_model = "..."` composes a fallback behind the
same model seam: when the primary route fails fatally (auth refused,
unknown model), the request runs ONCE more on the fallback model at the
same endpoint. Rate limits, transport deaths, and context overflow are
untouched — the run-keeper and compaction keep their jobs. No fallback
configured is today's behavior.
