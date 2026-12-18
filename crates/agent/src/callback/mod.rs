//! # Observation callbacks
//!
//! The LangChain `Callbacks` analog: a trait an executor invokes at each phase
//! of the agent loop (LLM start/end, tool start/end, step, completion) so the
//! run is **observable** without the core depending on a host's UI/event
//! channel. All methods default to no-ops, so a host wires only the hooks it
//! cares about.
//!
//! This is deliberately a Rust trait (in-process), distinct from the existing
//! `mpsc::Sender<Event>` push channel and the shell-command `HookHost` in
//! `codesmith-agent-runtime` — those are bridged onto this trait in a later
//! ROADMAP §E slice. See `ARCHITECTURE.md` ("Framework-core agent seam").

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use crate::models::{ContentBlock, MessageRequest};
use crate::tools::{ToolError, ToolResult};

/// Why an [`crate::executor::AgentExecutor`] run stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StopReason {
    /// The model produced an assistant turn with no tool calls — the run is
    /// finished.
    NoToolCalls,
    /// The step budget (`max_steps`) was exhausted mid-tool-loop.
    MaxSteps,
    /// The run aborted with an error.
    ///
    /// The payload is a display-only message (v1 simplification): hosts
    /// should surface it verbatim, never parse it — the underlying error
    /// kind/`source()` chain is not recoverable from the string.
    Error(String),
    /// The run was cancelled (user/external interruption). Distinct from
    /// [`StopReason::Error`] so the host can surface "cancelled" rather than
    /// "error" — mirrors production's `TurnOutcomeStatus::Interrupted`.
    Interrupted,
    /// The user approved a plan and the harness ended the turn there.
    ///
    /// Neither an error nor the model's decision: a Plan-mode turn's tool
    /// registry carries no write tools, so once `exit_plan_mode` is approved
    /// the turn has nothing left it can do, and the toolset a restored mode
    /// brings is built at the *next* turn's start. Hosts should surface it as
    /// a completed turn that hands back to the user, not as a failure.
    PlanApproved,
    /// The provider stopped on its output token limit before the response
    /// carried a tool call, so the turn ends on a message the model never
    /// finished — a final answer cut mid-sentence, or reasoning that never
    /// reached the tool call it announced. Neither the model's decision nor
    /// an error: hosts surface it as an unexpected stop (the desktop maps it
    /// to the client's `max-tokens` turn end), never as a clean completion.
    MaxTokens,
}

impl StopReason {
    /// The extension-facing reason for this stop: the same taxonomy without
    /// the error payload. `PlanApproved` ends a turn the model left without
    /// tool calls, so it reports `NoToolCalls`.
    #[must_use]
    pub fn turn_end_reason(&self) -> crate::extension::TurnEndReason {
        match self {
            StopReason::NoToolCalls | StopReason::PlanApproved => {
                crate::extension::TurnEndReason::NoToolCalls
            }
            StopReason::MaxSteps => crate::extension::TurnEndReason::MaxSteps,
            StopReason::MaxTokens => crate::extension::TurnEndReason::MaxTokens,
            StopReason::Interrupted => crate::extension::TurnEndReason::Interrupted,
            StopReason::Error(_) => crate::extension::TurnEndReason::Error,
        }
    }
}

