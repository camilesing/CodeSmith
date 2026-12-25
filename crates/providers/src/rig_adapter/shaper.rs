//! Provider-specific request shaping.
//!
//! rig's `CompletionRequest` is intentionally provider-agnostic, so it has no
//! first-class slots for fields CodeSmith already carries on `MessageRequest`
//! — Anthropic `cache_control`, DeepSeek `reasoning_effort`, `thinking`,
//! `metadata`, per-tool `strict`, …. Those ride through rig's
//! `additional_params` escape hatch, but the *shape* of that passthrough is
//! provider-specific. A [`RequestShaper`] is the strategy object that decides
//! how to fold those fields into the rig request for one provider.
//!
//! The adapter holds an owned `S: RequestShaper` by value, keeping
//! [`RigLlmClient`](super::RigLlmClient) provider-agnostic while letting each
//! factory plug in its own shaping strategy with zero vtable cost.

use codesmith_agent::models::{MessageRequest, SystemPrompt, Tool};
use rig_core::completion::{Message as RigMessage, ToolDefinition};
use rig_core::message::ToolChoice;

use super::convert;
// `reasoning`, `AssistantContent`, `OneOrMany` are consumed only by
// `GenericShaper` (the OpenAI / openai-compat / DeepSeek family); gate them
// with the same cfg so the `anthropic`-only Lego build stays warning-free.
#[cfg(any(feature = "openai", feature = "deepseek", feature = "openai-compat"))]
use super::reasoning;
#[cfg(any(
    feature = "openai",
    feature = "deepseek",
    feature = "openai-compat",
    feature = "openai-responses",
    feature = "google-gemini"
))]
use rig_core::OneOrMany;
#[cfg(any(
    feature = "openai",
    feature = "deepseek",
    feature = "openai-compat",
    feature = "openai-responses",
    feature = "google-gemini"
))]
use rig_core::completion::message::AssistantContent;

/// Strategy for folding CodeSmith's provider-specific request fields into rig's
/// provider-agnostic `CompletionRequest`.
///
/// Each method takes `&self` so a concrete shaper can be held by value as the
/// `S` generic on [`RigLlmClient`](super::RigLlmClient) and borrowed for the
/// request's `&self` lifetime.
pub(crate) trait RequestShaper: Send + Sync {
    /// Stable provider tag surfaced via `LlmClient::provider_name`.
    fn provider_name(&self) -> &'static str;

    /// Reduce CodeSmith's `system` prompt to a plain preamble string for rig's
    /// `CompletionRequestBuilder::preamble`. Return `None` when the provider
    /// needs structured system (e.g. Anthropic `cache_control` blocks), in
    /// which case the system is forwarded through `additional_params` instead.
    fn system_message(&self, system: &SystemPrompt) -> Option<String>;

    /// Build provider-specific `additional_params` merged into the rig request
    /// (e.g. `reasoning_effort`, `thinking`, `metadata`, Anthropic `system`).
    fn additional_params(&self, req: &MessageRequest) -> Option<serde_json::Value>;

    /// Split CodeSmith tools into rig `ToolDefinition`s plus an optional
    /// `additional_params` fragment carrying per-provider tool metadata
    /// (e.g. Anthropic `cache_control` on the tools array).
    fn shape_tools(&self, tools: &[Tool]) -> (Vec<ToolDefinition>, Option<serde_json::Value>);

    /// Map CodeSmith's free-form `tool_choice` JSON to rig's typed
    /// `ToolChoice`. `None` means "let the provider default".
    fn shape_tool_choice(&self, tc: &serde_json::Value) -> Option<ToolChoice>;

    /// Rewrite the converted rig messages before they become the request's
    /// `messages` / `prompt`. Default no-op. `GenericShaper` uses it to strip
    /// `reasoning_content` for providers/models that reject it (#1542) and to
    /// inject a placeholder on DeepSeek thinking-mode tool-call turns lacking
    /// reasoning (#1739 / #1694). Runs after [`convert::message_to_rig`], so
    /// the pure conversion seam stays provider-agnostic.
    fn shape_messages(&self, _messages: &mut Vec<RigMessage>, _req: &MessageRequest) {}

    /// How `max_tokens` is conveyed on the wire: the standard OpenAI
    /// `max_tokens` field, or the "responses"-style `max_completion_tokens`
    /// rename Xiaomi's API requires (it rejects `max_tokens`). See
    /// [`MaxTokensSpec`].
    fn shape_max_tokens(&self, req: &MessageRequest) -> MaxTokensSpec {
        MaxTokensSpec::MaxTokens(u64::from(req.max_tokens))
    }
}

/// The system prompt as one plain text preamble: `Text` verbatim, `Blocks`
/// joined with a blank line between them (the per-block `cache_control`
/// breakpoints are given up — only `AnthropicShaper` forwards them). Shared by
/// every shaper whose dialect takes a plain preamble.
#[cfg(any(
    feature = "openai",
    feature = "deepseek",
    feature = "openai-compat",
    feature = "openai-responses",
    feature = "google-gemini"
))]
pub(crate) fn system_text(system: &SystemPrompt) -> String {
    match system {
        SystemPrompt::Text(s) => s.clone(),
        SystemPrompt::Blocks(blocks) => blocks
            .iter()
            .map(|b| b.text.clone())
            .collect::<Vec<_>>()
            .join("\n\n"),
    }
}

