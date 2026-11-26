//! prax-llm-openai-provider — the Llm service over OpenAI-compatible
//! streaming endpoints (GLM/z.ai by default).
//!
//! # What this crate is
//!
//! The model transport plugin. It performs exactly **one POST per
//! attempt**, parses the SSE stream into
//! [`LlmChunk`](prax_contract::llm::LlmChunk)s, requires the
//! `[DONE]` terminal frame (a transport close before it is a typed
//! `TransportClosed` failure — never "complete it by asking again"), and
//! assembles finished attempts including full tool calls with their raw
//! arguments (validation belongs to the executor boundary, contract §3).
//!
//! Failures are typed (`FailureKind`): `RateLimited` carries the server's
//! `Retry-After` hint so the agent loop's run-keeper can wait and retry
//! the same step; `ContextOverflow` tells the loop to compact instead of
//! retrying; `Unauthorized` and `InvalidRequest` surface without retry
//! loops. The provider itself never retries — that decision belongs to
//! the loop that owns the step.
//!
//! # Reading order
//!
//! 1. [`routes`] — named endpoints, resolved from the trusted profile
//! 2. [`sse`] — the streaming wire format (two rules, nothing more)
//! 3. [`client`] — attempt assembly: fragments → whole tool calls
//! 4. [`service`] — the POST, status mapping, the published service
//!
//! # Prompt caching
//!
//! OpenAI-compatible prefix caching is IMPLICIT and prefix-ordered: the
//! provider ships no explicit cache-marker field (strict gateways reject
//! unknown fields outright — the `prax_is_error` lesson), so caching is
//! a contract between the CALLER and this transport:
//!
//! - the caller (the agent loop's `step_request`) keeps the stable text
//!   at the head: one `System` message carrying the identity, workspace
//!   instructions, and the skill catalogue, before any history;
//! - this transport forwards messages in the given order, appends-only,
//!   and serializes the body deterministically (key-sorted JSON, no
//!   volatile field on the wire — the request id never leaves this
//!   process), so the shared history re-serializes to identical bytes.
//!
//! The pinned proof is the prefix test in [`service`] — two consecutive
//! requests of one turn share a byte-identical prefix up to the newest
//! entry. One caller-side caveat: the system text is byte-stable only
//! while the advertised tool set is unchanged (a per-step selector
//! rewrites the tools section inside the system prompt).
//!
//! # Fallback model
//!
//! [`LlmPlugin::with_fallback_model`] composes a [`FallbackModelClient`]
//! over the primary and a derived fallback service and publishes it
//! under the SAME `prax/model-client` slot: when the primary route
//! fails fatally (auth refused, unknown model), the request runs once
//! more on the fallback model at the same endpoint. The composition root
//! wires it from `[llm] fallback_model` in `prax.toml`; no fallback
//! configured publishes today's bare streaming client.
//!
//! # Quick tour
//!
//! ```no_run
//! use prax_contract::llm::{LlmChunk, ModelRoute, RequestMessage};
//! use prax_llm_openai_provider::routes::{Flavor, RouteConfig, Routes};
//! use prax_llm_openai_provider::service::LlmService;
//!
//! # #[tokio::main(flavor = "current_thread")]
//! # async fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let routes = Routes::new(vec![RouteConfig {
//!     name: "glm".to_owned(),
//!     base_url: "https://api.z.ai/api/paas/v4".to_owned(),
//!     api_key_env: "GLM_API_KEY".to_owned(),
//!     model: "glm-4.7".to_owned(),
//!     flavor: Flavor::OpenAi,
//! }]);
//! let service = LlmService::new(routes)?;
//!
//! let request = prax_contract::llm::LlmRequest {
//!     model_route: ModelRoute { provider: "glm".to_owned(), model: "glm-4.7".to_owned() },
//!     messages: vec![RequestMessage::User { content: vec![
//!         prax_contract::llm::ContentBlock::Text { text: "ping".to_owned() },
//!     ]}],
//!     tool_schemas: vec![],
//!     generation: prax_contract::tool::Generation(0),
//!     timeout: std::time::Duration::from_secs(60),
//!     request_id: prax_contract::llm::ProviderRequestId("demo".to_owned()),
//! };
//! let mut stream = service.stream(request).await?;
//! while let Some(chunk) = stream.next_chunk().await? {
//!     if let LlmChunk::TextDelta { fragment, .. } = chunk {
//!         print!("{fragment}");
//!     }
//! }
//! # Ok(())
//! # }
//! ```
//!
//! # How to check this crate
//!
//! ```text
//! cargo test -p prax-llm-openai-provider
//! cargo clippy -p prax-llm-openai-provider --all-targets -- -D warnings
//! cargo test -p prax-llm-openai-provider -- --ignored   # live GLM, needs GLM_API_KEY
//! ```

