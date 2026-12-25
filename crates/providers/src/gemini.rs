//! Google Gemini provider factory — rig-backed, the `google-gemini` backend.
//!
//! A `[[providers.custom]]` route declared with `api = "google-gemini"` is
//! served here (`custom::custom_factory`). rig's `gemini::Client` speaks
//! `generateContent` against `{base_url}/v1beta/models/{model}:…`, so the
//! base URL is the API root (`https://generativelanguage.googleapis.com`),
//! never one ending in `/v1beta` — the same root the Models page's discovery
//! probe normalizes to. Gemini authenticates with the API key as a `key=`
//! query parameter (the SSE transport) or `x-goog-api-key` header, so the
//! credential-safety guard (https, or a loopback `http`) applies exactly as it
//! does to a Bearer endpoint. `GeminiShaper` speaks the Gemini dialect of
//! `additional_params`.
//!
//! What this factory does not do: run keyless (the API has no unauthenticated
//! posture — the key is required at build, with `GEMINI_API_KEY` /
//! `GOOGLE_API_KEY` as the last-resort environment sources), or map
//! `reasoning_effort` (see the shaper's note).

use std::sync::Arc;

use anyhow::{Context, Result};
use codesmith_agent::llm_client::LlmClientHandle;
use codesmith_agent::provider::{ProviderConfig, ProviderFactory, ProviderId};
use rig_core::providers::gemini;

use crate::rig_adapter::{
    GeminiShaper, H2FallbackClient, RigLlmClient, build_header_map, header_pairs,
};

/// The Gemini API root rig appends `/v1beta/…` to (its own compile-time
/// default, spelled here so `LlmClient::base_url` reports it).
const GEMINI_API_BASE_URL: &str = "https://generativelanguage.googleapis.com";

/// Factory for a Gemini `generateContent` endpoint. `name` is the route id the
/// adapter reports as `provider_name`; `base_url` / `model` are the manifest
/// defaults (`None` for a custom route — config.toml supplies both).
pub struct GeminiFactory {
    id: ProviderId,
    name: &'static str,
    base_url: Option<String>,
    model: Option<String>,
}

impl GeminiFactory {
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

impl ProviderFactory for GeminiFactory {
    fn id(&self) -> ProviderId {
        self.id.clone()
    }

    fn build(&self, cfg: &ProviderConfig) -> Result<LlmClientHandle> {
        // The key is required: an empty one would build fine and then fail at
        // request time with an opaque 401/403 — fail loud at build instead.
        // Last resort, the well-known env vars supply the key (mirroring the
        // anthropic factory), with emptiness checked per candidate.
        let api_key = if !cfg.api_key.trim().is_empty() {
            cfg.api_key.clone()
        } else {
            ["GEMINI_API_KEY", "GOOGLE_API_KEY"]
                .iter()
                .find_map(|var| std::env::var(var).ok().filter(|key| !key.trim().is_empty()))
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "google-gemini provider requires an api_key; set it in \
                         ProviderConfig::api_key (or the GEMINI_API_KEY / \
                         GOOGLE_API_KEY environment variable)"
                    )
                })?
        };
        // Host value wins; empty falls back to the manifest default; both empty
        // keeps rig's compile-time API root (spelled above so the adapter can
        // report it) — unlike the OpenAI routes there is exactly one Gemini
        // API root, so a default is not a credential mis-routing risk.
        let resolved =
            crate::resolve_with_manifest_default(&cfg.base_url, self.base_url.as_deref());
        let resolved = resolved.trim().trim_end_matches('/');
        // A user-pasted URL may already name the version rig appends itself
        // (the anthropic factory normalizes `/v1` the same way): keep the root.
        let resolved = resolved
            .strip_suffix("/v1beta")
            .or_else(|| resolved.strip_suffix("/v1"))
            .unwrap_or(resolved);
        let base_url = if resolved.is_empty() {
            GEMINI_API_BASE_URL.to_string()
        } else {
            resolved.to_string()
        };
        // The key travels as a `key=` query parameter (or `x-goog-api-key`
        // header): the same plaintext-credential rule as the Bearer routes.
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
        // Host-supplied extra headers must not override the key header rig
        // derives from `cfg.api_key`.
        let headers = build_header_map(&cfg.http_headers);
        if headers.contains_key("x-goog-api-key") {
            anyhow::bail!(
                "provider '{}' ({}): http_headers must not override the \
                 auth-managed `x-goog-api-key` header; configure credentials \
                 via ProviderConfig::api_key",
                self.id.as_str(),
                self.name
            );
        }
        let client = gemini::Client::builder()
            .api_key(api_key)
            .base_url(&base_url)
            .http_headers(headers)
            // P0-3: the one-shot HTTP/2 → HTTP/1.1 fallback backend
            // (`rig_adapter::http_fallback`), as every other rig factory.
            .http_client(H2FallbackClient::new())
            .build()
            .with_context(|| format!("failed to build rig gemini '{}' client", self.name))?;

        let adapter = RigLlmClient::new(
            client,
            default_model,
            GeminiShaper::new(self.name),
            base_url,
            // No FIM/translate endpoints behind LlmClient, so the adapter
            // needs neither the http shim nor a copy of the api key.
            None,
            None,
        );
        Ok(Arc::new(adapter.with_headers(header_pairs(&cfg.http_headers))) as LlmClientHandle)
    }
}