/// Drop every `Reasoning` block from the assistant turns, and a turn left
/// empty with it. The OpenAI Responses API wants a replayed reasoning item to
/// carry the `encrypted_content` of the response it came from, and Gemini
/// wants a thought's `thoughtSignature` — CodeSmith's transcript stores
/// neither, so a replayed block is a 400 on both; the text and tool calls of
/// the turn stay.
#[cfg(any(feature = "openai-responses", feature = "google-gemini"))]
pub(crate) fn strip_reasoning(messages: &mut Vec<RigMessage>) {
    let mut rebuilt: Vec<RigMessage> = Vec::with_capacity(messages.len());
    for msg in messages.drain(..) {
        let kept = match msg {
            RigMessage::Assistant { id, content } => {
                let items: Vec<AssistantContent> = content
                    .into_iter()
                    .filter(|item| !matches!(item, AssistantContent::Reasoning(_)))
                    .collect();
                // `OneOrMany::many` refuses an empty vec: a reasoning-only
                // turn is dropped outright rather than left as an empty
                // assistant message rig would reject on serialization.
                OneOrMany::many(items)
                    .ok()
                    .map(|content| RigMessage::Assistant { id, content })
            }
            other => Some(other),
        };
        if let Some(msg) = kept {
            rebuilt.push(msg);
        }
    }
    *messages = rebuilt;
}

/// Per-provider `max_tokens` wire shape. `build_request` matches on this to
/// decide whether to call rig's `builder.max_tokens(n)` (the typed
/// `max_tokens` field) or inject `max_completion_tokens` via
/// `additional_params` (xiaomi-mimo's required rename — same value, different
/// key).
pub(crate) enum MaxTokensSpec {
    /// Standard OpenAI `max_tokens` field (rig's typed slot).
    MaxTokens(u64),
    /// OpenAI "responses"-style `max_completion_tokens` key (xiaomi-mimo).
    /// Only constructed by `GenericShaper` (under `openai-compat`); the
    /// `anthropic`-only Lego build never reaches it.
    #[allow(dead_code)]
    MaxCompletionTokens(u64),
}

/// Default shaper for the OpenAI / OpenAI-compatible / DeepSeek family: system
/// is plain text, `thinking` / `metadata` pass straight through,
/// `reasoning_effort` is translated per provider by
/// `reasoning::apply_reasoning_effort` (not forwarded verbatim), tools map
/// 1:1 onto `ToolDefinition`. Used as-is by `openai`,
/// `openai-compat`, and `deepseek`; `anthropic` has its own shaper. Compiled
/// only when at least one of those features is enabled — the `anthropic`-only
/// Lego build pulls in neither this type nor its `RequestShaper` impl.
#[cfg(any(feature = "openai", feature = "deepseek", feature = "openai-compat"))]
pub(crate) struct GenericShaper {
    name: &'static str,
    /// `CODESMITH_REASONING_PASSTHROUGH` opt-in, resolved once here so the
    /// per-request shaping path stays deterministic (no env lock, testable).
    passthrough: bool,
    /// Which wire key carries `max_tokens`, decided once at construction so
    /// the per-request path matches an enum rather than the provider tag
    /// string (a renamed tag would otherwise silently fall back to
    /// `max_tokens` — the exact field Xiaomi's API rejects).
    max_tokens_key: MaxTokensKey,
    /// Whether the endpoint honours `function.strict`. Off for a DeepSeek
    /// host the user pointed at a non-beta URL (PROVIDERS.md: those opt out
    /// of the beta-only features). The engine may still mark tools strict;
    /// the typed `ToolDefinition` path has no `strict` slot, so the flag is
    /// dropped there instead of riding `additional_params`.
    strict_tools: bool,
}

/// Which wire key a provider expects for the output-token cap.
#[cfg(any(feature = "openai", feature = "deepseek", feature = "openai-compat"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MaxTokensKey {
    /// Standard OpenAI `max_tokens`.
    MaxTokens,
    /// OpenAI "responses"-style `max_completion_tokens` (Xiaomi rejects
    /// `max_tokens`; same value, different field name — not a clamp).
    MaxCompletionTokens,
}

#[cfg(any(feature = "openai", feature = "deepseek", feature = "openai-compat"))]
impl MaxTokensKey {
    /// The wire key for a provider tag — the one place the tag is matched,
    /// at construction, so a renamed tag fails a unit test here instead of
    /// a provider 400 in production.
    fn for_provider(name: &str) -> Self {
        if name == "xiaomi-mimo" {
            Self::MaxCompletionTokens
        } else {
            Self::MaxTokens
        }
    }
}

#[cfg(any(feature = "openai", feature = "deepseek", feature = "openai-compat"))]
impl GenericShaper {
    pub(crate) fn new(name: &'static str) -> Self {
        Self {
            name,
            passthrough: super::http_fallback::env_flag_enabled(
                std::env::var("CODESMITH_REASONING_PASSTHROUGH")
                    .ok()
                    .as_deref(),
            ),
            max_tokens_key: MaxTokensKey::for_provider(name),
            strict_tools: true,
        }
    }

    /// Carry `function.strict` only when the endpoint honours it
    /// ([`Self::strict_tools`]). Consumes and returns `self`.
    #[must_use]
    pub(crate) fn with_strict_tools(mut self, on: bool) -> Self {
        self.strict_tools = on;
        self
    }
}

