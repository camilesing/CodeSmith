//! OpenAI Responses API provider factory — rig-backed, the `openai-responses`
//! backend.
//!
//! A `[[providers.custom]]` route declared with `api = "openai-responses"` is
//! served here (`custom::custom_factory`); the `openai` builtin keeps Chat
//! Completions (`openai.rs`). rig's `openai::Client` is the Responses client
//! (`/responses`) — built directly, so the type is monomorphic from the start
//! like the Completions client the builtin builds. `ResponsesShaper` speaks
//! the Responses dialect of `additional_params`; everything else (endpoint
//! resolution, the credential-safety guards, the HTTP/2 fallback backend) is
//! the OpenAI-compat family's, because the endpoint is just as
//! user-re-pointable.
//!
//! What this factory does not do: validate the key (a keyless gateway is a
//! legitimate endpoint), or carry `function.strict` (the shaper's note).

use std::sync::Arc;

use anyhow::{Context, Result};
use codesmith_agent::llm_client::LlmClientHandle;
use codesmith_agent::provider::{ProviderConfig, ProviderFactory, ProviderId};
use rig_core::providers::openai;

use crate::rig_adapter::{
    H2FallbackClient, ResponsesShaper, RigLlmClient, build_header_map, header_pairs,
};

/// Factory for an OpenAI Responses API endpoint. `name` is the route id the
/// adapter reports as `provider_name`; `base_url` / `model` are the manifest
/// defaults (`None` for a custom route — config.toml supplies both).
pub struct OpenAiResponsesFactory {
    id: ProviderId,
    name: &'static str,
    base_url: Option<String>,
    model: Option<String>,
}

impl OpenAiResponsesFactory {
    pub(crate) fn new(
        id: ProviderId,
        name: &'static str,
        base_url: Option<String>,
        model: Option<String>,
    ) -> Self {
        Self {
            id,
            name,
            base_url,
            model,
        }
    }
}

impl ProviderFactory for OpenAiResponsesFactory {
    fn id(&self) -> ProviderId {
        self.id.clone()
    }

    fn build(&self, cfg: &ProviderConfig) -> Result<LlmClientHandle> {
        // Host value wins; empty falls back to the manifest default; both empty
        // is a configuration error — every route here is user-declared, and
        // silently keeping rig's compile-time endpoint (api.openai.com/v1)
        // would send requests and the credential to a service the user never
        // named.
        let base_url =
            crate::resolve_with_manifest_default(&cfg.base_url, self.base_url.as_deref())
                .trim()
                .to_string();
        if base_url.is_empty() {
            anyhow::bail!(
                "provider '{}' ({}): has no base_url configured (host value and \
                 manifest default are both empty); set the route's base_url",
                self.id.as_str(),
                self.name
            );
        }
        crate::validate_provider_base_url(self.id.as_str(), self.name, &base_url)?;
        let default_model =
            crate::resolve_with_manifest_default(&cfg.default_model, self.model.as_deref());
        if default_model.is_empty() {
            anyhow::bail!(
                "provider '{}' ({}): has no model configured (host value and \
                 manifest default are both empty); set the route's model",
                self.id.as_str(),
                self.name
            );
        }
        // Host-supplied extra headers must not override the Bearer that rig
        // derives from `cfg.api_key` (the openai / openai-compat / anthropic
        // factories already refuse it).
        let headers = build_header_map(&cfg.http_headers);
        if headers.contains_key(reqwest::header::AUTHORIZATION) {
            anyhow::bail!(
                "provider '{}' ({}): http_headers must not override the \
                 auth-managed `authorization` header; configure credentials \
                 via ProviderConfig::api_key",
                self.id.as_str(),
                self.name
            );
        }
        let client = openai::Client::builder()
            .api_key(cfg.api_key.clone())
            .base_url(&base_url)
            .http_headers(headers)
            // P0-3: the one-shot HTTP/2 → HTTP/1.1 fallback backend
            // (`rig_adapter::http_fallback`); `http_client` advances the
            // builder's backend type parameter, so it chains into `build`.
            .http_client(H2FallbackClient::new())
            .build()
            .with_context(|| {
                format!(
                    "failed to build rig openai (responses) '{}' client",
                    self.name
                )
            })?;

        let adapter = RigLlmClient::new(
            client,
            default_model,
            ResponsesShaper::new(self.name),
            base_url,
            // No FIM/translate endpoints behind LlmClient, so the adapter
            // needs neither the http shim nor a copy of the api key.
            None,
            None,
        );
        Ok(Arc::new(adapter.with_headers(header_pairs(&cfg.http_headers))) as LlmClientHandle)
    }
}