pub mod client;
pub mod routes;
pub mod service;
pub mod sse;

use std::sync::Arc;

use cordis_core::{Context, Plugin};
use prax_contract::error::SafeString;
use prax_contract::llm::{FailureKind, LlmFailure, ModelClient};
use prax_contract::service::{Llm as LlmName, ModelClient as ModelClientName};

use crate::routes::{RouteConfig, Routes};
use crate::service::LlmService;

/// Failure while preparing or publishing the service.
#[derive(Debug, thiserror::Error)]
#[error("llm plugin failed: {0}")]
pub struct LlmPluginError(pub String);

/// Cordis plugin publishing the Llm service over a routes table, with an
/// optional fallback model behind the same model seam.
#[derive(Debug, Clone)]
pub struct LlmPlugin {
    routes: Routes,
    fallback_model: Option<String>,
}

/// Prepared input: the built services, sealed before admission.
pub struct LlmInput {
    service: Arc<LlmService>,
    /// The fallback service over the derived fallback route plus the
    /// fallback model id it resolves — the id the wrapper stamps onto
    /// the fallback attempt's request — when
    /// [`LlmPlugin::with_fallback_model`] configured one.
    fallback: Option<(Arc<LlmService>, String)>,
}

impl std::fmt::Debug for LlmInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LlmInput").finish_non_exhaustive()
    }
}

impl LlmPlugin {
    /// Publish the service over `routes`.
    #[must_use]
    pub fn new(routes: Routes) -> Self {
        Self {
            routes,
            fallback_model: None,
        }
    }

    /// Retry once through a fallback model when the primary route fails
    /// fatally (authentication refused, unknown model — see
    /// [`FallbackModelClient`]). The fallback route derives from the
    /// FIRST route of the table: same endpoint, same key environment
    /// variable, the fallback model id. The composition publishes under
    /// the same `prax/model-client` slot, so the loop (and every other
    /// consumer of the seam) needs no changes.
    #[must_use]
    pub fn with_fallback_model(mut self, model: String) -> Self {
        self.fallback_model = Some(model);
        self
    }
}

impl Plugin for LlmPlugin {
    type Config = ();
    type Input = LlmInput;
    type PrepareError = LlmPluginError;
    type ApplyError = LlmPluginError;

    fn prepare(&self, (): ()) -> Result<LlmInput, Self::PrepareError> {
        let service = LlmService::new(self.routes.clone())
            .map_err(|failure| LlmPluginError(failure.message))?;
        let fallback = self
            .fallback_model
            .as_ref()
            .map(|model| {
                derived_fallback_service(&self.routes, model)
                    .map(|service| (Arc::new(service), model.clone()))
            })
            .transpose()?;
        Ok(LlmInput {
            service: Arc::new(service),
            fallback,
        })
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "Cordis `Plugin::apply` is async; publication is synchronous"
    )]
    async fn apply(&self, ctx: Context, input: &LlmInput) -> Result<(), Self::ApplyError> {
        let _publication = ctx
            .provide(Arc::clone(&input.service))
            .map_err(|error| LlmPluginError(error.to_string()))?;
        // The agent loop's ONLY view of this provider: the contract-typed
        // model seam over the same service. A future provider crate
        // publishes its own `prax/model-client` and the loop never
        // changes (audit V-04).
        // The default route travels WITH the slot: the provider resolves
        // routes by name inside each request, so a caller that does not
        // know the table must not invent a name.
        let route = self
            .routes
            .resolve(self.routes.names().first().copied().unwrap_or_default())
            .map_or(
                prax_contract::llm::ModelRoute {
                    provider: "unrouted".to_owned(),
                    model: "unrouted".to_owned(),
                },
                routes::RouteConfig::model_route,
            );
        let model: Arc<dyn ModelClient> = match &input.fallback {
            None => Arc::new(StreamingModelClient {
                service: Arc::clone(&input.service),
            }),
            Some((fallback, fallback_model)) => Arc::new(FallbackModelClient::new(
                Arc::new(StreamingModelClient {
                    service: Arc::clone(&input.service),
                }),
                Arc::new(StreamingModelClient {
                    service: Arc::clone(fallback),
                }),
                fallback_model.clone(),
            )),
        };
        let _model_publication = ctx
            .provide(Arc::new(prax_contract::llm::ModelClientService {
                model,
                route,
            }))
            .map_err(|error| LlmPluginError(error.to_string()))?;
        Ok(())
    }
}