#[cfg(any(feature = "openai", feature = "deepseek", feature = "openai-compat"))]
impl RequestShaper for GenericShaper {
    fn provider_name(&self) -> &'static str {
        self.name
    }

    fn system_message(&self, system: &SystemPrompt) -> Option<String> {
        Some(system_text(system))
    }

    fn additional_params(&self, req: &MessageRequest) -> Option<serde_json::Value> {
        let mut map = serde_json::Map::new();
        if let Some(thinking) = req.thinking.clone() {
            map.insert("thinking".to_string(), thinking);
        }
        if let Some(metadata) = req.metadata.clone() {
            map.insert("metadata".to_string(), metadata);
        }
        // Provider-specific effort shaping: sets/overwrites `thinking` and
        // `reasoning_effort`, and emits `chat_template_kwargs` for nvidia-nim /
        // vllm. No-op when `reasoning_effort` is absent. The no-op provider arms
        // (openai, moonshot, …) intentionally do NOT pass `reasoning_effort`
        // through verbatim — those providers reject it, and the hand-written
        // client's `apply_reasoning_effort` is the sole authority on the field
        // (parity fix vs. the previous unconditional passthrough).
        reasoning::apply_reasoning_effort(
            &mut map,
            req.reasoning_effort.as_deref(),
            self.name,
            self.passthrough,
        );
        if map.is_empty() {
            None
        } else {
            Some(serde_json::Value::Object(map))
        }
    }

    fn shape_tools(&self, tools: &[Tool]) -> (Vec<ToolDefinition>, Option<serde_json::Value>) {
        // rig's generic `ToolDefinition` has no `strict` slot, so a strict
        // set rides the `tools` key of `additional_params` instead: the typed
        // `tools` field stays empty (skipped on the wire) and the flattened
        // override carries the OpenAI/DeepSeek function-tool array with
        // `function.strict` on the tools the engine marked. An endpoint that
        // opted out (`strict_tools == false`) takes the typed path, which
        // drops the flag.
        if self.strict_tools && tools.iter().any(|tool| tool.strict == Some(true)) {
            let wire: Vec<serde_json::Value> = tools
                .iter()
                .map(|tool| {
                    let mut function = serde_json::Map::new();
                    function.insert("name".to_string(), tool.name.clone().into());
                    function.insert("description".to_string(), tool.description.clone().into());
                    function.insert("parameters".to_string(), tool.input_schema.clone());
                    if tool.strict == Some(true) {
                        function.insert("strict".to_string(), serde_json::Value::Bool(true));
                    }
                    serde_json::json!({
                        "type": "function",
                        "function": serde_json::Value::Object(function),
                    })
                })
                .collect();
            return (Vec::new(), Some(serde_json::json!({ "tools": wire })));
        }
        (convert::tools_to_rig(tools), None)
    }

    fn shape_tool_choice(&self, tc: &serde_json::Value) -> Option<ToolChoice> {
        convert::tool_choice_to_rig(tc)
    }

    fn shape_messages(&self, messages: &mut Vec<RigMessage>, req: &MessageRequest) {
        let replay = reasoning::should_replay_reasoning_content_for_provider(
            self.name,
            &req.model,
            req.reasoning_effort.as_deref(),
        );
        // Rebuild the vec so a reasoning-only assistant turn that we strip to
        // empty can be dropped outright (rig would drop it on serialization
        // anyway — leaving an empty `Assistant { text("") }` is worse).
        let mut rebuilt: Vec<RigMessage> = Vec::with_capacity(messages.len());
        for msg in messages.drain(..) {
            let shaped = match msg {
                RigMessage::Assistant { id, content } => {
                    let mut items: Vec<AssistantContent> = content.into_iter().collect();
                    if replay {
                        // DeepSeek thinking-mode: every tool-call assistant turn
                        // must carry `reasoning_content`, or the API 400s
                        // (#1739 / #1694). rig's openai conversion already
                        // attaches prior `Thinking` blocks as `reasoning_content`
                        // — this only injects the placeholder when a tool-call
                        // turn has none (session restored from disk, sub-agent
                        // injection, …).
                        let has_toolcall = items
                            .iter()
                            .any(|i| matches!(i, AssistantContent::ToolCall(_)));
                        let has_reasoning = items
                            .iter()
                            .any(|i| matches!(i, AssistantContent::Reasoning(_)));
                        if has_toolcall && !has_reasoning {
                            items.push(AssistantContent::reasoning("(reasoning omitted)"));
                        }
                        Some(RigMessage::Assistant {
                            id,
                            content: one_or_many_assistant(items),
                        })
                    } else {
                        // Strip `reasoning_content` for providers/models that
                        // reject it (#1542). A reasoning-only turn becomes empty
                        // and is dropped.
                        items.retain(|i| !matches!(i, AssistantContent::Reasoning(_)));
                        if items.is_empty() {
                            None
                        } else {
                            Some(RigMessage::Assistant {
                                id,
                                content: one_or_many_assistant(items),
                            })
                        }
                    }
                }
                other => Some(other),
            };
            if let Some(msg) = shaped {
                rebuilt.push(msg);
            }
        }
        *messages = rebuilt;
    }

    fn shape_max_tokens(&self, req: &MessageRequest) -> MaxTokensSpec {
        match self.max_tokens_key {
            MaxTokensKey::MaxCompletionTokens => {
                MaxTokensSpec::MaxCompletionTokens(u64::from(req.max_tokens))
            }
            MaxTokensKey::MaxTokens => MaxTokensSpec::MaxTokens(u64::from(req.max_tokens)),
        }
    }
}