/// A UI-relevant streaming event, emitted by the inline stream reducer in real
/// time (not buffered until stream end). Two families of variant:
///
/// - **Content deltas** ([`StreamDelta::Text`] / [`StreamDelta::Thinking`]):
///   incremental text/thinking chunks that flow to the host's UI as they
///   arrive. Tool-input JSON deltas are **not** emitted here (they're assembled
///   into the final [`ContentBlock::ToolUse`] block, which is not user-visible
///   until `on_llm_end`).
/// - **Block-lifecycle markers** ([`StreamDelta::MessageStarted`] /
///   [`StreamDelta::ThinkingStarted`] / [`StreamDelta::ThinkingComplete`] /
///   [`StreamDelta::MessageComplete`] / [`StreamDelta::ToolCallStarted`]):
///   block-boundary signals synthesized at `ContentBlockStart` /
///   `ContentBlockStop` (no incremental content payload — `ToolCallStarted`
///   carries the finalized tool input but it's not a delta). They let the
///   host's UI frame a block before its first delta arrives, mark it done when
///   its last delta lands, and announce a tool call as soon as its input is
///   finalized — matching the production `Event::MessageStarted` /
///   `Event::ThinkingStarted` / `Event::ThinkingComplete` /
///   `Event::MessageComplete` / `Event::ToolCallStarted` emissions.
///
/// The `index` is the content-block index from the wire `StreamEvent`, so a
/// host can correlate deltas with their block (matching the production
/// `Event::MessageDelta { index, .. }` / `Event::ThinkingDelta { index, .. }`).
#[derive(Debug, Clone)]
pub enum StreamDelta {
    /// Incremental assistant text (maps to `Event::MessageDelta`).
    Text {
        /// Content-block index from the wire stream event.
        index: usize,
        /// The incremental text chunk.
        content: String,
    },
    /// Incremental reasoning/thinking text (maps to `Event::ThinkingDelta`).
    Thinking {
        /// Content-block index from the wire stream event.
        index: usize,
        /// The incremental thinking chunk.
        content: String,
    },
    /// A text block started (maps to `Event::MessageStarted`). Fired at
    /// `ContentBlockStart::Text`, before the block's first [`StreamDelta::Text`]
    /// delta — lets the host frame the message before content lands.
    MessageStarted {
        /// Content-block index from the wire stream event.
        index: usize,
    },
    /// A thinking block started (maps to `Event::ThinkingStarted`). Fired at
    /// `ContentBlockStart::Thinking`, before the block's first
    /// [`StreamDelta::Thinking`] delta.
    ThinkingStarted {
        /// Content-block index from the wire stream event.
        index: usize,
    },
    /// A thinking block completed (maps to `Event::ThinkingComplete`). Fired at
    /// `ContentBlockStop` for a thinking block, after its last
    /// [`StreamDelta::Thinking`] delta.
    ThinkingComplete {
        /// Content-block index from the wire stream event.
        index: usize,
    },
    /// A text block completed (maps to `Event::MessageComplete`). Fired at
    /// `ContentBlockStop` for a text block, after its last [`StreamDelta::Text`]
    /// delta.
    MessageComplete {
        /// Content-block index from the wire stream event.
        index: usize,
    },
    /// A tool call was finalized (maps to `Event::ToolCallStarted`). Fired at
    /// `ContentBlockStop` for a tool block, after the tool-input JSON is fully
    /// assembled — lets the host's UI show "calling X" before the tool actually
    /// executes (and before the execute-time [`Callback::on_tool_start`], which
    /// the bridge deduplicates against this stream-time emission).
    ToolCallStarted {
        /// The wire tool-call id from `ContentBlockStart::ToolUse { id, .. }`.
        id: String,
        /// The tool name.
        name: String,
        /// The finalized tool input (parsed from `InputJsonDelta` fragments).
        input: serde_json::Value,
    },
}

/// No-op boxed future, the default body for every [`Callback`] method.
///
/// `'static` so it satisfies any `'a` the caller ties to `&self` + the params.
fn noop<'a>() -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
    Box::pin(async {})
}