/// The fallback service over the fallback route derived from the table's
/// FIRST route: same endpoint, same key environment variable, the
/// fallback model id, the same wire flavor. Deriving (rather than a
/// second config block) keeps one operator-facing truth — the fallback
/// is "another model at the same endpoint", which is the failure it
/// exists for (a retired or renamed model id).
///
/// # Errors
///
/// [`LlmPluginError`] when the routes table is empty (there is no
/// primary route to derive from) or the HTTP client cannot be built.
fn derived_fallback_service(routes: &Routes, model: &str) -> Result<LlmService, LlmPluginError> {
    let primary = routes
        .resolve(routes.names().first().copied().unwrap_or_default())
        .ok_or_else(|| {
            LlmPluginError(
                "a fallback model was configured but the routes table has no primary route"
                    .to_owned(),
            )
        })?;
    LlmService::new(Routes::new(vec![RouteConfig {
        name: primary.name.clone(),
        base_url: primary.base_url.clone(),
        api_key_env: primary.api_key_env.clone(),
        model: model.to_owned(),
        flavor: primary.flavor,
    }]))
    .map_err(|failure| LlmPluginError(failure.message))
}

/// The fallback composition on the model seam: the primary client first;
/// a request the primary refuses FATALLY — authentication refused, or a
/// request it rejects outright (the unknown/retired-model 404 class) —
/// runs ONCE more on the fallback client, whose own route table resolves
/// the same route name to the fallback endpoint. Everything else keeps
/// the run-keeper's semantics untouched: rate limits wait and retry the
/// same route, a 5xx/transport death retries in place, context overflow
/// stays compaction's job (a model swap would bypass the compactor), and
/// a protocol violation stays loud (a second route would only mask the
/// deterministic provider bug). The fallback attempt is the LAST one:
/// when it fails too, its failure surfaces — naming the primary cause —
/// and no further route is tried.
///
/// The wrapper rewrites ONE field on the fallback attempt: the request's
/// `model_route.model` becomes the fallback model, because the provider
/// ships the REQUEST's model on the wire — the attempt itself then says
/// which model it runs on. The route NAME is untouched: the fallback
/// client resolves `model_route.provider` in its OWN table, so the
/// fallback route must carry the primary's route name (as
/// [`derived_fallback_service`] does).
pub struct FallbackModelClient {
    primary: Arc<dyn ModelClient>,
    fallback: Arc<dyn ModelClient>,
    /// The model id stamped onto the fallback attempt's request.
    fallback_model: String,
}

impl std::fmt::Debug for FallbackModelClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FallbackModelClient")
            .finish_non_exhaustive()
    }
}

/// The failure kinds a model swap can plausibly repair, mirroring the
/// loop's retry taxonomy (its `retry_budget`): the request-shaped kinds
/// a same-route retry can never fix, but a different route might.
fn fallbackable(kind: FailureKind) -> bool {
    matches!(
        kind,
        FailureKind::Unauthorized | FailureKind::InvalidRequest
    )
}

/// The surfaced failure of a both-routes-fatal turn: the LAST attempt's
/// classification, with the primary's cause folded into the message so
/// the death names both routes.
fn combined_failure(primary: &LlmFailure, fallback: LlmFailure) -> LlmFailure {
    LlmFailure {
        message: SafeString(format!(
            "fallback route also failed (primary route: {}): {}",
            primary.message, fallback.message
        )),
        ..fallback
    }
}

impl FallbackModelClient {
    /// Compose the primary and fallback clients under one seam; the
    /// fallback attempt declares `fallback_model` on its request.
    #[must_use]
    pub fn new(
        primary: Arc<dyn ModelClient>,
        fallback: Arc<dyn ModelClient>,
        fallback_model: String,
    ) -> Self {
        Self {
            primary,
            fallback,
            fallback_model,
        }
    }
}

/// The observer-less chunk sink for [`FallbackModelClient::complete`].
static NO_OP_CHUNK: for<'r> fn(&'r prax_contract::llm::LlmChunk) = |_| {};