/// Rebuild a non-empty `OneOrMany<AssistantContent>`, substituting a single
/// empty text block only as an unreachable fallback (rig requires non-empty).
#[cfg(any(feature = "openai", feature = "deepseek", feature = "openai-compat"))]
fn one_or_many_assistant(items: Vec<AssistantContent>) -> OneOrMany<AssistantContent> {
    OneOrMany::many(items).unwrap_or_else(|_| OneOrMany::one(AssistantContent::text(String::new())))
}

/// Anthropic shaper: forwards the structured `system` prompt (with per-block
/// `cache_control`) plus `thinking` / `metadata` through rig's
/// `additional_params`, deliberately bypassing rig's plain-text `preamble`.
///
/// rig's `AnthropicCompletionRequest` carries a named `system:
/// Vec<SystemContent>` field built from `CompletionRequest.preamble`, alongside
/// a `#[serde(flatten)] additional_params`. By returning `None` from
/// [`RequestShaper::system_message`], rig's preamble stays `None` → the named
/// `system` is `vec![]` → it is dropped by `skip_serializing_if = "Vec::is_empty"`
/// → the `system` key we inject via `additional_params` becomes the *sole*
/// top-level `system` field Anthropic sees, preserving the per-block
/// `cache_control` breakpoints CodeSmith's `SystemPrompt::Blocks` carries.
/// (Verified at `rig-core-0.39.0/src/providers/anthropic/completion.rs:2301` —
/// rig never strips a caller-supplied `system` from `additional_params`.)
#[cfg(feature = "anthropic")]
pub(crate) struct AnthropicShaper;

#[cfg(feature = "anthropic")]
impl RequestShaper for AnthropicShaper {
    fn provider_name(&self) -> &'static str {
        "anthropic"
    }

    fn system_message(&self, _system: &SystemPrompt) -> Option<String> {
        // Routed through `additional_params` instead — see the struct docs.
        None
    }

    fn additional_params(&self, req: &MessageRequest) -> Option<serde_json::Value> {
        let mut map = serde_json::Map::new();
        if let Some(system) = &req.system {
            // `SystemPrompt` is `#[serde(untagged)]`: `Text(String)` serializes
            // to a plain string (Anthropic accepts that), `Blocks(_)` to the
            // `[{type, text, cache_control?}]` array with breakpoints intact.
            match serde_json::to_value(system) {
                Ok(value) => {
                    map.insert("system".to_string(), value);
                }
                Err(err) => {
                    // A swallowed failure here sent the request with no
                    // system prompt at all and nothing observable. Degrade
                    // to the plain-text form (as `GenericShaper` does) so the
                    // prompt is never silently lost; only the per-block
                    // cache_control breakpoints are given up.
                    tracing::warn!(
                        %err,
                        "failed to serialize structured system prompt; falling back to plain text"
                    );
                    let text = match system {
                        SystemPrompt::Text(s) => s.clone(),
                        SystemPrompt::Blocks(blocks) => blocks
                            .iter()
                            .map(|b| b.text.clone())
                            .collect::<Vec<_>>()
                            .join("\n\n"),
                    };
                    map.insert("system".to_string(), serde_json::Value::String(text));
                }
            }
        }
        if let Some(thinking) = req.thinking.clone() {
            map.insert("thinking".to_string(), thinking);
        }
        if let Some(metadata) = req.metadata.clone() {
            map.insert("metadata".to_string(), metadata);
        }
        if map.is_empty() {
            None
        } else {
            Some(serde_json::Value::Object(map))
        }
    }

    fn shape_tools(&self, tools: &[Tool]) -> (Vec<ToolDefinition>, Option<serde_json::Value>) {
        (convert::tools_to_rig(tools), None)
    }

    fn shape_tool_choice(&self, tc: &serde_json::Value) -> Option<ToolChoice> {
        convert::tool_choice_to_rig(tc)
    }
}

/// Shaper for the OpenAI Responses API (`/responses`): a plain preamble, the
/// typed tool path, and `additional_params` in the Responses dialect —
/// `reasoning_effort` becomes `reasoning.effort` (the tiers the API names,
/// verbatim; anything else, `off` included, sends nothing and leaves the
/// model's default), `metadata` rides as the string-valued map the API
/// accepts, and `thinking` is dropped (the API has no such field — reasoning
/// is the effort dial). What this shaper does not do: carry `function.strict`
/// (rig's typed tools have no `strict` slot) or replay reasoning items (see
/// [`strip_reasoning`]).
#[cfg(feature = "openai-responses")]
pub(crate) struct ResponsesShaper {
    name: &'static str,
}

#[cfg(feature = "openai-responses")]
impl ResponsesShaper {
    pub(crate) fn new(name: &'static str) -> Self {
        Self { name }
    }
}