/// Observation hooks for an agent run. Every method has a default no-op; impl
/// only the ones you need. Methods are async (boxed future, matching
/// [`crate::llm_client::LlmClient`]) so a host can do I/O (telemetry, tracing)
/// without blocking the executor.
///
/// The single lifetime `'a` ties `&self` and each borrowed argument together, so
/// an impl may forward the request/response/content **by reference** (zero-copy)
/// — the returned future borrows them for `'a`.
///
/// # Fault isolation
///
/// Hooks are awaited inline on the executor's task with no isolation and no
/// error channel: a hook that hangs stalls the run, a hook that panics
/// unwinds into the executor (aborting the run for every other observer),
/// and hook failures — including an `on_complete(StopReason::Error(..))`
/// that itself fails — are structurally unreportable. Containing a risky
/// observer (external telemetry, a UI bridge) is the observer's job: wrap it
/// in its own task/timeout before composing it into a [`CallbackSet`].
pub trait Callback: Send + Sync {
    /// Fired just before the LLM stream request is issued.
    fn on_llm_start<'a>(
        &'a self,
        request: &'a MessageRequest,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        let _ = request;
        noop()
    }

    /// Fired after the stream closed, with the assembled assistant content
    /// blocks (text / thinking / tool_use).
    fn on_llm_end<'a>(
        &'a self,
        content: &'a [ContentBlock],
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        let _ = content;
        noop()
    }

    /// Fired before a tool is executed. The `id` is the wire tool-call id
    /// from `ContentBlock::ToolUse { id, .. }` — a host uses it to correlate
    /// `ToolCallStarted`↔`ToolCallComplete` and to deduplicate a stream-time
    /// `StreamDelta::ToolCallStarted` (if the host already announced the call
    /// during streaming, it can skip the execute-time re-announcement).
    fn on_tool_start<'a>(
        &'a self,
        id: &'a str,
        name: &'a str,
        input: &'a serde_json::Value,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        let _ = (id, name, input);
        noop()
    }

    /// Fired after a tool returns, with its outcome.
    fn on_tool_end<'a>(
        &'a self,
        name: &'a str,
        result: &'a Result<ToolResult, ToolError>,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        let _ = (name, result);
        noop()
    }

    /// Fired for mid-execution progress from a streaming tool (§F2c). Default
    /// no-op. NOTE: the host has no streaming `Tool` contract yet (`Tool::run`
    /// is one-shot — see `crates/agent/src/tools/mod.rs`), so nothing fires
    /// this today. It is the forward-looking API surface for
    /// `ExtensionEvent::ToolExecutionUpdate`; genuine streaming progress
    /// awaits a streaming `Tool` variant (§F-later). The `id` is the wire
    /// tool-call id (correlates with [`Callback::on_tool_start`]); `message`
    /// is a free-form progress string from the tool.
    fn on_tool_progress<'a>(
        &'a self,
        id: &'a str,
        name: &'a str,
        message: &'a str,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        let _ = (id, name, message);
        noop()
    }

    /// Fired at the end of each loop step (after tool results are fed back).
    fn on_step<'a>(&'a self, step: u32) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        let _ = step;
        noop()
    }

    /// Fired once when the run stops, with the [`StopReason`].
    fn on_complete<'a>(
        &'a self,
        reason: &'a StopReason,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        let _ = reason;
        noop()
    }

    /// Fired for each streaming text/thinking delta, in real time as the LLM
    /// stream produces them (before [`Callback::on_llm_end`]). Default no-op;
    /// a host that wants live UI streaming implements this to push deltas to
    /// its event channel. The `index` correlates consecutive deltas that
    /// belong to the same content block.
    ///
    /// This is the framework seam for the production stream-reduction loop's
    /// `Event::MessageDelta` / `Event::ThinkingDelta` emission — without it,
    /// the executor buffers the whole stream before surfacing any content,
    /// which means the user sees nothing until the stream completes (and a
    /// mid-flight stream error loses all partial content).
    fn on_stream_delta<'a>(
        &'a self,
        delta: &'a StreamDelta,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        let _ = delta;
        noop()
    }
}

/// A [`Callback`] that does nothing — the default for simple embeds.
#[derive(Debug, Default)]
pub struct NoopCallback;

impl Callback for NoopCallback {}

/// Fan-out [`Callback`]: forwards every hook to each member, in registration
/// order. Use it when a host wants several observers (e.g. tracing + a UI
/// bridge) on one executor. Forwards every argument **by reference** (no clone).
///
/// No fault isolation between members: each hook is awaited sequentially on
/// the executor's task (see the trait-level contract), so one hanging member
/// stalls every later member and the run, and one panicking member aborts
/// the run for all — push only contained (spawn/timeout-wrapped) observers.
#[derive(Default)]
pub struct CallbackSet {
    callbacks: Vec<Arc<dyn Callback>>,
}

impl CallbackSet {
    /// Create an empty set.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a callback member.
    pub fn push(&mut self, callback: Arc<dyn Callback>) {
        self.callbacks.push(callback);
    }
}

