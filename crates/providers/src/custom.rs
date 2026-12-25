//! The factory behind a `[[providers.custom]]` route, chosen by the entry's
//! `api` protocol (`crates/config` `CustomApi`).
//!
//! The manifest-built `default_registry` registers factories for *declared*
//! ids (`providers.toml`), and extensions register their own; a custom route
//! is neither — it is a config.toml entry whose endpoint the user described
//! by protocol. [`custom_factory`] is the host's fallback for exactly that
//! case (`cli` `resolve_llm_client`: when the shared registry has no factory
//! for the selected custom id, build from the entry's protocol instead), so a
//! route declared on the desktop Models page is served without a
//! `providers.toml` entry.
//!
//! Each protocol maps onto the same backend its manifest twin uses
//! (`CustomApi::factory_backend`), and the factory carries no endpoint or
//! model default — config.toml's entry is the only source. A protocol whose
//! backend Cargo feature is not compiled in yields the same diagnostic stub a
//! manifest entry gets, so the failure names the missing feature.

use std::sync::Arc;

use codesmith_agent::provider::{ProviderFactory, ProviderId};
use codesmith_config::CustomApi;
#[cfg(any(
    feature = "openai-compat",
    feature = "anthropic",
    feature = "openai-responses",
    feature = "google-gemini"
))]
use codesmith_config::FactoryBackend;

#[cfg(any(
    feature = "openai-compat",
    feature = "openai-responses",
    feature = "google-gemini"
))]
use std::collections::HashMap;
#[cfg(any(
    feature = "openai-compat",
    feature = "openai-responses",
    feature = "google-gemini"
))]
use std::sync::{Mutex, OnceLock};

/// The factory serving the custom route `id` under wire protocol `api`.
#[must_use]
pub fn custom_factory(id: &str, api: CustomApi) -> Arc<dyn ProviderFactory> {
    let provider_id = ProviderId::Custom(id.to_string());
    let backend = api.factory_backend();
    #[cfg(any(
        feature = "openai-compat",
        feature = "openai-responses",
        feature = "google-gemini"
    ))]
    let name = leaked_route_name(id);
    #[cfg(feature = "openai-compat")]
    if backend == FactoryBackend::OpenaiCompat {
        return Arc::new(crate::openai_compat::OpenAiCompatFactory::new(
            provider_id,
            name,
            None,
            None,
        ));
    }
    #[cfg(feature = "anthropic")]
    if backend == FactoryBackend::Anthropic {
        return Arc::new(crate::anthropic::AnthropicFactory::new(
            provider_id,
            None,
            None,
        ));
    }
    #[cfg(feature = "openai-responses")]
    if backend == FactoryBackend::OpenaiResponses {
        return Arc::new(crate::openai_responses::OpenAiResponsesFactory::new(
            provider_id,
            name,
            None,
            None,
        ));
    }
    #[cfg(feature = "google-gemini")]
    if backend == FactoryBackend::GoogleGemini {
        return Arc::new(crate::gemini::GeminiFactory::new(
            provider_id,
            name,
            None,
            None,
        ));
    }
    Arc::new(crate::UncompiledBackendFactory::new(provider_id, backend))
}

/// The route id as the `&'static str` the shapers' `provider_name` needs,
/// leaked once per distinct id (the registry-built factories leak their
/// manifest ids the same way; a host resolves the same route many times — a
/// session, a provider switch, a doctor run — so an uncached leak would grow
/// with every resolution).
#[cfg(any(
    feature = "openai-compat",
    feature = "openai-responses",
    feature = "google-gemini"
))]
fn leaked_route_name(id: &str) -> &'static str {
    static NAMES: OnceLock<Mutex<HashMap<String, &'static str>>> = OnceLock::new();
    let names = NAMES.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = names.lock().unwrap_or_else(|err| err.into_inner());
    if let Some(&name) = guard.get(id) {
        return name;
    }
    let leaked: &'static str = Box::leak(id.to_owned().into_boxed_str());
    guard.insert(id.to_string(), leaked);
    leaked
}