#[cfg(feature = "openai-responses")]
impl RequestShaper for ResponsesShaper {
    fn provider_name(&self) -> &'static str {
        self.name
    }

    fn system_message(&self, system: &SystemPrompt) -> Option<String> {
        Some(system_text(system))
    }

    fn additional_params(&self, req: &MessageRequest) -> Option<serde_json::Value> {
        let mut map = serde_json::Map::new();
        if let Some(metadata) = req.metadata.as_ref().and_then(|value| value.as_object()) {
            let strings: serde_json::Map<String, serde_json::Value> = metadata
                .iter()
                .filter(|(_, value)| value.is_string())
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect();
            if !strings.is_empty() {
                map.insert("metadata".to_string(), serde_json::Value::Object(strings));
            }
        }
        // rig adds `include: [reasoning.encrypted_content]` beside a `reasoning`
        // param on its own; the tiers are the API's own vocabulary, so they
        // pass through unchanged rather than being re-scaled per model.
        if let Some(effort) = req.reasoning_effort.as_deref().map(str::trim)
            && matches!(effort, "minimal" | "low" | "medium" | "high" | "xhigh")
        {
            map.insert(
                "reasoning".to_string(),
                serde_json::json!({ "effort": effort }),
            );
        }
        if map.is_empty() {
            None
        } else {
            Some(serde_json::Value::Object(map))
        }
    }

    fn shape_tools(&self, tools: &[Tool]) -> (Vec<ToolDefinition>, Option<serde_json::Value>) {
        (convert::tools_to_rig(tools), None)
    }

    fn shape_tool_choice(&self, tc: &serde_json::Value) -> Option<ToolChoice> {
        convert::tool_choice_to_rig(tc)
    }

    fn shape_messages(&self, messages: &mut Vec<RigMessage>, _req: &MessageRequest) {
        strip_reasoning(messages);
    }
}

/// Shaper for Google Gemini `generateContent`: a plain preamble (rig lifts it
/// into `systemInstruction`), the typed tool path, and one `additional_params`
/// job — rig applies the typed `temperature` / `max_tokens` onto
/// `generationConfig` only when that object exists, so it is always emitted,
/// carrying `topP` (rig's builder has no `top_p` setter). What this shaper
/// does not do: forward `thinking` / `metadata` / `reasoning_effort` (the API
/// rejects unknown top-level fields, and CodeSmith's effort tiers have no
/// Gemini generation-config spelling) or replay thought blocks (see
/// [`strip_reasoning`]).
#[cfg(feature = "google-gemini")]
pub(crate) struct GeminiShaper {
    name: &'static str,
}

#[cfg(feature = "google-gemini")]
impl GeminiShaper {
    pub(crate) fn new(name: &'static str) -> Self {
        Self { name }
    }
}

#[cfg(feature = "google-gemini")]
impl RequestShaper for GeminiShaper {
    fn provider_name(&self) -> &'static str {
        self.name
    }

    fn system_message(&self, system: &SystemPrompt) -> Option<String> {
        Some(system_text(system))
    }

    fn additional_params(&self, req: &MessageRequest) -> Option<serde_json::Value> {
        let mut generation = serde_json::Map::new();
        if let Some(top_p) = req.top_p {
            generation.insert("topP".to_string(), serde_json::json!(f64::from(top_p)));
        }
        Some(serde_json::json!({ "generationConfig": generation }))
    }

    fn shape_tools(&self, tools: &[Tool]) -> (Vec<ToolDefinition>, Option<serde_json::Value>) {
        (convert::tools_to_rig(tools), None)
    }

    fn shape_tool_choice(&self, tc: &serde_json::Value) -> Option<ToolChoice> {
        convert::tool_choice_to_rig(tc)
    }

    fn shape_messages(&self, messages: &mut Vec<RigMessage>, _req: &MessageRequest) {
        strip_reasoning(messages);
    }
}

/// `strip_reasoning`: a reasoning block leaves its turn, a reasoning-only
/// turn leaves the history, and every other turn is untouched.
#[cfg(all(test, any(feature = "openai-responses", feature = "google-gemini")))]
mod strip_tests {
    use super::*;

    fn assistant(items: Vec<AssistantContent>) -> RigMessage {
        RigMessage::Assistant {
            id: None,
            content: OneOrMany::many(items).expect("a non-empty assistant turn"),
        }
    }

    #[test]
    fn strip_reasoning_keeps_text_and_drops_reasoning_only_turns() {
        let mut mixed = vec![
            assistant(vec![
                AssistantContent::reasoning("hidden"),
                AssistantContent::text("answer"),
            ]),
            RigMessage::user("question"),
        ];
        strip_reasoning(&mut mixed);
        assert_eq!(mixed.len(), 2, "a turn with text survives the strip");
        let RigMessage::Assistant { content, .. } = &mixed[0] else {
            panic!("the assistant turn stays an assistant turn");
        };
        assert!(
            content
                .iter()
                .all(|item| !matches!(item, AssistantContent::Reasoning(_))),
            "the reasoning block is gone"
        );
        assert!(matches!(mixed[1], RigMessage::User { .. }));

        let mut reasoning_only = vec![
            assistant(vec![AssistantContent::reasoning("hidden")]),
            RigMessage::user("question"),
        ];
        strip_reasoning(&mut reasoning_only);
        assert_eq!(reasoning_only.len(), 1, "a reasoning-only turn is dropped");
        assert!(matches!(reasoning_only[0], RigMessage::User { .. }));
    }
}

/// The Responses dialect of `additional_params`.
#[cfg(all(test, feature = "openai-responses"))]
mod responses_shaper_tests {
    use super::*;