impl Callback for CallbackSet {
    fn on_llm_start<'a>(
        &'a self,
        request: &'a MessageRequest,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            for cb in &self.callbacks {
                cb.on_llm_start(request).await;
            }
        })
    }

    fn on_llm_end<'a>(
        &'a self,
        content: &'a [ContentBlock],
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            for cb in &self.callbacks {
                cb.on_llm_end(content).await;
            }
        })
    }

    fn on_tool_start<'a>(
        &'a self,
        id: &'a str,
        name: &'a str,
        input: &'a serde_json::Value,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            for cb in &self.callbacks {
                cb.on_tool_start(id, name, input).await;
            }
        })
    }

    fn on_tool_end<'a>(
        &'a self,
        name: &'a str,
        result: &'a Result<ToolResult, ToolError>,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            for cb in &self.callbacks {
                cb.on_tool_end(name, result).await;
            }
        })
    }

    fn on_tool_progress<'a>(
        &'a self,
        id: &'a str,
        name: &'a str,
        message: &'a str,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            for cb in &self.callbacks {
                cb.on_tool_progress(id, name, message).await;
            }
        })
    }

    fn on_step<'a>(&'a self, step: u32) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            for cb in &self.callbacks {
                cb.on_step(step).await;
            }
        })
    }

    fn on_complete<'a>(
        &'a self,
        reason: &'a StopReason,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            for cb in &self.callbacks {
                cb.on_complete(reason).await;
            }
        })
    }

    fn on_stream_delta<'a>(
        &'a self,
        delta: &'a StreamDelta,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            for cb in &self.callbacks {
                cb.on_stream_delta(delta).await;
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Smoke: every default callback method is callable; the Noop has no observable effect.
    #[tokio::test]
    async fn noop_callback_defaults_are_callable() {
        let cb = NoopCallback;
        cb.on_step(0).await;
        cb.on_complete(&StopReason::NoToolCalls).await;
        cb.on_tool_start("t1", "echo", &serde_json::Value::Null)
            .await;
        cb.on_tool_progress("t1", "echo", "step 1").await;
        cb.on_stream_delta(&StreamDelta::Text {
            index: 0,
            content: "hello".to_string(),
        })
        .await;
        cb.on_stream_delta(&StreamDelta::MessageStarted { index: 0 })
            .await;
        cb.on_stream_delta(&StreamDelta::MessageComplete { index: 0 })
            .await;
        cb.on_stream_delta(&StreamDelta::ToolCallStarted {
            id: "t1".to_string(),
            name: "echo".to_string(),
            input: serde_json::Value::Null,
        })
        .await;
    }

    #[tokio::test]
    async fn callback_set_fans_out() {
        use std::sync::Arc as StdArc;
        use std::sync::atomic::{AtomicU32, Ordering};

        struct Counter(StdArc<AtomicU32>);
        impl Callback for Counter {
            fn on_step<'a>(&'a self, _step: u32) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
                let c = self.0.clone();
                Box::pin(async move {
                    c.fetch_add(1, Ordering::SeqCst);
                })
            }
        }

        let count = StdArc::new(AtomicU32::new(0));
        let mut set = CallbackSet::new();
        set.push(Arc::new(Counter(count.clone())));
        set.push(Arc::new(Counter(count.clone())));
        set.on_step(1).await;
        assert_eq!(count.load(Ordering::SeqCst), 2);
    }

    /// §F2c — `on_tool_progress` is a defaulted trait method (forward-looking
    /// API surface for `ExtensionEvent::ToolExecutionUpdate`; nothing fires it
    /// yet because `Tool::run` is one-shot). This test pins the default no-op +
    /// `CallbackSet` fan-out so the surface stays wired.
    #[tokio::test]
    async fn on_tool_progress_default_is_noop_and_fans_out() {
        use std::sync::Arc as StdArc;
        use std::sync::atomic::{AtomicU32, Ordering};

        struct ProgressCounter(StdArc<AtomicU32>);
        impl Callback for ProgressCounter {
            fn on_tool_progress<'a>(
                &'a self,
                _id: &'a str,
                _name: &'a str,
                _message: &'a str,
            ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
                let c = self.0.clone();
                Box::pin(async move {
                    c.fetch_add(1, Ordering::SeqCst);
                })
            }
        }

        // Default no-op: `NoopCallback` doesn't override it.
        let noop_cb = NoopCallback;
        noop_cb.on_tool_progress("t1", "echo", "step 1").await;

        // Fan-out: two members each increment once.
        let count = StdArc::new(AtomicU32::new(0));
        let mut set = CallbackSet::new();
        set.push(Arc::new(ProgressCounter(count.clone())));
        set.push(Arc::new(ProgressCounter(count.clone())));
        set.on_tool_progress("t1", "echo", "step 1").await;
        assert_eq!(count.load(Ordering::SeqCst), 2);
    }
}
