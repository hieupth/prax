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
use prax_contract::llm::ModelClient;
use prax_contract::service::{Llm as LlmName, ModelClient as ModelClientName};

use crate::routes::Routes;
use crate::service::LlmService;

/// Failure while preparing or publishing the service.
#[derive(Debug, thiserror::Error)]
#[error("llm plugin failed: {0}")]
pub struct LlmPluginError(pub String);

/// Cordis plugin publishing the Llm service over a routes table.
#[derive(Debug, Clone)]
pub struct LlmPlugin {
    routes: Routes,
}

/// Prepared input: the built service, sealed before admission.
pub struct LlmInput {
    service: Arc<LlmService>,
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
        Self { routes }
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
        Ok(LlmInput {
            service: Arc::new(service),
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
        let _model_publication = ctx
            .provide(Arc::new(prax_contract::llm::ModelClientService {
                model: Arc::new(StreamingModelClient {
                    service: Arc::clone(&input.service),
                }),
                route,
            }))
            .map_err(|error| LlmPluginError(error.to_string()))?;
        Ok(())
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