    fn req(effort: Option<&str>, thinking: Option<serde_json::Value>) -> MessageRequest {
        MessageRequest {
            model: "gpt-5".to_string(),
            messages: Vec::new(),
            max_tokens: 16,
            system: None,
            tools: None,
            tool_choice: None,
            metadata: Some(serde_json::json!({ "session": "s-1", "count": 7 })),
            thinking,
            reasoning_effort: effort.map(str::to_string),
            stream: None,
            temperature: None,
            top_p: None,
        }
    }

    /// Effort tiers the API names pass through as `reasoning.effort`; the
    /// engine's `off` and unknown tiers send nothing. `thinking` is dropped,
    /// `metadata` keeps its string-valued keys only.
    #[test]
    fn responses_shaper_maps_effort_and_filters_metadata() {
        let shaper = ResponsesShaper::new("acme");
        let params = shaper
            .additional_params(&req(
                Some(" high "),
                Some(serde_json::json!({ "type": "enabled" })),
            ))
            .unwrap();
        assert_eq!(params["reasoning"], serde_json::json!({ "effort": "high" }));
        assert_eq!(params["metadata"], serde_json::json!({ "session": "s-1" }));
        assert!(params.get("thinking").is_none());
        let params = shaper.additional_params(&req(Some("off"), None)).unwrap();
        assert_eq!(
            params,
            serde_json::json!({ "metadata": { "session": "s-1" } })
        );
        assert!(shaper.additional_params(&req(None, None)).is_some());
        let mut bare = req(None, None);
        bare.metadata = None;
        assert!(shaper.additional_params(&bare).is_none());
        assert_eq!(shaper.provider_name(), "acme");
    }
}

/// The Gemini dialect of `additional_params`.
#[cfg(all(test, feature = "google-gemini"))]
mod gemini_shaper_tests {
    use super::*;

    fn req(top_p: Option<f32>) -> MessageRequest {
        MessageRequest {
            model: "gemini-2.5-flash".to_string(),
            messages: Vec::new(),
            max_tokens: 16,
            system: None,
            tools: None,
            tool_choice: None,
            metadata: Some(serde_json::json!({ "session": "s-1" })),
            thinking: Some(serde_json::json!({ "type": "enabled" })),
            reasoning_effort: Some("high".to_string()),
            stream: None,
            temperature: None,
            top_p,
        }
    }

    /// `generationConfig` is always present (rig applies the typed
    /// temperature / max_tokens only onto an existing config), carrying
    /// `topP` when set; nothing else CodeSmith carries is forwarded.
    #[test]
    fn gemini_shaper_always_emits_generation_config() {
        let shaper = GeminiShaper::new("gemini");
        assert_eq!(
            shaper.additional_params(&req(None)).unwrap(),
            serde_json::json!({ "generationConfig": {} })
        );
        assert_eq!(
            shaper.additional_params(&req(Some(0.5))).unwrap()["generationConfig"]["topP"],
            serde_json::json!(0.5)
        );
        assert_eq!(shaper.provider_name(), "gemini");
    }
}

#[cfg(all(
    test,
    any(feature = "openai", feature = "deepseek", feature = "openai-compat")
))]
mod tests {
    use super::*;
    use codesmith_agent::models::MessageRequest;
    use rig_core::completion::message::{AssistantContent, ToolCall as RigToolCall, ToolFunction};
    use serde_json::json;

    /// Minimal `MessageRequest` carrying only the fields `shape_messages` and
    /// `shape_max_tokens` consult (`model`, `max_tokens`, `reasoning_effort`).
    fn req_for(model: &str, effort: Option<&str>) -> MessageRequest {
        MessageRequest {
            model: model.to_string(),
            messages: Vec::new(),
            max_tokens: 1024,
            system: None,
            tools: None,
            tool_choice: None,
            metadata: None,
            thinking: None,
            reasoning_effort: effort.map(str::to_string),
            stream: None,
            temperature: None,
            top_p: None,
        }
    }

    fn assistant(items: Vec<AssistantContent>) -> RigMessage {
        RigMessage::Assistant {
            id: None,
            content: one_or_many_assistant(items),
        }
    }

    /// Borrow every `AssistantContent` block of an assistant turn, in order.
    fn assistant_items(msg: &RigMessage) -> Vec<&AssistantContent> {
        match msg {
            RigMessage::Assistant { content, .. } => content.iter().collect(),
            _ => Vec::new(),
        }
    }

    fn tool_call(id: &str, name: &str) -> AssistantContent {
        AssistantContent::ToolCall(RigToolCall::new(
            id.to_string(),
            ToolFunction::new(name.to_string(), json!({})),
        ))
    }

    /// `shape_messages` must strip `reasoning_content` for providers/models
    /// that reject it (#1542) while keeping the surrounding text intact.
    #[test]
    fn shape_messages_strips_reasoning_for_non_replay_provider() {
        let shaper = GenericShaper::new("openai");
        let mut messages = vec![assistant(vec![
            AssistantContent::reasoning("secret thoughts"),
            AssistantContent::text("answer"),
        ])];
        shaper.shape_messages(&mut messages, &req_for("gpt-4", None));
        let items = assistant_items(&messages[0]);
        assert!(
            items.iter().any(|c| matches!(c, AssistantContent::Text(_))),
            "text block must survive the strip"
        );
        assert!(
            !items
                .iter()
                .any(|c| matches!(c, AssistantContent::Reasoning(_))),
            "reasoning must be stripped for a non-replay provider"
        );
    }