impl ModelClient for FallbackModelClient {
    fn complete<'a>(
        &'a self,
        request: &'a prax_contract::llm::LlmRequest,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<
                        prax_contract::llm::AssembledAttempt,
                        prax_contract::llm::LlmFailure,
                    >,
                > + Send
                + 'a,
        >,
    > {
        // One code path: completion is streaming without an observer.
        // The 'static fn pointer outranks the returned future.
        self.complete_with(request, &NO_OP_CHUNK)
    }

    fn complete_with<'a>(
        &'a self,
        request: &'a prax_contract::llm::LlmRequest,
        on_chunk: &'a (dyn Fn(&prax_contract::llm::LlmChunk) + Send + Sync),
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<
                        prax_contract::llm::AssembledAttempt,
                        prax_contract::llm::LlmFailure,
                    >,
                > + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            match self.primary.complete_with(request, on_chunk).await {
                Ok(attempt) => Ok(attempt),
                // Fatal on the primary: exactly one fallback attempt, its
                // result returned as-is (success or failure — no chain).
                // The attempt SAYS its route: the provider ships the
                // request's model, so the fallback attempt stamps the
                // fallback model onto the request (the route NAME still
                // resolves in the fallback client's own table).
                Err(failure) if fallbackable(failure.kind) => {
                    let fallback_request = prax_contract::llm::LlmRequest {
                        model_route: prax_contract::llm::ModelRoute {
                            model: self.fallback_model.clone(),
                            ..request.model_route.clone()
                        },
                        ..request.clone()
                    };
                    match self
                        .fallback
                        .complete_with(&fallback_request, on_chunk)
                        .await
                    {
                        Ok(attempt) => Ok(attempt),
                        Err(fallback_failure) => Err(combined_failure(&failure, fallback_failure)),
                    }
                }
                Err(failure) => Err(failure),
            }
        })
    }
}

/// The streaming adapter from [`LlmService`] to the contract's
/// [`ModelClient`] seam — this provider's production wiring, living
/// HERE so the agent loop never depends on provider internals
/// (audit V-03).
pub struct StreamingModelClient {
    service: Arc<LlmService>,
}

impl std::fmt::Debug for StreamingModelClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StreamingModelClient")
            .finish_non_exhaustive()
    }
}

impl ModelClient for StreamingModelClient {
    /// Live-streaming variant: each provider chunk is handed to
    /// `on_chunk` the moment it parses, then assembly proceeds exactly
    /// as in [`complete`](ModelClient::complete).
    fn complete_with<'a>(
        &'a self,
        request: &'a prax_contract::llm::LlmRequest,
        on_chunk: &'a (dyn Fn(&prax_contract::llm::LlmChunk) + Send + Sync),
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<
                        prax_contract::llm::AssembledAttempt,
                        prax_contract::llm::LlmFailure,
                    >,
                > + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            let mut stream = self
                .service
                .stream(request.clone())
                .await
                .map_err(start_failure_to_llm)?;
            loop {
                match stream.next_chunk().await {
                    Ok(Some(chunk)) => on_chunk(&chunk),
                    Ok(None) => break,
                    Err(failure) => return Err(failure),
                }
            }
            stream.attempt_mut().assemble()
        })
    }

    fn complete<'a>(
        &'a self,
        request: &'a prax_contract::llm::LlmRequest,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<
                        prax_contract::llm::AssembledAttempt,
                        prax_contract::llm::LlmFailure,
                    >,
                > + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            let mut stream = self
                .service
                .stream(request.clone())
                .await
                .map_err(start_failure_to_llm)?;
            while stream.next_chunk().await?.is_some() {}
            stream.attempt_mut().assemble()
        })
    }
}

const _: () = {
    let _ = <LlmName as cordis_core::Service>::NAME;
    let _ = <ModelClientName as cordis_core::Service>::NAME;
};

/// A start failure IS a typed LLM failure (same normalization the
/// stream path already uses) — the loop only ever sees `LlmFailure`.
fn start_failure_to_llm(failure: crate::client::StartFailure) -> prax_contract::llm::LlmFailure {
    prax_contract::llm::LlmFailure {
        message: prax_contract::error::SafeString(failure.message),
        code: prax_contract::error::ProviderFailureCode("start".to_owned()),
        kind: failure.kind,
        status: failure.status,
        provider_request_id: None,
        retry_after: failure.retry_after,
    }
}