    /// A reasoning-only assistant turn becomes empty after the strip and must
    /// be dropped outright — rig would reject an empty `Assistant` message.
    #[test]
    fn shape_messages_drops_reasoning_only_assistant_turn() {
        let shaper = GenericShaper::new("openai");
        let mut messages = vec![
            assistant(vec![AssistantContent::reasoning("only thoughts")]),
            assistant(vec![AssistantContent::text("kept")]),
        ];
        shaper.shape_messages(&mut messages, &req_for("gpt-4", None));
        assert_eq!(messages.len(), 1, "reasoning-only turn must be dropped");
        let items = assistant_items(&messages[0]);
        assert!(items.iter().any(|c| matches!(
            c,
            AssistantContent::Text(t) if t.text() == "kept"
        )));
    }

    /// DeepSeek thinking-mode replay: a tool-call assistant turn lacking
    /// `reasoning_content` must get a placeholder injected (#1739 / #1694).
    #[test]
    fn shape_messages_injects_reasoning_placeholder_on_toolcall_replay() {
        let shaper = GenericShaper::new("deepseek");
        let mut messages = vec![assistant(vec![tool_call("call_1", "search")])];
        shaper.shape_messages(&mut messages, &req_for("deepseek-reasoner", None));
        let items = assistant_items(&messages[0]);
        assert!(
            items
                .iter()
                .any(|c| matches!(c, AssistantContent::ToolCall(_))),
            "tool call must be kept"
        );
        assert!(
            items
                .iter()
                .any(|c| matches!(c, AssistantContent::Reasoning(_))),
            "placeholder reasoning must be injected on a reasoning-less tool-call turn"
        );
    }

    /// When a replay tool-call turn already carries reasoning, the shaper must
    /// keep it and NOT inject a duplicate placeholder. (`Reasoning.content` is
    /// private to rig, so we assert presence + singularity rather than text.)
    #[test]
    fn shape_messages_keeps_reasoning_on_replay_toolcall_turn() {
        let shaper = GenericShaper::new("deepseek");
        let mut messages = vec![assistant(vec![
            AssistantContent::reasoning("real thoughts"),
            tool_call("call_1", "search"),
        ])];
        shaper.shape_messages(&mut messages, &req_for("deepseek-reasoner", None));
        let items = assistant_items(&messages[0]);
        let reasoning_count = items
            .iter()
            .filter(|c| matches!(c, AssistantContent::Reasoning(_)))
            .count();
        assert_eq!(
            reasoning_count, 1,
            "existing reasoning must survive (not stripped), with no duplicate placeholder"
        );
        assert!(
            items
                .iter()
                .any(|c| matches!(c, AssistantContent::ToolCall(_))),
            "tool call must be kept"
        );
    }

    /// `reasoning_effort = "off"` disables replay even for a DeepSeek
    /// reasoning model, so reasoning is stripped like any non-replay turn.
    #[test]
    fn shape_messages_off_effort_disables_replay_and_strips() {
        let shaper = GenericShaper::new("deepseek");
        let mut messages = vec![assistant(vec![
            AssistantContent::reasoning("thoughts"),
            AssistantContent::text("answer"),
        ])];
        shaper.shape_messages(&mut messages, &req_for("deepseek-reasoner", Some("off")));
        let items = assistant_items(&messages[0]);
        assert!(
            !items
                .iter()
                .any(|c| matches!(c, AssistantContent::Reasoning(_))),
            "effort=off must disable replay and strip reasoning"
        );
        assert!(items.iter().any(|c| matches!(c, AssistantContent::Text(_))));
    }

    fn assert_max_tokens(spec: MaxTokensSpec, expected_n: u64, expect_completion: bool) {
        match (spec, expect_completion) {
            (MaxTokensSpec::MaxTokens(n), false) => assert_eq!(n, expected_n),
            (MaxTokensSpec::MaxCompletionTokens(n), true) => assert_eq!(n, expected_n),
            (MaxTokensSpec::MaxTokens(_), true) => {
                panic!("expected MaxCompletionTokens, got MaxTokens")
            }
            (MaxTokensSpec::MaxCompletionTokens(_), false) => {
                panic!("expected MaxTokens, got MaxCompletionTokens")
            }
        }
    }

    /// Xiaomi's API rejects `max_tokens` and requires the
    /// `max_completion_tokens` rename (same value, different key — not a
    /// clamp).
    #[test]
    fn shape_max_tokens_xiaomi_mimo_uses_max_completion_tokens() {
        let shaper = GenericShaper::new("xiaomi-mimo");
        assert_max_tokens(
            shaper.shape_max_tokens(&req_for("mimo-7b", None)),
            1024,
            true,
        );
    }

    /// Every other openai-compat provider keeps the standard `max_tokens` wire
    /// field.
    #[test]
    fn shape_max_tokens_openrouter_uses_max_tokens() {
        let shaper = GenericShaper::new("openrouter");
        assert_max_tokens(
            shaper.shape_max_tokens(&req_for("deepseek/deepseek-chat", None)),
            1024,
            false,
        );
    }

    /// The wire key is resolved once at construction; the per-request path
    /// matches the enum, never the tag string.
    #[test]
    fn max_tokens_key_resolves_at_construction() {
        assert_eq!(
            MaxTokensKey::for_provider("xiaomi-mimo"),
            MaxTokensKey::MaxCompletionTokens
        );
        assert_eq!(
            MaxTokensKey::for_provider("openrouter"),
            MaxTokensKey::MaxTokens
        );
        assert_eq!(
            GenericShaper::new("xiaomi-mimo").max_tokens_key,
            MaxTokensKey::MaxCompletionTokens
        );
    }

    /// The structured system prompt rides `additional_params` as exactly one
    /// `system` key with its per-block `cache_control` intact — the half of
    /// the single-`system`-key invariant this crate owns (rig's side is that
    /// its empty named `system` is skipped; see the `AnthropicShaper` docs).
    #[cfg(feature = "anthropic")]
    #[test]
    fn anthropic_system_blocks_ride_additional_params_with_cache_control() {
        use codesmith_agent::models::{CacheControl, SystemBlock};
        let mut req = req_for("claude", None);
        req.system = Some(SystemPrompt::Blocks(vec![
            SystemBlock {
                block_type: "text".to_string(),
                text: "stable prefix".to_string(),
                cache_control: Some(CacheControl {
                    cache_type: "ephemeral".to_string(),
                }),
            },
            SystemBlock {
                block_type: "text".to_string(),
                text: "tail".to_string(),
                cache_control: None,
            },
        ]));
        let params = AnthropicShaper
            .additional_params(&req)
            .expect("system produces params");
        let map = params.as_object().expect("object");
        assert_eq!(map.keys().filter(|k| *k == "system").count(), 1);
        let blocks = map["system"].as_array().expect("blocks array");
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0]["cache_control"]["type"], "ephemeral");
        assert!(blocks[1].get("cache_control").is_none());
        // And the preamble path stays empty so rig's named `system` is skipped.
        assert!(
            AnthropicShaper
                .system_message(req.system.as_ref().unwrap())
                .is_none()
        );
    }

    /// A strict tool set (`Tool::strict == Some(true)`, set by the engine's
    /// `strict_tool_mode`) has no rig `ToolDefinition` slot: it rides
    /// `additional_params.tools` as the OpenAI/DeepSeek function-tool array
    /// with `function.strict: true`, leaving the typed tools array empty so
    /// the flattened override is the only `tools` key on the wire.
    #[test]
    fn generic_shaper_carries_strict_tools_in_additional_params() {
        let shaper = GenericShaper::new("deepseek");
        let tools = vec![
            Tool {
                tool_type: None,
                name: "lookup".to_string(),
                description: "Lookup".to_string(),
                input_schema: serde_json::json!({
                    "type": "object",
                    "properties": { "q": { "type": "string" } },
                    "required": ["q"],
                    "additionalProperties": false
                }),
                output_schema: None,
                allowed_callers: None,
                defer_loading: None,
                input_examples: None,
                strict: Some(true),
                cache_control: None,
            },
            Tool {
                tool_type: None,
                name: "plain".to_string(),
                description: "Plain".to_string(),
                input_schema: serde_json::json!({"type": "object", "properties": {}}),
                output_schema: None,
                allowed_callers: None,
                defer_loading: None,
                input_examples: None,
                strict: None,
                cache_control: None,
            },
        ];
        let (rig_tools, extra) = shaper.shape_tools(&tools);
        assert!(
            rig_tools.is_empty(),
            "the override replaces the typed tools"
        );
        let extra = extra.expect("strict tools produce additional_params");
        let wire = extra["tools"].as_array().expect("tools array");
        assert_eq!(wire.len(), 2);
        assert_eq!(wire[0]["type"], "function");
        assert_eq!(wire[0]["function"]["name"], "lookup");
        assert_eq!(wire[0]["function"]["strict"], true);
        assert_eq!(wire[0]["function"]["parameters"]["required"][0], "q");
        assert!(wire[1]["function"].get("strict").is_none());
    }

    /// A non-beta DeepSeek URL opts out of the beta-only strict feature
    /// (PROVIDERS.md; `codesmith doctor` reports `function_strict_sent:
    /// false` for it): the shaper built for such an endpoint drops `strict`
    /// on the typed path instead of riding `additional_params`, while the
    /// default construction stays strict-capable.
    #[test]
    fn generic_shaper_drops_strict_for_an_endpoint_that_opts_out() {
        let strict_tool = Tool {
            tool_type: None,
            name: "lookup".to_string(),
            description: "Lookup".to_string(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": { "q": { "type": "string" } },
                "required": ["q"],
                "additionalProperties": false
            }),
            output_schema: None,
            allowed_callers: None,
            defer_loading: None,
            input_examples: None,
            strict: Some(true),
            cache_control: None,
        };

        let (rig_tools, extra) = GenericShaper::new("deepseek")
            .with_strict_tools(false)
            .shape_tools(std::slice::from_ref(&strict_tool));
        assert!(
            extra.is_none(),
            "an opted-out endpoint carries no strict override: {extra:?}"
        );
        assert_eq!(rig_tools.len(), 1);
        assert_eq!(rig_tools[0].name, "lookup");

        let (rig_tools, extra) = GenericShaper::new("deepseek").shape_tools(&[strict_tool]);
        assert!(rig_tools.is_empty(), "the default stays strict-capable");
        assert!(extra.is_some());
    }
}
