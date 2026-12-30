//! Durable thread/turn/item runtime for the HTTP API and background tasks.
//!
//! This module keeps DeepSeek-only execution while exposing Codex-like lifecycle
//! semantics (threads, turns, items, interrupt/steer, and replayable events).
//!
//! Recording-layer role (one of four layers; each owning module states its
//! role): for a **session-backed thread** — every CLI/ACP conversation and
//! every top-level runtime thread after its first turn — the saved session
//! (`~/.codesmith/sessions/<id>.json`) is the conversation record. This
//! module's turn/item files are that thread's live execution projection, and
//! the HTTP detail endpoint projects history from the session on read rather
//! than storing an imported copy. Every completed turn writes its settled
//! transcript back to the session, so `codesmith --resume` sees UI turns and
//! the desktop sees CLI turns.
//!
//! The per-thread JSONL event stream remains this module's durable activity
//! record: append-only, replayable, and the live tail clients follow.
//! Sub-agent threads (`origin = "subagent"`) keep no session; their child
//! journal is their record. The SQLite store (`codesmith-state`) indexes
//! threads for queries.
//!
//! Known limitations: single writer per session (the session store's own
//! rule — a CLI and a serve process resuming the same conversation at once
//! last-write-wins); a turn that emits no `SessionUpdated` (event channel
//! full, or a failure before any append) is not written back; and an
//! abandoned blank UI thread has no session file until its first turn.

// Background-task runtime — runs alongside the REPL. Raw stdio prints
// here would land on whichever terminal the foreground REPL happens to
// own, around its own output (the scroll-demon regression, #1085, was
// first seen against the ratatui TUI this binary no longer ships). Route
// everything through `tracing::*` instead — the binary's file log
// (`logging::file_log`) records it in `~/.codesmith/logs/`.
#![deny(clippy::print_stdout)]
#![deny(clippy::print_stderr)]

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{Mutex, broadcast, oneshot};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::app_state::AppMode;
use crate::automation_manager::wrap_automation_manager;
use crate::compaction::CompactionConfig;
use crate::config::{Config, MAX_SUBAGENTS};
use crate::core::coherence::CoherenceState;
use crate::core::engine::{CancelReason, EngineConfig, EngineHandle, SteerInput, spawn_engine};
use crate::core::events::{Event as EngineEvent, TurnOutcomeStatus};
use crate::models::{ContentBlock, Message, SystemPrompt, Usage};
use crate::task_manager::wrap_task_manager;
use crate::tools::plan::new_shared_plan_state;
use crate::tools::todo::new_shared_todo_list;
use codesmith_agent_runtime::compaction::micro_compact::is_cleared_tool_result;
use codesmith_agent_runtime::engine::RUNTIME_EVENT_PREFIX;
use codesmith_agent_runtime::ops::{Op, TurnPosture};
use codesmith_agent_runtime::tool_state::goal::{
    GoalSnapshot, SharedGoalState, new_shared_goal_state, new_shared_goal_state_from_host,
};
use codesmith_session::store::{
    FileSessionStore, SavedSession, SessionMetadata, create_saved_session_with_id_and_mode,
    extract_user_prompt, update_session,
};

mod subagent_journal;

const EVENT_CHANNEL_CAPACITY: usize = 1024;
const MAX_ACTIVE_THREADS_DEFAULT: usize = 8;
const SUMMARY_LIMIT: usize = 280;

fn validated_record_id<'a>(id: &'a str, label: &str) -> Result<&'a str> {
    let trimmed = id.trim();
    if trimmed.is_empty() {
        bail!("{label} cannot be empty");
    }
    if trimmed != id {
        bail!("{label} cannot contain leading or trailing whitespace");
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        bail!("{label} contains unsupported characters");
    }
    Ok(trimmed)
}

/// The engine events the turn loop (`monitor_turn`) does not relay: it emits
/// and journals nothing for them, so they never flush a deferred message
/// completion — the engine reports `SessionUpdated` as it files the final
/// message, and that report must not cost the completion its turn usage.
/// The loop's `match` leaves exactly these to its catch-all arm; an arm
/// added for one of them takes it off this list.
fn ignored_by_turn_loop(event: &EngineEvent) -> bool {
    matches!(
        event,
        EngineEvent::PurgeStarted { .. }
            | EngineEvent::PurgeCompleted { .. }
            | EngineEvent::PurgeFailed { .. }
            | EngineEvent::SubAgentMailbox { .. }
            | EngineEvent::SessionUpdated { .. }
            | EngineEvent::PrefixCacheChange { .. }
            | EngineEvent::ResultVerification { .. }
            | EngineEvent::TranscriptRebuilt { .. }
            | EngineEvent::BackgroundTaskStarted { .. }
            | EngineEvent::BackgroundTaskNotification { .. }
    )
}

/// Bumped to 2 for v0.6.6 — see issue #124. The persisted thread/turn/item
/// records didn't change shape, but the live engine semantics did: cycle
/// boundaries advance the `Session.cycle_count` and produce archived JSONL
/// files at `~/.codesmith/sessions/<id>/cycles/<n>.jsonl`. A v1 reader on a
/// session written by v2 wouldn't know about the cycle archive directory and
/// might misinterpret message counts; bumping is the safe choice.
const CURRENT_RUNTIME_SCHEMA_VERSION: u32 = 2;
const RUNTIME_RESTART_REASON: &str = "Interrupted by process restart";
const APPROVAL_DECISION_TIMEOUT: Duration = Duration::from_secs(300);

const fn default_runtime_schema_version() -> u32 {
    CURRENT_RUNTIME_SCHEMA_VERSION
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeTurnStatus {
    Queued,
    InProgress,
    Completed,
    Failed,
    Interrupted,
    Canceled,
}

/// The unexpected end a completed turn stopped on, when it stopped on one.
/// `max_tokens`: the provider stopped on the output token limit before the
/// response carried a tool call (`StopReason::MaxTokens`), so the turn ends
/// on a message the model never finished. The desktop maps it to the
/// client's `max-tokens` turn end — a notice, not a completed-looking turn.
/// Every ordinary completion carries none.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TurnEndReason {
    MaxTokens,
}

impl TurnEndReason {
    /// The record's reason for an executor stop: `None` for every ordinary
    /// end (`NoToolCalls`, `MaxSteps`) and for the ends `status` and
    /// `error` already name (`Interrupted`, `Error`).
    fn from_extension_reason(reason: codesmith_agent::extension::TurnEndReason) -> Option<Self> {
        match reason {
            codesmith_agent::extension::TurnEndReason::MaxTokens => Some(Self::MaxTokens),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TurnItemKind {
    UserMessage,
    AgentMessage,
    AgentReasoning,
    ToolCall,
    FileChange,
    CommandExecution,
    ContextCompaction,
    Status,
    Error,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TurnItemLifecycleStatus {
    Queued,
    InProgress,
    Completed,
    Failed,
    Interrupted,
    Canceled,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ThreadRecord {
    #[serde(default = "default_runtime_schema_version")]
    pub schema_version: u32,
    pub id: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub model: String,
    /// The secondary model this thread's executing sub-agents run on: the
    /// per-thread selection (`worker_model` on create or `PATCH`), which
    /// wins over the global `[subagents] worker_model`. `None` — the
    /// default, and what an empty-string PATCH restores — follows the
    /// global setting. Additive: records written before it existed carry
    /// none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_model: Option<String>,
    pub workspace: PathBuf,
    pub mode: String,
    pub allow_shell: bool,
    pub trust_mode: bool,
    pub auto_approve: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_turn_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_response_bookmark: Option<String>,
    #[serde(default)]
    pub archived: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    /// User-set title for the thread. When `None`, consumers fall back to a
    /// derived title (typically the latest turn's input summary). Added in
    /// v0.8.10 (#562); old runtime records simply have no `title` and behave
    /// as before. Schema version is not bumped because this field is purely
    /// additive metadata — older readers ignore it without misinterpretation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The language the thread's first user message was written in (a
    /// primary tag: `zh`, `en`, `ja`, …), classified once by
    /// `approval_copy::detect_language` on the first turn. Host-composed copy
    /// the runtime shows for this thread — the approval request — follows it,
    /// the rule the base prompt gives the model's replies. Additive like
    /// `title`: `None` on records written before it existed, filled by the
    /// next turn; a sub-agent child inherits its parent's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    #[serde(default)]
    pub coherence_state: CoherenceState,
    /// Prompts parked while another turn owns the thread — the runtime's
    /// host-side inject queue (engine inbox vocabulary; upstream's
    /// `next-turn` inbox list). FIFO; the head starts as the next turn when
    /// the thread goes idle. Additive: `default` keeps pre-queue records
    /// loadable and older readers ignore the field.
    #[serde(default)]
    pub queue: Vec<QueuedItemRecord>,
    /// `Some("subagent")` for an in-process child's own session record.
    /// `None` is an ordinary user-visible thread. Child records are filtered
    /// from the user-facing thread list and reached through their parent's
    /// subagent catalog.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    /// Immediate parent: the root thread id for a direct child, else the
    /// spawning sub-agent's id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    /// The child's agent type (`general`, `explore`, ...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_type: Option<String>,
    /// Spawn depth (1 = a direct child of the main turn).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spawn_depth: Option<u32>,
    /// `one-shot` (foreground, read-only composer) or `continuable`
    /// (background, accepts `subagents/prompt`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent_mode: Option<String>,
    /// `running` | `completed` | `cancelled` | `failed` | `interrupted`.
    /// Restart recovery flips `running` to `interrupted` and keeps the
    /// transcript (replacement semantics: a child is not resumable).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent_status: Option<String>,
    /// Seq of the child's `subagent.descriptor` event (the projection's
    /// identity proof, upstream's `subagent.seq`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent_descriptor_seq: Option<u64>,
}

impl ThreadRecord {
    /// Whether this record is an in-process child session rather than a
    /// user-visible thread.
    #[must_use]
    pub fn is_subagent(&self) -> bool {
        self.origin.as_deref() == Some("subagent")
    }
}

/// One prompt parked on a thread's queue. The queue is the host-side
/// counterpart of `start_turn`: the caller's attachments are admitted
/// through the same intake at enqueue time (all-or-nothing), and the stored
/// content composes into the engine message when the item's turn starts.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueuedItemRecord {
    #[serde(default = "default_runtime_schema_version")]
    pub schema_version: u32,
    /// `qitem_<8 hex>`, the id queue mutations address.
    pub id: String,
    /// The caller's prompt text (trimmed); empty for an image-only item.
    pub text: String,
    /// The attachment intake's content appendix (durable file references
    /// folded into the engine message at drain). `None` once the item has
    /// no attachments; a text-only edit keeps the attachments as enqueued.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub appendix: Option<String>,
    /// Content-addressed image store paths handed to the engine at drain.
    #[serde(default)]
    pub image_paths: Vec<PathBuf>,
    /// Additive attachment descriptors for clients rendering the queued
    /// row — the same shape a settled user item records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attachments_metadata: Option<Value>,
    /// The client's own correlation id (the prompt's requestId). Rides the
    /// queue so clients can retire their optimistic submission against the
    /// queued row before it ever becomes a turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rpc_id: Option<String>,
    pub input_summary: String,
    pub created_at: DateTime<Utc>,
}

impl QueuedItemRecord {
    /// The engine message this item sends when its turn starts: the
    /// caller's text, the file-reference appendix, or `[image]` —
    /// `start_turn`'s composition for a prompt that never had to wait.
    fn turn_content(&self) -> String {
        let mut content = self.text.clone();
        if let Some(appendix) = self.appendix.as_ref().filter(|a| !a.is_empty()) {
            if !content.is_empty() {
                content.push_str("\n\n");
            }
            content.push_str(appendix);
        }
        if content.is_empty() {
            content = "[image]".to_string();
        }
        content
    }
}

/// The `turn.completed` event payload: the serialized turn with the tool
/// catalog reduced to its length. The turn record (save_turn) keeps the
/// authoritative catalog; embedding the full turn clone in the event
/// duplicated the whole catalog into the append-only stream on every
/// completed turn, against the dedup design documented on
/// `EngineEvent::LlmRequest` (agent-runtime events.rs). The SSE compat
/// layer reads only `turn.usage` from this payload.
fn turn_completed_payload(turn: &mut TurnRecord) -> serde_json::Value {
    // Take the catalog off the record before serializing: serializing it
    // only to remove the key afterwards would spend the catalog's
    // serialization cost on every completed turn. `tool_count` is always
    // present (0 when no catalog was captured), so the payload shape is
    // stable across turns.
    let catalog = turn.tool_catalog.take();
    let tool_count = catalog.as_ref().map_or(0, Vec::len);
    let mut view = match serde_json::to_value(&*turn) {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!("turn.completed payload failed to serialize: {e}");
            serde_json::json!({})
        }
    };
    turn.tool_catalog = catalog;
    if let Some(obj) = view.as_object_mut() {
        obj.insert("tool_count".to_string(), serde_json::json!(tool_count));
    }
    json!({ "turn": view })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnRecord {
    #[serde(default = "default_runtime_schema_version")]
    pub schema_version: u32,
    pub id: String,
    pub thread_id: String,
    pub status: RuntimeTurnStatus,
    pub input_summary: String,
    pub created_at: DateTime<Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The unexpected end a completed turn stopped on ([TurnEndReason]);
    /// `None` on every ordinary completion and on records written before
    /// the field existed. `turn.completed` carries it so the desktop shows
    /// the cut as a notice, not a completed turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_reason: Option<TurnEndReason>,
    #[serde(default)]
    pub item_ids: Vec<String>,
    #[serde(default)]
    pub steer_count: usize,
    /// Request envelope (event-sourcing slice 2): the tool catalog sent
    /// with this turn's model request, and the client's base URL. Any
    /// historical turn's provider envelope is recoverable from the record
    /// (the sole authoritative copy — the `turn.completed` event carries
    /// only the catalog length). `None` on records written before the
    /// field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_catalog: Option<Vec<crate::models::Tool>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    /// The model the turn ran on: the request's resolved model (a
    /// per-turn override or an `auto` route), replaced by the model the
    /// engine reports at completion. Usage is priced and bucketed by it,
    /// not by whatever the thread's model is later. `None` on records
    /// written before the field existed — the thread's model answers for
    /// them — and on turns that name no model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnItemRecord {
    #[serde(default = "default_runtime_schema_version")]
    pub schema_version: u32,
    pub id: String,
    pub turn_id: String,
    pub kind: TurnItemKind,
    pub status: TurnItemLifecycleStatus,
    pub summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Value>,
    #[serde(default)]
    pub artifact_refs: Vec<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeEventRecord {
    #[serde(default = "default_runtime_schema_version")]
    pub schema_version: u32,
    pub seq: u64,
    pub timestamp: DateTime<Utc>,
    pub thread_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub item_id: Option<String>,
    pub event: String,
    pub payload: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeStoreState {
    #[serde(default = "default_runtime_schema_version")]
    schema_version: u32,
    next_seq: u64,
}

impl Default for RuntimeStoreState {
    fn default() -> Self {
        Self {
            schema_version: CURRENT_RUNTIME_SCHEMA_VERSION,
            next_seq: 1,
        }
    }
}

#[derive(Debug, Clone)]
pub struct RuntimeThreadStore {
    threads_dir: PathBuf,
    turns_dir: PathBuf,
    items_dir: PathBuf,
    events_dir: PathBuf,
    state_path: PathBuf,
    state: Arc<StdMutex<RuntimeStoreState>>,
}

impl RuntimeThreadStore {
    pub fn open(root: PathBuf) -> Result<Self> {
        let threads_dir = root.join("threads");
        let turns_dir = root.join("turns");
        let items_dir = root.join("items");
        let events_dir = root.join("events");
        fs::create_dir_all(&threads_dir)
            .with_context(|| format!("Failed to create {}", threads_dir.display()))?;
        fs::create_dir_all(&turns_dir)
            .with_context(|| format!("Failed to create {}", turns_dir.display()))?;
        fs::create_dir_all(&items_dir)
            .with_context(|| format!("Failed to create {}", items_dir.display()))?;
        fs::create_dir_all(&events_dir)
            .with_context(|| format!("Failed to create {}", events_dir.display()))?;

        let state_path = root.join("state.json");
        let state = if state_path.exists() {
            let raw = fs::read_to_string(&state_path)
                .with_context(|| format!("Failed to read {}", state_path.display()))?;
            serde_json::from_str::<RuntimeStoreState>(&raw)
                .with_context(|| format!("Failed to parse {}", state_path.display()))?
        } else {
            let default = RuntimeStoreState::default();
            write_json_atomic(&state_path, &default)?;
            default
        };

        Ok(Self {
            threads_dir,
            turns_dir,
            items_dir,
            events_dir,
            state_path,
            state: Arc::new(StdMutex::new(state)),
        })
    }

    fn record_path(base: &Path, id: &str, extension: &str, label: &str) -> Result<PathBuf> {
        let id = validated_record_id(id, label)?;
        Ok(base.join(format!("{id}.{extension}")))
    }

    fn thread_path(&self, thread_id: &str) -> Result<PathBuf> {
        Self::record_path(&self.threads_dir, thread_id, "json", "thread id")
    }

    fn turn_path(&self, turn_id: &str) -> Result<PathBuf> {
        Self::record_path(&self.turns_dir, turn_id, "json", "turn id")
    }

    fn item_path(&self, item_id: &str) -> Result<PathBuf> {
        Self::record_path(&self.items_dir, item_id, "json", "item id")
    }

    fn events_path(&self, thread_id: &str) -> Result<PathBuf> {
        Self::record_path(&self.events_dir, thread_id, "jsonl", "thread id")
    }

    pub fn save_thread(&self, thread: &ThreadRecord) -> Result<()> {
        write_json_atomic(&self.thread_path(&thread.id)?, thread)
    }

    /// Whether a thread record exists. A corrupt record still counts as
    /// present: an import must not overwrite it (it would fail loud on read
    /// instead), and a newer-schema record must stay untouched.
    pub fn thread_exists(&self, thread_id: &str) -> Result<bool> {
        Ok(self.thread_path(thread_id)?.exists())
    }

    /// The record directories a summary row reads: thread records and turn
    /// records (items and events never change one). Freshness stamps.
    #[must_use]
    pub fn summary_stamp_dirs(&self) -> [PathBuf; 2] {
        [self.threads_dir.clone(), self.turns_dir.clone()]
    }

    pub fn save_turn(&self, turn: &TurnRecord) -> Result<()> {
        validated_record_id(&turn.thread_id, "thread id")?;
        write_json_atomic(&self.turn_path(&turn.id)?, turn)
    }

    pub fn save_item(&self, item: &TurnItemRecord) -> Result<()> {
        validated_record_id(&item.turn_id, "turn id")?;
        write_json_atomic(&self.item_path(&item.id)?, item)
    }

    pub fn load_thread(&self, thread_id: &str) -> Result<ThreadRecord> {
        let path = self.thread_path(thread_id)?;
        let raw = fs::read_to_string(&path)
            .with_context(|| format!("Failed to read thread {}", path.display()))?;
        let record: ThreadRecord = serde_json::from_str(&raw)
            .with_context(|| format!("Failed to parse thread {}", path.display()))?;
        if record.schema_version > CURRENT_RUNTIME_SCHEMA_VERSION {
            bail!(
                "Thread schema v{} is newer than supported v{}",
                record.schema_version,
                CURRENT_RUNTIME_SCHEMA_VERSION
            );
        }
        Ok(record)
    }

    pub fn load_turn(&self, turn_id: &str) -> Result<TurnRecord> {
        let path = self.turn_path(turn_id)?;
        let raw = fs::read_to_string(&path)
            .with_context(|| format!("Failed to read turn {}", path.display()))?;
        let record: TurnRecord = serde_json::from_str(&raw)
            .with_context(|| format!("Failed to parse turn {}", path.display()))?;
        if record.schema_version > CURRENT_RUNTIME_SCHEMA_VERSION {
            bail!(
                "Turn schema v{} is newer than supported v{}",
                record.schema_version,
                CURRENT_RUNTIME_SCHEMA_VERSION
            );
        }
        Ok(record)
    }

    pub fn load_item(&self, item_id: &str) -> Result<TurnItemRecord> {
        let path = self.item_path(item_id)?;
        let raw = fs::read_to_string(&path)
            .with_context(|| format!("Failed to read item {}", path.display()))?;
        let record: TurnItemRecord = serde_json::from_str(&raw)
            .with_context(|| format!("Failed to parse item {}", path.display()))?;
        if record.schema_version > CURRENT_RUNTIME_SCHEMA_VERSION {
            bail!(
                "Item schema v{} is newer than supported v{}",
                record.schema_version,
                CURRENT_RUNTIME_SCHEMA_VERSION
            );
        }
        Ok(record)
    }

    pub fn list_threads(&self) -> Result<Vec<ThreadRecord>> {
        let mut out = Vec::new();
        for entry in fs::read_dir(&self.threads_dir)
            .with_context(|| format!("Failed to read {}", self.threads_dir.display()))?
        {
            let entry = entry?;
            let path = entry.path();
            if path.extension().is_none_or(|ext| ext != "json") {
                continue;
            }
            let raw = fs::read_to_string(&path)
                .with_context(|| format!("Failed to read {}", path.display()))?;
            let thread: ThreadRecord = serde_json::from_str(&raw)
                .with_context(|| format!("Failed to parse {}", path.display()))?;
            if thread.schema_version > CURRENT_RUNTIME_SCHEMA_VERSION {
                bail!(
                    "Thread schema v{} is newer than supported v{}",
                    thread.schema_version,
                    CURRENT_RUNTIME_SCHEMA_VERSION
                );
            }
            out.push(thread);
        }
        out.sort_by_key(|t| std::cmp::Reverse(t.updated_at));
        Ok(out)
    }

    pub fn list_turns_for_thread(&self, thread_id: &str) -> Result<Vec<TurnRecord>> {
        validated_record_id(thread_id, "thread id")?;
        let mut out = Vec::new();
        for entry in fs::read_dir(&self.turns_dir)
            .with_context(|| format!("Failed to read {}", self.turns_dir.display()))?
        {
            let entry = entry?;
            let path = entry.path();
            if path.extension().is_none_or(|ext| ext != "json") {
                continue;
            }
            let raw = fs::read_to_string(&path)
                .with_context(|| format!("Failed to read {}", path.display()))?;
            let turn: TurnRecord = serde_json::from_str(&raw)
                .with_context(|| format!("Failed to parse {}", path.display()))?;
            if turn.schema_version > CURRENT_RUNTIME_SCHEMA_VERSION {
                bail!(
                    "Turn schema v{} is newer than supported v{}",
                    turn.schema_version,
                    CURRENT_RUNTIME_SCHEMA_VERSION
                );
            }
            if turn.thread_id == thread_id {
                out.push(turn);
            }
        }
        out.sort_by_key(|a| a.created_at);
        Ok(out)
    }

    /// Every turn in the store grouped by thread id (each group oldest
    /// first), from a single pass over the turns directory.
    pub fn turns_by_thread(&self) -> Result<HashMap<String, Vec<TurnRecord>>> {
        let mut out: HashMap<String, Vec<TurnRecord>> = HashMap::new();
        for entry in fs::read_dir(&self.turns_dir)
            .with_context(|| format!("Failed to read {}", self.turns_dir.display()))?
        {
            let entry = entry?;
            let path = entry.path();
            if path.extension().is_none_or(|ext| ext != "json") {
                continue;
            }
            let raw = fs::read_to_string(&path)
                .with_context(|| format!("Failed to read {}", path.display()))?;
            let turn: TurnRecord = serde_json::from_str(&raw)
                .with_context(|| format!("Failed to parse {}", path.display()))?;
            if turn.schema_version > CURRENT_RUNTIME_SCHEMA_VERSION {
                bail!(
                    "Turn schema v{} is newer than supported v{}",
                    turn.schema_version,
                    CURRENT_RUNTIME_SCHEMA_VERSION
                );
            }
            out.entry(turn.thread_id.clone()).or_default().push(turn);
        }
        for turns in out.values_mut() {
            turns.sort_by_key(|a| a.created_at);
        }
        Ok(out)
    }

    /// A turn's items, oldest first. One file per item, through the ids
    /// the turn record keeps (`TurnRecord::item_ids`); the shared `items/`
    /// directory is not scanned. A record with no ids is empty or
    /// predates the field, so the directory answers for it — nothing an
    /// older build wrote disappears from a thread view.
    pub fn list_items_for_turn(&self, turn_id: &str) -> Result<Vec<TurnItemRecord>> {
        validated_record_id(turn_id, "turn id")?;
        let turn = self.load_turn(turn_id)?;
        let mut out = Vec::new();
        if turn.item_ids.is_empty() {
            out.extend(self.scan_items_for_turn(turn_id)?);
        } else {
            for item_id in &turn.item_ids {
                let path = self.item_path(item_id)?;
                // A listed item whose file is gone was simply absent
                // from the directory scan; it stays absent, said so.
                if !path.exists() {
                    tracing::warn!(
                        target: "codesmith_runtime_threads",
                        item_id = %item_id,
                        "turn lists an item whose file is missing"
                    );
                    continue;
                }
                out.push(self.load_item(item_id)?);
            }
        }
        out.sort_by(|a, b| {
            let left = a.started_at.unwrap_or_else(Utc::now);
            let right = b.started_at.unwrap_or_else(Utc::now);
            left.cmp(&right)
        });
        Ok(out)
    }

    /// The reading from before `item_ids`: parse every file in `items/`
    /// and keep the ones that name `turn_id`.
    fn scan_items_for_turn(&self, turn_id: &str) -> Result<Vec<TurnItemRecord>> {
        let mut out = Vec::new();
        for entry in fs::read_dir(&self.items_dir)
            .with_context(|| format!("Failed to read {}", self.items_dir.display()))?
        {
            let entry = entry?;
            let path = entry.path();
            if path.extension().is_none_or(|ext| ext != "json") {
                continue;
            }
            let raw = fs::read_to_string(&path)
                .with_context(|| format!("Failed to read {}", path.display()))?;
            let item: TurnItemRecord = serde_json::from_str(&raw)
                .with_context(|| format!("Failed to parse {}", path.display()))?;
            if item.schema_version > CURRENT_RUNTIME_SCHEMA_VERSION {
                bail!(
                    "Item schema v{} is newer than supported v{}",
                    item.schema_version,
                    CURRENT_RUNTIME_SCHEMA_VERSION
                );
            }
            if item.turn_id == turn_id {
                out.push(item);
            }
        }
        out.sort_by(|a, b| {
            let left = a.started_at.unwrap_or_else(Utc::now);
            let right = b.started_at.unwrap_or_else(Utc::now);
            left.cmp(&right)
        });
        Ok(out)
    }

    /// Completed `create_goal`/`update_goal` items of one thread, oldest
    /// first — the goal-journal slice `goal_seed_from_items` consumes. Two
    /// directory scans total (turns, then one pass over items filtered by
    /// the thread's turn ids).
    pub fn goal_items_for_thread(&self, thread_id: &str) -> Result<Vec<TurnItemRecord>> {
        let turn_ids: HashSet<String> = self
            .list_turns_for_thread(thread_id)?
            .into_iter()
            .map(|turn| turn.id)
            .collect();
        if turn_ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        for entry in fs::read_dir(&self.items_dir)
            .with_context(|| format!("Failed to read {}", self.items_dir.display()))?
        {
            let entry = entry?;
            let path = entry.path();
            if path.extension().is_none_or(|ext| ext != "json") {
                continue;
            }
            let raw = fs::read_to_string(&path)
                .with_context(|| format!("Failed to read {}", path.display()))?;
            let item: TurnItemRecord = serde_json::from_str(&raw)
                .with_context(|| format!("Failed to parse {}", path.display()))?;
            if item.schema_version > CURRENT_RUNTIME_SCHEMA_VERSION {
                bail!(
                    "Item schema v{} is newer than supported v{}",
                    item.schema_version,
                    CURRENT_RUNTIME_SCHEMA_VERSION
                );
            }
            if !turn_ids.contains(&item.turn_id)
                || item.status != TurnItemLifecycleStatus::Completed
                || !(item.summary.starts_with("create_goal")
                    || item.summary.starts_with("update_goal"))
            {
                continue;
            }
            out.push(item);
        }
        out.sort_by(|a, b| {
            let left = a.started_at.unwrap_or_else(Utc::now);
            let right = b.started_at.unwrap_or_else(Utc::now);
            left.cmp(&right)
        });
        Ok(out)
    }

    /// Append one event line to the thread's journal. The file work — the
    /// state rewrite, the torn-tail repair, the append and its fsync — runs
    /// on the blocking pool: this is called for every streamed delta, and
    /// inline it spent three fsyncs per token chunk on a runtime worker,
    /// under the store-wide lock every thread's events share.
    pub async fn append_event(
        self: &Arc<Self>,
        thread_id: &str,
        turn_id: Option<&str>,
        item_id: Option<&str>,
        event: impl Into<String> + Send + 'static,
        payload: Value,
    ) -> Result<RuntimeEventRecord> {
        let store = Arc::clone(self);
        let thread_id = thread_id.to_string();
        let turn_id = turn_id.map(ToString::to_string);
        let item_id = item_id.map(ToString::to_string);
        let event = event.into();
        tokio::task::spawn_blocking(move || {
            store.append_event_blocking(
                &thread_id,
                turn_id.as_deref(),
                item_id.as_deref(),
                event,
                payload,
            )
        })
        .await?
    }

    /// `append_event`'s body, synchronous. The state lock is a std mutex
    /// held across the tail repair and the append: concurrent appenders
    /// (turn monitor, HTTP handlers, the workflow recorder) must not
    /// interleave the torn-tail check with another writer's partial line.
    fn append_event_blocking(
        &self,
        thread_id: &str,
        turn_id: Option<&str>,
        item_id: Option<&str>,
        event: String,
        payload: Value,
    ) -> Result<RuntimeEventRecord> {
        validated_record_id(thread_id, "thread id")?;
        if let Some(turn_id) = turn_id {
            validated_record_id(turn_id, "turn id")?;
        }
        if let Some(item_id) = item_id {
            validated_record_id(item_id, "item id")?;
        }
        let path = self.events_path(thread_id)?;

        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let seq = state.next_seq;
        state.next_seq = state.next_seq.saturating_add(1);
        write_json_atomic(&self.state_path, &*state)?;

        let record = RuntimeEventRecord {
            schema_version: CURRENT_RUNTIME_SCHEMA_VERSION,
            seq,
            timestamp: Utc::now(),
            thread_id: thread_id.to_string(),
            turn_id: turn_id.map(ToString::to_string),
            item_id: item_id.map(ToString::to_string),
            event,
            payload,
        };

        if path.exists() {
            // A crash mid-write can leave bytes without the closing newline;
            // appending after it would fuse the fragment into an unreadable
            // middle line. Only never-completed bytes are removed.
            drop_torn_event_tail(&path)?;
        }
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .with_context(|| format!("Failed to open {}", path.display()))?;
        // One write of a newline-terminated buffer: `writeln!` issues two
        // `write_all` calls, leaving a non-newline-terminated window even
        // under the lock's protection against the tail repair above.
        let line = format!("{}\n", serde_json::to_string(&record)?);
        file.write_all(line.as_bytes())
            .with_context(|| format!("Failed to append {}", path.display()))?;
        file.flush()
            .with_context(|| format!("Failed to flush {}", path.display()))?;
        file.sync_all()
            .with_context(|| format!("Failed to fsync {}", path.display()))?;
        drop(state);
        Ok(record)
    }

    pub fn events_since(
        &self,
        thread_id: &str,
        since_seq: Option<u64>,
    ) -> Result<Vec<RuntimeEventRecord>> {
        let path = self.events_path(thread_id)?;
        if !path.exists() {
            return Ok(Vec::new());
        }
        let file =
            File::open(&path).with_context(|| format!("Failed to open {}", path.display()))?;
        let mut reader = BufReader::new(file);
        let mut out = Vec::new();
        let mut line = String::new();
        loop {
            line.clear();
            if reader.read_line(&mut line)? == 0 {
                break;
            }
            if line.trim().is_empty() {
                continue;
            }
            // `read_line` returns bytes without the newline only at EOF: a
            // crash mid-write. Nobody completed that line, so drop it rather
            // than failing the whole replay; completed lines stay strict.
            let complete = line.ends_with('\n');
            let event: RuntimeEventRecord = match serde_json::from_str(line.trim_end()) {
                Ok(event) => event,
                Err(err) if !complete => {
                    tracing::warn!(
                        target: "codesmith_runtime_threads",
                        path = %path.display(),
                        %err,
                        "dropping a torn final event line"
                    );
                    break;
                }
                Err(err) => {
                    return Err(err).with_context(|| {
                        format!("Failed to parse event line in {}", path.display())
                    });
                }
            };
            if let Some(since) = since_seq
                && event.seq <= since
            {
                continue;
            }
            out.push(event);
        }
        Ok(out)
    }

    pub fn current_seq(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .next_seq
            .saturating_sub(1)
    }
}

#[derive(Debug, Clone)]
pub struct RuntimeThreadManagerConfig {
    pub data_dir: PathBuf,
    pub task_data_dir: PathBuf,
    pub max_active_threads: usize,
}

impl RuntimeThreadManagerConfig {
    #[must_use]
    pub fn from_task_data_dir(task_data_dir: PathBuf) -> Self {
        let data_dir = match codesmith_config::codesmith_env("RUNTIME_DIR") {
            Some(override_dir) => PathBuf::from(override_dir),
            None => task_data_dir.join("runtime"),
        };
        Self {
            data_dir,
            task_data_dir,
            max_active_threads: MAX_ACTIVE_THREADS_DEFAULT,
        }
    }
}

/// Visibility filter for `list_threads`. Default is `ActiveOnly`. The runtime
/// API exposes this as the combination of `include_archived` and
/// `archived_only` query params (see `runtime_api.rs`); whalescale#260 / #563.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ThreadListFilter {
    /// Only `archived = false` threads. The original default.
    #[default]
    ActiveOnly,
    /// Active and archived threads, sorted as the store returns them.
    IncludeArchived,
    /// Only `archived = true` threads.
    ArchivedOnly,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateThreadRequest {
    pub model: Option<String>,
    /// The thread's secondary model ([`ThreadRecord::worker_model`]);
    /// blank or absent follows the global setting.
    #[serde(default)]
    pub worker_model: Option<String>,
    pub workspace: Option<PathBuf>,
    pub mode: Option<String>,
    pub allow_shell: Option<bool>,
    pub trust_mode: Option<bool>,
    pub auto_approve: Option<bool>,
    #[serde(default)]
    pub archived: bool,
    #[serde(default)]
    pub system_prompt: Option<String>,
    #[serde(default)]
    pub task_id: Option<String>,
}

/// Mutable fields accepted by `PATCH /v1/threads/{id}`.
///
/// Each field is optional — missing means "no change". Extended in v0.8.10
/// (#562, whalescale#256) so the UI can flip persistent thread state without
/// having to recreate a thread or pass per-turn overrides on every send.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct UpdateThreadRequest {
    pub archived: Option<bool>,
    pub allow_shell: Option<bool>,
    pub trust_mode: Option<bool>,
    pub auto_approve: Option<bool>,
    pub model: Option<String>,
    /// The thread's secondary model: an id selects it, an empty string
    /// clears the per-thread choice back to the global setting.
    #[serde(default)]
    pub worker_model: Option<String>,
    pub mode: Option<String>,
    pub title: Option<String>,
    pub system_prompt: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StartTurnRequest {
    pub prompt: String,
    #[serde(default)]
    pub input_summary: Option<String>,
    pub model: Option<String>,
    pub mode: Option<String>,
    pub allow_shell: Option<bool>,
    pub trust_mode: Option<bool>,
    pub auto_approve: Option<bool>,
    /// Inline-encoded attachments for this message (see [`TurnAttachment`]).
    /// Admitted through the same store the REPL uses before the turn is
    /// claimed; one refused attachment fails the whole request.
    #[serde(default)]
    pub attachments: Vec<TurnAttachment>,
}

/// One attachment riding a turn request: canonical base64 bytes plus the
/// caller's declared metadata. The extension the `name` or `media_type`
/// implies decides how the attachment reaches the model (wire image, inline
/// text, or a durable path reference); declared image bytes are verified
/// against their magic during admission.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnAttachment {
    /// Canonical base64 encoding of the file bytes.
    pub data: String,
    /// Display name (leaf only) — the transcript's label for the file.
    #[serde(default)]
    pub name: Option<String>,
    /// Declared media type (`image/png`, …).
    #[serde(default)]
    pub media_type: Option<String>,
    /// Encoded pixel width/height when the caller knows them; echoed on the
    /// user item's metadata so clients can render the settled message.
    #[serde(default)]
    pub width: Option<u64>,
    #[serde(default)]
    pub height: Option<u64>,
}

/// Decode a request's attachments into the media intake's input shape. Base64
/// failures name the attachment and fail the request — never a silent drop.
fn decode_attachments(
    attachments: &[TurnAttachment],
) -> Result<Vec<crate::media::EncodedAttachment>> {
    use base64::Engine as _;
    attachments
        .iter()
        .map(|attachment| {
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(attachment.data.as_bytes())
                .with_context(|| {
                    format!(
                        "attachment {} is not canonical base64",
                        attachment.name.as_deref().unwrap_or("(unnamed)")
                    )
                })?;
            Ok(crate::media::EncodedAttachment {
                name: attachment.name.clone(),
                media_type: attachment.media_type.clone(),
                width: attachment.width,
                height: attachment.height,
                bytes,
            })
        })
        .collect()
}

/// A prompt's admitted content, ready to become a turn: the composed engine
/// message, the image store paths, and the client-facing attachment
/// descriptors a settled user item records.
struct AdmittedPrompt {
    content: String,
    appendix: Option<String>,
    image_paths: Vec<PathBuf>,
    attachments_metadata: Option<Value>,
}

/// Admit inline-encoded attachments through the same intake the REPL uses:
/// wire images hand the engine store paths, inline text folds into the
/// message, other binaries append a durable path reference the model can
/// read on demand. All-or-nothing — one refused attachment fails the
/// request before any turn is claimed. The session's context-reference
/// records stay REPL-local here; the evidence rides the message text
/// (appendix lines) and the engine's own media-attachment record for
/// images.
async fn admit_prompt(prompt: String, attachments: &[TurnAttachment]) -> Result<AdmittedPrompt> {
    let intake = if attachments.is_empty() {
        None
    } else {
        let encoded = decode_attachments(attachments)?;
        let intake = crate::media::ingest_encoded_attachments(encoded)
            .await
            .map_err(anyhow::Error::msg)?;
        Some(intake)
    };
    let mut content = prompt;
    if let Some(intake) = &intake
        && !intake.content_appendix.is_empty()
    {
        content.push_str("\n\n");
        content.push_str(&intake.content_appendix);
    }
    // An image-only prompt keeps a non-empty text: an empty text block
    // beside the image blocks is a shape no provider round-trips.
    if content.is_empty() {
        content = "[image]".to_string();
    }
    Ok(AdmittedPrompt {
        content,
        appendix: intake
            .as_ref()
            .map(|intake| intake.content_appendix.clone())
            .filter(|appendix| !appendix.is_empty()),
        image_paths: intake
            .as_ref()
            .map(|intake| intake.image_paths.clone())
            .unwrap_or_default(),
        attachments_metadata: intake
            .as_ref()
            .map(|intake| json!({ "attachments": intake.records })),
    })
}

/// Everything a launched turn needs, already content-composed.
/// `start_turn` builds this from a request; the queue drain builds it from
/// a parked item (overrides `None`: a queued turn starts with the thread's
/// defaults).
struct TurnLaunch {
    content: String,
    image_paths: Vec<PathBuf>,
    attachments_metadata: Option<Value>,
    /// The client correlation id recorded on the turn's user item.
    rpc_id: Option<String>,
    input_summary: Option<String>,
    model: Option<String>,
    mode: Option<String>,
    allow_shell: Option<bool>,
    trust_mode: Option<bool>,
    auto_approve: Option<bool>,
}

impl QueuedItemRecord {
    /// The `TurnLaunch` this item's turn starts with.
    fn turn_launch(&self) -> TurnLaunch {
        TurnLaunch {
            content: self.turn_content(),
            image_paths: self.image_paths.clone(),
            attachments_metadata: self.attachments_metadata.clone(),
            rpc_id: self.rpc_id.clone(),
            input_summary: Some(self.input_summary.clone()),
            model: None,
            mode: None,
            allow_shell: None,
            trust_mode: None,
            auto_approve: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SteerTurnRequest {
    pub prompt: String,
    /// Inline-encoded attachments for this steer (see [`TurnAttachment`]):
    /// admitted through the same intake a turn's opening message uses, so
    /// a steer reaches the model in the same shape. A prompt may be empty
    /// when attachments are present.
    #[serde(default)]
    pub attachments: Vec<TurnAttachment>,
    /// Opaque client correlation id, recorded on the steer's user item.
    #[serde(default)]
    pub rpc_id: Option<String>,
}

/// A user item's additive, client-facing metadata: the attachment
/// descriptors plus the client's correlation id, so a client matches the
/// settled message to its own submission by identity — never by arrival
/// order, which a queue reorders (steer) and thins (remove). Not
/// model-visible.
fn user_item_metadata(attachments: Option<Value>, rpc_id: Option<&str>) -> Option<Value> {
    let mut metadata = attachments.unwrap_or_else(|| json!({}));
    if let (Some(rpc_id), Some(object)) = (rpc_id, metadata.as_object_mut()) {
        object.insert("rpc_id".to_string(), json!(rpc_id));
    }
    metadata
        .as_object()
        .is_some_and(|object| !object.is_empty())
        .then_some(metadata)
}

/// One prompt for the thread queue: the same shape `StartTurnRequest` takes
/// minus the per-turn overrides (queued items are content-only; their turn
/// starts with the thread's defaults — upstream inbox parity).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnqueueRequest {
    pub prompt: String,
    #[serde(default)]
    pub input_summary: Option<String>,
    #[serde(default)]
    pub attachments: Vec<TurnAttachment>,
    /// Opaque client correlation id, stored on the queued item.
    #[serde(default)]
    pub rpc_id: Option<String>,
}

/// `POST /threads/{id}/queue`'s answer: parked, or started right away when
/// the thread was idle — one endpoint for "send", no check-then-post race
/// for the caller.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "snake_case", tag = "status")]
pub enum EnqueueResponse {
    Queued { item: QueuedItemRecord },
    Started { turn: TurnRecord },
}

/// Text-only replacement for one queued item (upstream parity: an edit
/// drops attachments; whitespace-only text is refused).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EditQueuedRequest {
    pub prompt: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct CompactThreadRequest {
    #[serde(default)]
    pub reason: Option<String>,
}

/// One child session in its parent's catalog. `SubagentSummary` is the
/// runtime's own richer view (the bridge projects the vendored client's
/// narrower `subagentCatalog` shape from it).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubagentSummary {
    pub id: String,
    pub parent_id: String,
    pub name: String,
    pub agent_type: String,
    pub depth: u32,
    /// `one-shot` | `continuable`
    pub mode: String,
    /// `running` | `completed` | `cancelled` | `failed` | `interrupted`
    pub status: String,
    pub model: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active: Option<SubagentActivity>,
    /// Whether the latest closed turn completed normally.
    pub last_turn_completed: bool,
}

/// The currently open child turn's same-cut bounds.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubagentActivity {
    pub since: DateTime<Utc>,
    pub through: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ThreadDetail {
    pub thread: ThreadRecord,
    pub turns: Vec<TurnRecord>,
    pub items: Vec<TurnItemRecord>,
    /// The thread's pending queue (same items as `thread.queue`; carried at
    /// the top level so clients read one shape, like `turns` and `items`).
    pub queue: Vec<QueuedItemRecord>,
    pub latest_seq: u64,
    /// The saved session's per-turn usage ledger (`SessionMetadata::turn_usages`),
    /// carried whole so a client sums whole-log token and cache totals — turns
    /// projected from the transcript carry no `usage` of their own. Empty for a
    /// runtime-only thread (no session file) and for sessions written before the
    /// ledger existed; such details answer only the per-turn `usage` sum.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub turn_usages: Vec<Usage>,
}

/// Aggregation key for `aggregate_usage`. Whalescale#261 / #564.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsageGroupBy {
    Day,
    Model,
    Provider,
    Thread,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct UsageTotals {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_tokens: u64,
    pub reasoning_tokens: u64,
    pub cost_usd: f64,
    pub turns: u64,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct UsageBucket {
    pub key: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_tokens: u64,
    pub reasoning_tokens: u64,
    pub cost_usd: f64,
    pub turns: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct UsageAggregation {
    pub since: Option<DateTime<Utc>>,
    pub until: Option<DateTime<Utc>>,
    pub group_by: String,
    pub totals: UsageTotals,
    pub buckets: Vec<UsageBucket>,
}

/// Best-effort provider classification from a model name. Used as a grouping
/// key for `/v1/usage?group_by=provider`. Cost-tracking already runs the
/// model→pricing→cost path; this only labels the bucket.
fn provider_label_for_model(model: &str) -> &'static str {
    if model.starts_with("deepseek-ai/") {
        "nvidia-nim"
    } else if model.starts_with("deepseek-") {
        "deepseek"
    } else if model.starts_with("openai/") || model.starts_with("anthropic/") {
        "openrouter"
    } else {
        "unknown"
    }
}

#[derive(Debug, Clone)]
struct ActiveTurnState {
    turn_id: String,
    interrupt_requested: bool,
    auto_approve: bool,
    trust_mode: bool,
}

#[derive(Clone)]
struct ActiveThreadState {
    engine: EngineHandle,
    /// The runtime turn that owns the engine's next (or running) turn: a
    /// client `start_turn` / `compact_thread` claims it before sending its
    /// op, and the thread's single event reader (`run_idle_monitor`)
    /// attributes the engine's events to it. An idle-wake synthesized turn
    /// takes the slot for its own duration and hands any pending client
    /// claim back afterwards (the client's op queues behind it).
    active_turn: Option<ActiveTurnState>,
    /// The thread's prompt queue. Authoritative while the engine is loaded
    /// (seeded from the thread record at load, overwritten back onto it on
    /// every mutation — both homes change under one `active` lock, so they
    /// cannot disagree); the record is what survives eviction and restart.
    queue: Vec<QueuedItemRecord>,
    /// The live goal state shared with this thread's engine: the model's
    /// `create_goal`/`update_goal` tools mutate it, and the HTTP goal route
    /// reads/pauses/resumes/clears it for the desktop GoalBar. Seeded from
    /// the thread journal at engine load (the latest durable goal tool
    /// result), so an engine reload keeps an active/completed goal; the
    /// pause/blocked/clear controls themselves are process-local.
    goal_state: SharedGoalState,
    /// A `worker_model` PATCH landed while a turn owned the engine: the
    /// engine retires when that turn ends, so the next one rebuilds with
    /// the new model (see `retire_engine_for_worker_model`).
    retire_at_turn_end: bool,
}

/// One in-flight runtime turn's row in `codesmith dashboard`, with the
/// records it is rendered from. Opened by `monitor_turn` when the turn's
/// first event is read and closed with the turn: an idle desktop thread —
/// the REPL's `●` — has no row.
struct TurnRow {
    live: crate::dashboard::registry::LiveSession,
    turn: TurnRecord,
    thread: ThreadRecord,
}

#[derive(Default)]
struct ActiveThreads {
    engines: HashMap<String, ActiveThreadState>,
    lru: VecDeque<String>,
}

pub type SharedRuntimeThreadManager = Arc<RuntimeThreadManager>;

/// Manages active engine threads, lifecycle, and event persistence.
///
/// # Lock ordering invariant
///
/// Two `Mutex`es exist across this module:
/// - `RuntimeThreadStore::state` — protects the monotonic event sequence counter.
/// - `RuntimeThreadManager::active` — protects the set of loaded engine handles.
///
/// **No code path holds both locks simultaneously.** The `state` lock is only
/// acquired inside `RuntimeThreadStore::append_event_blocking` (held across
/// its tail repair, append and fsync by design) and `current_seq`. All
/// `emit_event` calls (which call `append_event`) happen *after* `active` has
/// been released. If you add new code that touches both, always acquire
/// `state` before `active` to preserve a consistent ordering.
///
/// # Known limitation
///
/// Only the event journal runs off the runtime thread: `append_event`
/// moves its file work to the blocking pool, because it is written for
/// every streamed delta — except `turn.completed`, appended in the
/// same step as the terminal turn record so the two are never seen
/// apart. The per-item and per-request store reads and writes
/// (`save_item`, `load_turn`, `save_thread`, the directory listings)
/// are still called inline from async functions and block a runtime
/// worker for their fsyncs.
#[derive(Clone)]
pub struct RuntimeThreadManager {
    config: Config,
    workspace: PathBuf,
    /// Shared so the workflow-run recorder's consumer task can append
    /// `workflow.*` events without borrowing the manager.
    store: Arc<RuntimeThreadStore>,
    active: Arc<Mutex<ActiveThreads>>,
    event_tx: broadcast::Sender<RuntimeEventRecord>,
    manager_cfg: RuntimeThreadManagerConfig,
    /// The saved-session store, when the host has one: the conversation
    /// record the runtime writes back at every turn end and reads for engine
    /// seeding. `None` in tests and hosts with no session store.
    sessions: Option<Arc<FileSessionStore>>,
    /// Serializes this process's session-file writers. The metadata mirror
    /// and the turn-end transcript write-back each do load → modify → save
    /// of the whole file; run concurrently (an archive PATCH right behind
    /// `interrupt_turn`), the mirror's save put back the pre-turn messages
    /// and the completed turn vanished from the conversation record. The
    /// lock is held across the blocking work, so the two writers compose.
    session_write_lock: Arc<tokio::sync::Mutex<()>>,
    cancel_token: CancellationToken,
    task_manager: Arc<StdMutex<Option<crate::task_manager::SharedTaskManager>>>,
    automations: Arc<StdMutex<Option<crate::automation_manager::SharedAutomationManager>>>,
    pending_approvals: Arc<StdMutex<HashMap<String, PendingApproval>>>,
    /// Per thread, the grouping keys its "always allow" answers covered —
    /// command families, hosts, patch paths or whole tools, as the engine
    /// keyed the call. The REPL's `[a]` scope: this process, nothing
    /// persisted. Checked before an approval card is raised; a thread's
    /// grants outlive its engine's eviction from the LRU.
    always_allowed: Arc<StdMutex<HashMap<String, HashSet<String>>>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RuntimeApprovalDecision {
    ApproveTool,
    DenyTool,
    RetryWithFullAccess,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExternalApprovalDecision {
    Allow { remember: bool },
    Deny { remember: bool },
}

/// One approval the runtime is waiting on for a client decision.
struct PendingApproval {
    /// The runtime turn it belongs to. `interrupt_turn` cancels by turn:
    /// the engine's approval ids give it nothing to match on.
    turn_id: String,
    tx: oneshot::Sender<ExternalApprovalDecision>,
}

impl RuntimeThreadManager {
    pub fn open(
        config: Config,
        workspace: PathBuf,
        manager_cfg: RuntimeThreadManagerConfig,
    ) -> Result<Self> {
        let store = Arc::new(RuntimeThreadStore::open(manager_cfg.data_dir.clone())?);
        let (event_tx, _event_rx) = broadcast::channel(EVENT_CHANNEL_CAPACITY);
        let manager = Self {
            config,
            workspace,
            store,
            active: Arc::new(Mutex::new(ActiveThreads::default())),
            event_tx,
            manager_cfg,
            sessions: None,
            session_write_lock: Arc::new(tokio::sync::Mutex::new(())),
            cancel_token: CancellationToken::new(),
            task_manager: Arc::new(StdMutex::new(None)),
            automations: Arc::new(StdMutex::new(None)),
            pending_approvals: Arc::new(StdMutex::new(HashMap::new())),
            always_allowed: Arc::new(StdMutex::new(HashMap::new())),
        };
        manager.recover_interrupted_state()?;
        Ok(manager)
    }

    /// Attach the saved-session store: turns write back to it and engine
    /// seeding prefers its transcript. Without one the manager keeps only its
    /// own runtime record (tests, hosts with no CLI session store).
    #[must_use]
    pub fn with_session_store(mut self, store: Arc<FileSessionStore>) -> Self {
        self.sessions = Some(store);
        self
    }

    /// Attach the durable task manager so model-visible task tools work inside
    /// runtime thread turns as well as interactive REPL turns.
    pub fn attach_task_manager(&self, task_manager: crate::task_manager::SharedTaskManager) {
        if let Ok(mut slot) = self.task_manager.lock() {
            *slot = Some(task_manager);
        }
    }

    /// The `WorkflowRunRecorder` seam's provider side: one ordered consumer
    /// task appending the run's lifecycle as `workflow.*` thread events (the
    /// payload field names are the desktop client's wire vocabulary, so the
    /// bridge's mapper is a passthrough). A full channel drops further
    /// records for that run — advisory UI state, never worth failing the
    /// run; the consumer ends with the engine that owns its sender.
    fn workflow_run_recorder(
        store: Arc<RuntimeThreadStore>,
        thread_id: String,
    ) -> Arc<dyn codesmith_agent_runtime::workflow::WorkflowRunRecorder> {
        struct ThreadWorkflowRecorder {
            tx: tokio::sync::mpsc::Sender<codesmith_agent_runtime::workflow::WorkflowRunEvent>,
        }
        impl codesmith_agent_runtime::workflow::WorkflowRunRecorder for ThreadWorkflowRecorder {
            fn record(&self, event: codesmith_agent_runtime::workflow::WorkflowRunEvent) {
                let _ = self.tx.try_send(event);
            }
        }
        let (tx, mut rx) =
            tokio::sync::mpsc::channel::<codesmith_agent_runtime::workflow::WorkflowRunEvent>(256);
        tokio::spawn(async move {
            use codesmith_agent_runtime::workflow::WorkflowRunEvent;
            while let Some(event) = rx.recv().await {
                let (name, payload) = match event {
                    WorkflowRunEvent::RunStart { run_id, name } => (
                        "workflow.run_started",
                        serde_json::json!({ "runId": run_id, "name": name }),
                    ),
                    WorkflowRunEvent::AgentStart {
                        run_id,
                        seq,
                        label,
                        phase,
                        child_id,
                    } => {
                        // `phase` is optional on the wire — omit it when the
                        // run has none (a JSON null would fail the client's
                        // strict codec).
                        let mut payload = serde_json::json!({
                            "runId": run_id, "seq": seq, "label": label, "childId": child_id,
                        });
                        if let Some(phase) = phase {
                            payload["phase"] = serde_json::json!(phase);
                        }
                        ("workflow.agent_started", payload)
                    }
                    WorkflowRunEvent::AgentEnd {
                        run_id,
                        seq,
                        outcome,
                    } => (
                        "workflow.agent_ended",
                        serde_json::json!({ "runId": run_id, "seq": seq, "outcome": outcome }),
                    ),
                    WorkflowRunEvent::RunEnd {
                        run_id,
                        stop_reason,
                    } => (
                        "workflow.run_ended",
                        serde_json::json!({ "runId": run_id, "stopReason": stop_reason }),
                    ),
                };
                if let Err(err) = store
                    .append_event(&thread_id, None, None, name, payload)
                    .await
                {
                    tracing::warn!(target: "codesmith_runtime_threads", "workflow event append failed: {err:#}");
                }
            }
        });
        Arc::new(ThreadWorkflowRecorder { tx })
    }

    /// Attach the automation manager for model-visible scheduling tools.
    pub fn attach_automation_manager(
        &self,
        automations: crate::automation_manager::SharedAutomationManager,
    ) {
        if let Ok(mut slot) = self.automations.lock() {
            *slot = Some(automations);
        }
    }

    #[allow(dead_code)] // Public API for external callers (runtime API, task manager)
    pub fn shutdown(&self) {
        self.cancel_token.cancel();
        if let Ok(mut map) = self.pending_approvals.lock() {
            map.clear();
        }
    }

    #[allow(dead_code)] // Public API for external callers
    pub fn is_shutdown(&self) -> bool {
        self.cancel_token.is_cancelled()
    }

    fn register_pending_approval(
        &self,
        approval_id: &str,
        turn_id: &str,
    ) -> oneshot::Receiver<ExternalApprovalDecision> {
        let (tx, rx) = oneshot::channel();
        if let Ok(mut map) = self.pending_approvals.lock() {
            map.insert(
                approval_id.to_string(),
                PendingApproval {
                    turn_id: turn_id.to_string(),
                    tx,
                },
            );
        }
        rx
    }

    fn cancel_pending_approval(&self, approval_id: &str) {
        if let Ok(mut map) = self.pending_approvals.lock() {
            map.remove(approval_id);
        }
    }

    /// Drop every approval waiting on `turn_id`. Dropping the sender ends
    /// the reader's wait at once: it takes its no-decision branch and reads
    /// on to the `TurnComplete` the interrupted turn already pushed.
    fn cancel_pending_approvals_for_turn(&self, turn_id: &str) {
        if let Ok(mut map) = self.pending_approvals.lock() {
            map.retain(|_, pending| pending.turn_id != turn_id);
        }
    }

    pub fn deliver_external_approval(
        &self,
        approval_id: &str,
        decision: ExternalApprovalDecision,
    ) -> bool {
        let sender = match self.pending_approvals.lock() {
            Ok(mut map) => map.remove(approval_id).map(|pending| pending.tx),
            Err(_) => return false,
        };
        match sender {
            Some(tx) => tx.send(decision).is_ok(),
            None => false,
        }
    }

    pub async fn submit_user_input(
        &self,
        thread_id: &str,
        input_id: &str,
        response: crate::tools::user_input::UserInputResponse,
    ) -> Result<bool> {
        let active = self.active.lock().await;
        let Some(state) = active.engines.get(thread_id) else {
            bail!("thread '{thread_id}' not found");
        };
        state.engine.submit_user_input(input_id, response).await?;
        Ok(true)
    }

    #[allow(dead_code)]
    pub async fn cancel_user_input(&self, thread_id: &str, input_id: &str) -> Result<bool> {
        let active = self.active.lock().await;
        let Some(state) = active.engines.get(thread_id) else {
            bail!("thread '{thread_id}' not found");
        };
        state.engine.cancel_user_input(input_id).await?;
        Ok(true)
    }

    #[allow(dead_code)]
    pub fn pending_approvals_count(&self) -> usize {
        self.pending_approvals
            .lock()
            .map(|map| map.len())
            .unwrap_or(0)
    }

    #[cfg(test)]
    pub(crate) fn register_pending_approval_for_test(
        &self,
        approval_id: &str,
    ) -> oneshot::Receiver<ExternalApprovalDecision> {
        self.register_pending_approval(approval_id, "")
    }

    /// The thread's language for copy the runtime composes: the tag its first
    /// user message was classified as, English for a record that predates the
    /// field (or no longer loads — an approval must not fail over copy).
    fn thread_language(&self, thread_id: &str) -> String {
        self.store
            .load_thread(thread_id)
            .ok()
            .and_then(|thread| thread.language)
            .unwrap_or_else(|| "en".to_string())
    }

    /// Record an "always allow" answer: the call's grouping key, for the rest
    /// of this process — the REPL's `[a]` scope (command family, host, patch
    /// paths or the whole tool, as the engine keyed the call). The plan gate
    /// is excluded, as in the REPL's legend: a grant that outlived the plan it
    /// answered would silence every revision of it.
    fn remember_always_allowed(&self, thread_id: &str, tool_name: &str, grouping_key: &str) {
        if tool_name == "exit_plan_mode" {
            return;
        }
        if let Ok(mut grants) = self.always_allowed.lock() {
            let granted = grants.entry(thread_id.to_string()).or_default();
            crate::interactive::render::record_always_approved(granted, grouping_key);
        }
    }

    /// Whether an earlier "always allow" in this process covers a call keyed
    /// by `grouping_key` (every part of a compound key, as in the REPL).
    fn always_allowed_for(&self, thread_id: &str, grouping_key: &str) -> bool {
        self.always_allowed.lock().is_ok_and(|grants| {
            grants.get(thread_id).is_some_and(|granted| {
                crate::interactive::render::approval_session_granted(granted, grouping_key)
            })
        })
    }

    /// Persist an external path the user answered `remember` to a
    /// `PathAccessRequired` prompt: the workspace trust list `/trust add`
    /// writes. Off the runtime thread — the write takes the settings file
    /// lock and rewrites `workspace-trust.json`. A failure is logged; the
    /// in-process grant from the answer still covers this turn.
    async fn remember_external_path(&self, thread_id: &str, path: &Path) {
        let store = Arc::clone(&self.store);
        let thread_id = thread_id.to_string();
        let grant = path.to_path_buf();
        let path_text = path.display().to_string();
        let stored = tokio::task::spawn_blocking(move || {
            let workspace = store.load_thread(&thread_id)?.workspace;
            crate::workspace_trust::add(&workspace, &grant)
        })
        .await;
        match stored {
            Ok(Ok(stored)) => {
                tracing::info!(
                    target: "codesmith_runtime_threads",
                    "trusted external path for this workspace: {}",
                    stored.display()
                );
            }
            Ok(Err(err)) => {
                tracing::warn!(
                    target: "codesmith_runtime_threads",
                    "failed to persist external path trust for {path_text}: {err:#}"
                );
            }
            Err(err) => {
                tracing::warn!(
                    target: "codesmith_runtime_threads",
                    "failed to persist external path trust for {path_text}: {err}"
                );
            }
        }
    }

    /// Park an approval request on the external decision channel until a
    /// client answers `POST /v1/approvals/{id}`, the wait is interrupted, or
    /// the decision times out. Emits `approval.decided` / `approval.timeout`;
    /// returns `None` when the wait ended without a client decision (channel
    /// dropped or timeout) — the caller denies the call.
    async fn await_external_approval(
        &self,
        thread_id: &str,
        turn_id: &str,
        id: &str,
    ) -> Option<ExternalApprovalDecision> {
        let rx = self.register_pending_approval(id, turn_id);
        match tokio::time::timeout(APPROVAL_DECISION_TIMEOUT, rx).await {
            Ok(Ok(decision)) => {
                let (label, remember) = match &decision {
                    ExternalApprovalDecision::Allow { remember } => ("allow", *remember),
                    ExternalApprovalDecision::Deny { remember } => ("deny", *remember),
                };
                self.emit_event(
                    thread_id,
                    Some(turn_id),
                    None,
                    "approval.decided",
                    json!({
                        "approval_id": id,
                        "decision": label,
                        "remember": remember,
                    }),
                )
                .await
                .ok();
                Some(decision)
            }
            Ok(Err(_recv_err)) => {
                self.cancel_pending_approval(id);
                None
            }
            Err(_timeout) => {
                self.cancel_pending_approval(id);
                self.emit_event(
                    thread_id,
                    Some(turn_id),
                    None,
                    "approval.timeout",
                    json!({
                        "approval_id": id,
                        "timeout_secs": APPROVAL_DECISION_TIMEOUT.as_secs(),
                    }),
                )
                .await
                .ok();
                None
            }
        }
    }

    #[must_use]
    pub fn subscribe_events(&self) -> broadcast::Receiver<RuntimeEventRecord> {
        self.event_tx.subscribe()
    }

    /// The runtime's file store — its record directories feed the summary
    /// list's freshness stamps (`runtime_api::summary_file_stamps`).
    #[must_use]
    pub fn store(&self) -> &RuntimeThreadStore {
        &self.store
    }

    async fn emit_event(
        &self,
        thread_id: &str,
        turn_id: Option<&str>,
        item_id: Option<&str>,
        event: impl Into<String> + Send + 'static,
        payload: Value,
    ) -> Result<RuntimeEventRecord> {
        let record = self
            .store
            .append_event(thread_id, turn_id, item_id, event, payload)
            .await?;
        self.broadcast_event(&record);
        Ok(record)
    }

    /// `emit_event` that stays on the caller's thread, for the one event
    /// that must land in the same step as the record it announces:
    /// `turn.completed` follows the terminal turn save, and a reader that
    /// sees the terminal record must also see the event. One journal append
    /// per turn stays inline, like the record writes around it.
    fn emit_event_inline(
        &self,
        thread_id: &str,
        turn_id: Option<&str>,
        event: &str,
        payload: Value,
    ) -> Result<RuntimeEventRecord> {
        let record = self.store.append_event_blocking(
            thread_id,
            turn_id,
            None,
            event.to_string(),
            payload,
        )?;
        self.broadcast_event(&record);
        Ok(record)
    }

    fn broadcast_event(&self, record: &RuntimeEventRecord) {
        if let Err(e) = self.event_tx.send(record.clone()) {
            tracing::debug!(
                "Runtime event broadcast failed (no receivers or channel full): {}",
                e
            );
        }
    }

    pub async fn create_thread(&self, req: CreateThreadRequest) -> Result<ThreadRecord> {
        let now = Utc::now();
        let model = req
            .model
            .filter(|m| !m.trim().is_empty())
            .unwrap_or_else(|| self.config.default_model());
        let worker_model = clean_model_id(req.worker_model.as_deref());
        let workspace = req.workspace.unwrap_or_else(|| self.workspace.clone());
        let mode = req
            .mode
            .filter(|m| !m.trim().is_empty())
            .unwrap_or_else(|| "agent".to_string());
        // The mode decides the shell (`AppMode::shell_allowed`). A request
        // that states `allow_shell` itself is a client's own restriction (an
        // unattended automation, a durable task) or grant, and is kept as
        // the thread's value.
        let allow_shell = req
            .allow_shell
            .unwrap_or_else(|| parse_mode(&mode).shell_allowed());
        let trust_mode = req.trust_mode.unwrap_or(false);
        let auto_approve = req.auto_approve.unwrap_or(false);

        let thread = ThreadRecord {
            schema_version: CURRENT_RUNTIME_SCHEMA_VERSION,
            id: format!("thr_{}", &Uuid::new_v4().to_string()[..8]),
            created_at: now,
            updated_at: now,
            model,
            workspace,
            mode,
            allow_shell,
            trust_mode,
            auto_approve,
            latest_turn_id: None,
            latest_response_bookmark: None,
            archived: req.archived,
            system_prompt: req.system_prompt,
            task_id: req.task_id,
            title: None,
            language: None,
            coherence_state: CoherenceState::default(),
            queue: Vec::new(),
            origin: None,
            parent_id: None,
            agent_type: None,
            spawn_depth: None,
            subagent_mode: None,
            subagent_status: None,
            subagent_descriptor_seq: None,
            worker_model,
        };
        self.store.save_thread(&thread)?;
        self.emit_event(
            &thread.id,
            None,
            None,
            "thread.started",
            json!({ "thread": thread }),
        )
        .await?;
        Ok(thread)
    }

    /// Whether a thread record exists (used by the saved-session importer to
    /// skip sessions already surfaced as threads).
    pub fn has_thread(&self, thread_id: &str) -> Result<bool> {
        self.store.thread_exists(thread_id)
    }

    /// Whether a turn is currently claimed on the thread (the summary
    /// handler's `running` flag for session-backed rows).
    pub async fn has_active_turn(&self, thread_id: &str) -> bool {
        self.active
            .lock()
            .await
            .engines
            .get(thread_id)
            .is_some_and(|state| state.active_turn.is_some())
    }

    pub async fn list_threads(
        &self,
        filter: ThreadListFilter,
        limit: Option<usize>,
    ) -> Result<Vec<ThreadRecord>> {
        let mut threads = self.store.list_threads()?;
        // Child sessions are reached through their parent's catalog, never
        // the top-level session list.
        threads.retain(|thread| !thread.is_subagent());
        match filter {
            ThreadListFilter::ActiveOnly => threads.retain(|t| !t.archived),
            ThreadListFilter::ArchivedOnly => threads.retain(|t| t.archived),
            ThreadListFilter::IncludeArchived => {}
        }
        if let Some(limit) = limit {
            threads.truncate(limit);
        }
        Ok(threads)
    }

    /// Aggregate token + cost usage across all threads/turns inside the time
    /// range `[since, until]`. Each turn's cost is computed via
    /// `pricing::calculate_turn_cost_from_usage` using the model the turn
    /// ran on (`TurnRecord::model`: a per-turn override or an `auto` route;
    /// the thread's model for records without one). Whalescale#261 / #564.
    ///
    /// Buckets are sorted by ascending key for deterministic output. Empty
    /// ranges produce empty `buckets` (never an error).
    pub async fn aggregate_usage(
        &self,
        since: Option<DateTime<Utc>>,
        until: Option<DateTime<Utc>>,
        group_by: UsageGroupBy,
    ) -> Result<UsageAggregation> {
        use std::collections::BTreeMap;

        let mut buckets: BTreeMap<String, UsageBucket> = BTreeMap::new();
        let mut totals: UsageTotals = Default::default();

        // One pass over the turns directory, not one full scan per thread
        // (same shape as the subagent listing above).
        let mut turns_by_thread = self.store.turns_by_thread()?;
        for thread in self.store.list_threads()? {
            let turns = turns_by_thread.remove(&thread.id).unwrap_or_default();
            for turn in turns {
                if let Some(s) = since
                    && turn.created_at < s
                {
                    continue;
                }
                if let Some(u) = until
                    && turn.created_at > u
                {
                    continue;
                }
                let Some(usage) = turn.usage.as_ref() else {
                    continue;
                };
                let cached = usage.prompt_cache_hit_tokens.unwrap_or(0) as u64;
                let reasoning = usage.reasoning_tokens.unwrap_or(0) as u64;
                let input = usage.input_tokens as u64;
                let output = usage.output_tokens as u64;
                let model = turn.model.as_deref().unwrap_or(thread.model.as_str());
                let cost =
                    codesmith_agent_runtime::pricing::calculate_turn_cost_from_usage(model, usage)
                        .unwrap_or(0.0);

                totals.input_tokens += input;
                totals.output_tokens += output;
                totals.cached_tokens += cached;
                totals.reasoning_tokens += reasoning;
                totals.cost_usd += cost;
                totals.turns += 1;

                let key = match group_by {
                    UsageGroupBy::Day => turn.created_at.format("%Y-%m-%d").to_string(),
                    UsageGroupBy::Model => model.to_string(),
                    UsageGroupBy::Provider => provider_label_for_model(model).to_string(),
                    UsageGroupBy::Thread => thread.id.clone(),
                };
                let bucket = buckets.entry(key.clone()).or_insert_with(|| UsageBucket {
                    key,
                    ..UsageBucket::default()
                });
                bucket.input_tokens += input;
                bucket.output_tokens += output;
                bucket.cached_tokens += cached;
                bucket.reasoning_tokens += reasoning;
                bucket.cost_usd += cost;
                bucket.turns += 1;
            }
        }

        let group_by_str = match group_by {
            UsageGroupBy::Day => "day",
            UsageGroupBy::Model => "model",
            UsageGroupBy::Provider => "provider",
            UsageGroupBy::Thread => "thread",
        }
        .to_string();

        Ok(UsageAggregation {
            since,
            until,
            group_by: group_by_str,
            totals,
            buckets: buckets.into_values().collect(),
        })
    }

    pub async fn get_thread(&self, id: &str) -> Result<ThreadRecord> {
        self.store
            .load_thread(id)
            .with_context(|| format!("Thread not found: {id}"))
    }

    pub async fn update_thread(&self, id: &str, req: UpdateThreadRequest) -> Result<ThreadRecord> {
        if req.archived.is_none()
            && req.allow_shell.is_none()
            && req.trust_mode.is_none()
            && req.auto_approve.is_none()
            && req.model.is_none()
            && req.worker_model.is_none()
            && req.mode.is_none()
            && req.title.is_none()
            && req.system_prompt.is_none()
        {
            bail!("At least one thread field is required");
        }

        // An empty `model` or `worker_model` is not refused: it restores the
        // runtime's global default for that field (see the record update).
        if let Some(mode) = req.mode.as_deref() {
            // A spelling the runtime cannot map is refused, not stored: a
            // `{"mode":"bogus"}` PATCH used to persist and answer 200 (IT
            // round 1, BUG-SERVE-03).
            if mode.trim().is_empty() {
                bail!("mode must not be empty");
            }
            if AppMode::from_setting(mode).is_none() {
                bail!("unknown mode {mode:?} (agent | yolo | plan | coordinator)");
            }
        }

        // Applied to the record as it is on disk now, never to a copy read
        // earlier: only the patched fields may change.
        let (thread, changes) = self
            .update_thread_record(id, |thread| {
                let mut changes = serde_json::Map::new();

                if let Some(archived) = req.archived
                    && thread.archived != archived
                {
                    thread.archived = archived;
                    changes.insert("archived".to_string(), json!(archived));
                }
                if let Some(allow_shell) = req.allow_shell
                    && thread.allow_shell != allow_shell
                {
                    thread.allow_shell = allow_shell;
                    changes.insert("allow_shell".to_string(), json!(allow_shell));
                }
                if let Some(trust_mode) = req.trust_mode
                    && thread.trust_mode != trust_mode
                {
                    thread.trust_mode = trust_mode;
                    changes.insert("trust_mode".to_string(), json!(trust_mode));
                }
                if let Some(auto_approve) = req.auto_approve
                    && thread.auto_approve != auto_approve
                {
                    thread.auto_approve = auto_approve;
                    changes.insert("auto_approve".to_string(), json!(auto_approve));
                }
                // An empty `model` restores the runtime's default — the
                // desktop's "follow the global setting" once a workspace
                // model preference is cleared.
                if let Some(model) = req.model.as_deref().map(str::trim) {
                    let model = if model.is_empty() {
                        self.config.default_model()
                    } else {
                        model.to_string()
                    };
                    if thread.model != model {
                        thread.model = model.clone();
                        changes.insert("model".to_string(), json!(model));
                    }
                }
                // The secondary model: an id selects it, an empty string
                // clears the per-thread choice back to the global setting.
                if let Some(worker_model) = req.worker_model.as_deref().map(str::trim) {
                    let worker_model = (!worker_model.is_empty()).then(|| worker_model.to_string());
                    if thread.worker_model != worker_model {
                        thread.worker_model = worker_model.clone();
                        changes.insert("worker_model".to_string(), json!(worker_model));
                    }
                }
                if let Some(mode) = req.mode
                    && thread.mode != mode
                {
                    thread.mode = mode.clone();
                    changes.insert("mode".to_string(), json!(mode));
                    // The mode owns the shell: a mode PATCH carries it
                    // along, unless the same request states its own value
                    // (applied above).
                    if req.allow_shell.is_none() {
                        let allow_shell = parse_mode(&mode).shell_allowed();
                        if thread.allow_shell != allow_shell {
                            thread.allow_shell = allow_shell;
                            changes.insert("allow_shell".to_string(), json!(allow_shell));
                        }
                    }
                }
                if let Some(title) = req.title {
                    // Empty string clears a previously-set title and reverts to derived.
                    let new_title = if title.trim().is_empty() {
                        None
                    } else {
                        Some(title)
                    };
                    if thread.title != new_title {
                        thread.title = new_title.clone();
                        changes.insert("title".to_string(), json!(new_title));
                    }
                }
                if let Some(system_prompt) = req.system_prompt {
                    let new_sys = if system_prompt.trim().is_empty() {
                        None
                    } else {
                        Some(system_prompt)
                    };
                    if thread.system_prompt != new_sys {
                        thread.system_prompt = new_sys.clone();
                        changes.insert("system_prompt".to_string(), json!(new_sys));
                    }
                }

                if !changes.is_empty() {
                    thread.updated_at = Utc::now();
                }
                changes
            })
            .await?;

        // A posture change on a loaded thread reaches the engine without a
        // turn, so a turn it synthesizes while idle runs under it. The
        // reader's approval auto-decision already reads this record; the
        // engine's own posture — mode, tool surface, trust — used to move
        // only with the next real turn.
        if changes
            .keys()
            .any(|key| POSTURE_FIELDS.contains(&key.as_str()))
        {
            let engine = self
                .active
                .lock()
                .await
                .engines
                .get(id)
                .map(|state| state.engine.clone());
            if let Some(engine) = engine {
                let posture = thread_posture(
                    parse_mode(&thread.mode),
                    thread.allow_shell,
                    thread.trust_mode,
                    thread.auto_approve,
                );
                if let Err(err) = engine.send(Op::ChangeMode { posture }).await {
                    // The record is the source of truth and is already
                    // updated; a dead engine is rebuilt from it at the
                    // thread's next use.
                    tracing::warn!(
                        "failed to record the patched posture with thread '{}': {err:#}",
                        thread.id
                    );
                }
            }
        }

        // The worker model is read into a resident engine's tool context at
        // build, so the change lands through a rebuild: an idle engine
        // retires now, one owned by a running turn at that turn's end.
        if changes.get("worker_model").is_some() {
            self.retire_engine_for_worker_model(&thread.id).await;
        }

        // A loosening PATCH governs the running turn's approval decisions
        // too: the reader decides from the in-memory turn flags, and
        // `remember_thread_auto_approve` flips them the same way, so a
        // switch to yolo mid-turn stops the prompts now instead of at the
        // next turn. Tightening waits for the next turn — a mid-turn switch
        // off must not silently deny calls the turn already asked about.
        {
            let mut active = self.active.lock().await;
            if let Some(state) = active.engines.get_mut(id)
                && let Some(turn) = state.active_turn.as_mut()
            {
                if changes.get("auto_approve").and_then(Value::as_bool) == Some(true) {
                    turn.auto_approve = true;
                }
                if changes.get("trust_mode").and_then(Value::as_bool) == Some(true) {
                    turn.trust_mode = true;
                }
            }
        }

        let mirror = changes
            .keys()
            .any(|key| matches!(key.as_str(), "title" | "model" | "mode" | "archived"));
        if !changes.is_empty() {
            self.emit_event(
                &thread.id,
                None,
                None,
                "thread.updated",
                json!({
                    "thread": thread.clone(),
                    "changes": Value::Object(changes),
                }),
            )
            .await?;
        }
        // The session is canonical for the conversation metadata, and the
        // detail read projects it — a thread-only write would be invisible.
        if mirror {
            self.mirror_session_metadata(&thread).await?;
        }

        Ok(thread)
    }

    /// Mirror thread metadata a client can edit (title/model/mode/archive)
    /// onto the session file, when there is one. A thread with no session
    /// (a blank UI conversation) has nothing to mirror; the first turn's
    /// write-back creates it with these values.
    async fn mirror_session_metadata(&self, thread: &ThreadRecord) -> Result<()> {
        let Some(store) = self.sessions.clone() else {
            return Ok(());
        };
        if thread.is_subagent() {
            return Ok(());
        }
        let thread = thread.clone();
        // Held across the load → save: the turn-end write-back composes
        // with this mirror instead of one save undoing the other.
        let write_lock = self.session_write_lock.clone().lock_owned().await;
        tokio::task::spawn_blocking(move || -> std::io::Result<()> {
            let _write_lock = write_lock;
            let mut saved = match store.load_session(&thread.id) {
                Ok(saved) => saved,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                Err(err) => return Err(err),
            };
            if let Some(title) = thread
                .title
                .as_deref()
                .map(str::trim)
                .filter(|title| !title.is_empty())
            {
                saved.metadata.title = title.to_string();
            }
            saved.metadata.model = thread.model.clone();
            saved.metadata.mode = Some(thread.mode.clone());
            saved.metadata.archived = thread.archived;
            saved.metadata.workspace = thread.workspace.clone();
            store.save_session(&saved).map(|_| ())
        })
        .await
        .map_err(|err| anyhow!("session metadata mirror task failed: {err}"))?
        .map_err(anyhow::Error::from)
    }

    pub async fn get_thread_detail(&self, id: &str) -> Result<ThreadDetail> {
        let thread = self.get_thread(id).await?;
        let turns = self.store.list_turns_for_thread(id)?;
        let mut items = Vec::new();
        for turn in &turns {
            items.extend(self.store.list_items_for_turn(&turn.id)?);
        }
        let latest_seq = self.store.current_seq();
        let queue = thread.queue.clone();
        Ok(ThreadDetail {
            thread,
            turns,
            items,
            queue,
            latest_seq,
            turn_usages: Vec::new(),
        })
    }

    pub async fn resume_thread(&self, id: &str) -> Result<ThreadRecord> {
        let thread = self.get_thread(id).await?;
        self.ensure_engine_loaded(&thread).await?;
        Ok(thread)
    }

    /// Direct children of `parent_id` in durable creation order. Reads the
    /// store directly, so a catalog survives engine eviction and restart.
    pub async fn subagent_catalog(&self, parent_id: &str) -> Result<Vec<SubagentSummary>> {
        let now = Utc::now();
        let mut out = Vec::new();
        let children: Vec<ThreadRecord> = self
            .store
            .list_threads()?
            .into_iter()
            .filter(|thread| thread.is_subagent() && thread.parent_id.as_deref() == Some(parent_id))
            .collect();
        if children.is_empty() {
            return Ok(out);
        }
        // One pass over the turns directory for every child, not one full
        // scan per child.
        let mut turns_by_thread = self.store.turns_by_thread()?;
        for thread in children {
            let turns = turns_by_thread.remove(&thread.id).unwrap_or_default();
            let mut usage: Option<Usage> = None;
            let mut active = None;
            for turn in &turns {
                if let Some(sample) = turn.usage.as_ref() {
                    add_usage(&mut usage, sample);
                }
                if matches!(turn.status, RuntimeTurnStatus::InProgress)
                    && let Some(started_at) = turn.started_at
                {
                    active = Some(SubagentActivity {
                        since: started_at,
                        through: turn.ended_at.unwrap_or(now),
                    });
                }
            }
            let last_turn_completed = turns
                .last()
                .is_some_and(|turn| matches!(turn.status, RuntimeTurnStatus::Completed));
            out.push(SubagentSummary {
                id: thread.id.clone(),
                parent_id: parent_id.to_string(),
                name: thread
                    .title
                    .clone()
                    .filter(|name| !name.trim().is_empty())
                    .unwrap_or_else(|| thread.id.clone()),
                agent_type: thread
                    .agent_type
                    .clone()
                    .unwrap_or_else(|| "general".to_string()),
                depth: thread.spawn_depth.unwrap_or(1),
                mode: thread
                    .subagent_mode
                    .clone()
                    .unwrap_or_else(|| "unknown".to_string()),
                status: thread
                    .subagent_status
                    .clone()
                    .unwrap_or_else(|| "unknown".to_string()),
                model: thread.model.clone(),
                created_at: thread.created_at,
                updated_at: thread.updated_at,
                usage,
                active,
                last_turn_completed,
            });
        }
        out.sort_by_key(|summary| summary.created_at);
        Ok(out)
    }

    /// Deliver follow-up text to a running continuable child through its
    /// owning engine's `agent_send_input`. Replacement semantics: a terminal
    /// or one-shot child refuses.
    pub async fn send_subagent_input(&self, agent_id: &str, text: String) -> Result<()> {
        if text.trim().is_empty() {
            bail!("sub-agent input cannot be empty");
        }
        let thread = self.get_thread(agent_id).await?;
        if !thread.is_subagent() {
            bail!("{agent_id} is not a sub-agent session");
        }
        if thread.subagent_mode.as_deref() != Some("continuable") {
            bail!("child session {agent_id} is one-shot and read-only");
        }
        if thread.subagent_status.as_deref() != Some("running") {
            bail!(
                "child session {agent_id} is not running ({}); child sessions are not resumable",
                thread.subagent_status.as_deref().unwrap_or("unknown")
            );
        }
        let apis = self.subagent_apis().await;
        for api in apis {
            if api.owns(agent_id).await {
                return api.send_input(agent_id, text).await;
            }
        }
        bail!(
            "child session {agent_id} has no loaded parent engine; it cannot accept input \
             (replacement semantics — start a new child instead)"
        )
    }

    /// Cancel a running child through its owning engine. Terminal or absent
    /// children are accepted no-ops (upstream's interrupt receipt).
    pub async fn cancel_subagent(&self, agent_id: &str) -> Result<()> {
        let Ok(thread) = self.get_thread(agent_id).await else {
            return Ok(());
        };
        if !thread.is_subagent() {
            bail!("{agent_id} is not a sub-agent session");
        }
        if thread.subagent_status.as_deref() != Some("running") {
            return Ok(());
        }
        // One-shot / foreground children are read-only child sessions: their
        // lifetime belongs to the parent turn, not the child-session API.
        if thread.subagent_mode.as_deref() != Some("continuable") {
            bail!("child session {agent_id} is one-shot and read-only");
        }
        for api in self.subagent_apis().await {
            if api.owns(agent_id).await {
                api.cancel(agent_id).await?;
                return Ok(());
            }
        }
        // The parent engine is gone (restart/eviction): close the durable
        // record now rather than leaving a child that no loaded manager can
        // ever cancel. The receipt stays an accepted no-op.
        self.mark_subagent_interrupted(agent_id).await
    }

    /// Close a child whose owning engine is no longer loaded: the thread
    /// status, its open turn and items become interrupted, and the child's
    /// event stream records why. Idempotent.
    async fn mark_subagent_interrupted(&self, agent_id: &str) -> Result<()> {
        let now = Utc::now();
        let mut thread = self.get_thread(agent_id).await?;
        if !thread.is_subagent() || thread.subagent_status.as_deref() != Some("running") {
            return Ok(());
        }
        thread.subagent_status = Some("interrupted".to_string());
        thread.updated_at = now;
        self.store.save_thread(&thread)?;
        if let Some(turn_id) = thread.latest_turn_id.clone()
            && let Ok(mut turn) = self.store.load_turn(&turn_id)
            && matches!(
                turn.status,
                RuntimeTurnStatus::Queued | RuntimeTurnStatus::InProgress
            )
        {
            turn.status = RuntimeTurnStatus::Interrupted;
            turn.error = Some(RUNTIME_RESTART_REASON.to_string());
            turn.ended_at = Some(now);
            if let Some(started_at) = turn.started_at {
                turn.duration_ms = Some(
                    now.signed_duration_since(started_at)
                        .num_milliseconds()
                        .max(0) as u64,
                );
            }
            self.store.save_turn(&turn)?;
            for item_id in &turn.item_ids {
                if let Ok(mut item) = self.store.load_item(item_id)
                    && matches!(
                        item.status,
                        TurnItemLifecycleStatus::Queued | TurnItemLifecycleStatus::InProgress
                    )
                {
                    item.status = TurnItemLifecycleStatus::Interrupted;
                    item.ended_at = Some(now);
                    self.store.save_item(&item)?;
                }
            }
            self.emit_event(
                agent_id,
                Some(&turn_id),
                None,
                "subagent.interrupted",
                json!({ "reason": RUNTIME_RESTART_REASON }),
            )
            .await?;
        }
        Ok(())
    }

    async fn subagent_apis(
        &self,
    ) -> Vec<Arc<dyn codesmith_agent_runtime::host_services::SubAgentApi>> {
        let active = self.active.lock().await;
        active
            .engines
            .values()
            .map(|state| Arc::clone(&state.engine.subagent_api))
            .collect()
    }

    /// Resume a thread and recover the sub-agent rebind hints needed to
    /// reconstruct in-transcript cards (issue #128). Drains the persisted
    /// `agent.*` event stream and collapses it into the latest known
    /// status per `agent_id` — the UI consumes this to seed empty
    /// `DelegateCard` / `FanoutCard` placeholders so subsequent live
    /// mailbox envelopes mutate them in place.
    #[allow(dead_code)] // exposed for the runtime API resume flow; consumed by #128 follow-up.
    pub async fn resume_thread_with_agent_rebind(
        &self,
        id: &str,
    ) -> Result<(ThreadRecord, Vec<AgentRebindHint>)> {
        let thread = self.resume_thread(id).await?;
        let events = self.store.events_since(&thread.id, None)?;
        let hints = collect_agent_rebind_hints(&events);
        Ok((thread, hints))
    }

    pub async fn fork_thread(&self, id: &str) -> Result<ThreadRecord> {
        let source = self.get_thread(id).await?;
        refuse_subagent_fork(&source)?;
        let mut forked = source.clone();
        let now = Utc::now();
        forked.id = format!("thr_{}", &Uuid::new_v4().to_string()[..8]);
        forked.created_at = now;
        forked.updated_at = now;
        forked.latest_turn_id = None;
        forked.archived = false;
        // Prompts parked on the source belong to the source: an inherited
        // queue would run them a second time on the fork, against the same
        // workspace, with no `queue.updated` record on the fork's stream.
        forked.queue = Vec::new();
        self.store.save_thread(&forked)?;

        // A session-backed thread's conversation is its session file: the
        // fork gets its own copy of that file, so the detail projection and
        // engine seeding carry the history without duplicating it into turn
        // records. Threads without a session fall back to the turn copy.
        let session_copied = match (
            self.sessions.clone(),
            self.load_saved_session(&source.id).await,
        ) {
            (Some(store), Some(mut saved)) => {
                let source_id = source.id.clone();
                let forked_id = forked.id.clone();
                let title = forked.title.clone();
                let model = forked.model.clone();
                let workspace = forked.workspace.clone();
                let mode = forked.mode.clone();
                tokio::task::spawn_blocking(move || -> std::io::Result<()> {
                    let message_count = saved.messages.len();
                    saved.metadata.id = forked_id;
                    saved.metadata.parent_session_id = Some(source_id);
                    saved.metadata.forked_from_message_count = Some(message_count);
                    saved.metadata.created_at = now;
                    saved.metadata.updated_at = now;
                    saved.metadata.model = model;
                    saved.metadata.workspace = workspace;
                    saved.metadata.mode = Some(mode);
                    saved.metadata.archived = false;
                    if let Some(title) = title.filter(|title| !title.trim().is_empty()) {
                        saved.metadata.title = title;
                    }
                    store.save_session(&saved).map(|_| ())
                })
                .await
                .map_err(|err| anyhow!("fork session copy task failed: {err}"))?
                .map_err(anyhow::Error::from)?;
                true
            }
            _ => false,
        };

        if !session_copied {
            let source_turns = self.store.list_turns_for_thread(&source.id)?;
            for source_turn in source_turns {
                let mut cloned_turn = source_turn.clone();
                cloned_turn.id = format!("turn_{}", &Uuid::new_v4().to_string()[..8]);
                cloned_turn.thread_id = forked.id.clone();
                cloned_turn.item_ids.clear();
                self.store.save_turn(&cloned_turn)?;

                let items = self.store.list_items_for_turn(&source_turn.id)?;
                for item in items {
                    let mut cloned_item = item.clone();
                    cloned_item.id = format!("item_{}", &Uuid::new_v4().to_string()[..8]);
                    cloned_item.turn_id = cloned_turn.id.clone();
                    self.store.save_item(&cloned_item)?;
                    cloned_turn.item_ids.push(cloned_item.id.clone());
                }
                self.store.save_turn(&cloned_turn)?;
                forked.latest_turn_id = Some(cloned_turn.id.clone());
                forked.updated_at = now;
                self.store.save_thread(&forked)?;
            }
        }

        self.emit_event(
            &forked.id,
            None,
            None,
            "thread.forked",
            json!({
                "thread": forked,
                "source_thread_id": source.id,
            }),
        )
        .await?;
        Ok(forked)
    }

    /// Fork a thread, dropping every turn from the Nth-from-tail user
    /// message onward (issue #133 — Esc-Esc backtrack).
    ///
    /// `depth_from_tail` selects which user turn to roll back *to*:
    ///
    /// - `0` — drop the most recent turn (the freshest user message and
    ///   everything after it)
    /// - `1` — drop the two most recent turns (rewind one further)
    /// - …and so on
    ///
    /// Returns a tuple of `(forked_thread, original_user_text)` where the
    /// second element is the `detail` of the first `UserMessage` item in
    /// the *first dropped* turn — i.e. the input the user typed to start
    /// that turn — so the caller can pre-populate the composer with it.
    /// `None` when no detail was recorded (defensive — every persisted
    /// `UserMessage` since v0.6 carries a detail string).
    ///
    /// Counts user turns by iterating `list_turns_for_thread` (sorted
    /// oldest → newest) backwards. A turn is counted as a "user turn"
    /// when at least one of its items has `kind ==
    /// TurnItemKind::UserMessage`. Steered turns (which append additional
    /// `UserMessage` items) still count as one turn — backtrack rewinds
    /// at the turn boundary, not at the steer boundary.
    ///
    /// Errors:
    /// - `depth_from_tail` exceeds the number of user turns
    /// - source thread not found
    #[allow(dead_code)] // kept for the runtime/HTTP fork-on-backtrack path (issue #133); no in-process caller since the TUI's Esc-Esc flow was retired.
    pub async fn fork_at_user_message(
        &self,
        id: &str,
        depth_from_tail: usize,
    ) -> Result<(ThreadRecord, Option<String>)> {
        let source = self.get_thread(id).await?;
        refuse_subagent_fork(&source)?;
        let source_turns = self.store.list_turns_for_thread(&source.id)?;

        // Walk turns from newest to oldest. For each turn, ask: does it
        // contain a UserMessage item? If yes, it counts toward the depth.
        let mut user_turn_indices: Vec<usize> = Vec::new();
        for (idx, turn) in source_turns.iter().enumerate().rev() {
            let items = self.store.list_items_for_turn(&turn.id)?;
            if items
                .iter()
                .any(|item| item.kind == TurnItemKind::UserMessage)
            {
                user_turn_indices.push(idx);
            }
        }
        if depth_from_tail >= user_turn_indices.len() {
            bail!(
                "fork_at_user_message: depth {} exceeds {} user turn(s)",
                depth_from_tail,
                user_turn_indices.len()
            );
        }
        // `user_turn_indices` is newest-first because we iterated in
        // reverse, so the Nth element is exactly the Nth-from-tail user
        // turn in the original chronological list.
        let target_turn_idx = user_turn_indices[depth_from_tail];
        let target_turn_id = source_turns[target_turn_idx].id.clone();

        // Pull the original user-message text out of the dropped turn so
        // the caller can drop it back into the composer.
        let target_items = self.store.list_items_for_turn(&target_turn_id)?;
        let original_user_text = target_items
            .iter()
            .find(|item| item.kind == TurnItemKind::UserMessage)
            .and_then(|item| item.detail.clone());

        // Copy turns strictly before `target_turn_idx` into a new thread.
        // Mirrors `fork_thread` but stops at the cutoff instead of copying
        // every turn. Kept structurally close so future parity reviews
        // can spot drift between the two paths.
        let mut forked = source.clone();
        let now = Utc::now();
        forked.id = format!("thr_{}", &Uuid::new_v4().to_string()[..8]);
        forked.created_at = now;
        forked.updated_at = now;
        forked.latest_turn_id = None;
        forked.archived = false;
        // Prompts parked on the source belong to the source: an inherited
        // queue would run them a second time on the fork, against the same
        // workspace, with no `queue.updated` record on the fork's stream.
        forked.queue = Vec::new();
        self.store.save_thread(&forked)?;

        for source_turn in source_turns.iter().take(target_turn_idx) {
            let mut cloned_turn = source_turn.clone();
            cloned_turn.id = format!("turn_{}", &Uuid::new_v4().to_string()[..8]);
            cloned_turn.thread_id = forked.id.clone();
            cloned_turn.item_ids.clear();
            self.store.save_turn(&cloned_turn)?;

            let items = self.store.list_items_for_turn(&source_turn.id)?;
            for item in items {
                let mut cloned_item = item.clone();
                cloned_item.id = format!("item_{}", &Uuid::new_v4().to_string()[..8]);
                cloned_item.turn_id = cloned_turn.id.clone();
                self.store.save_item(&cloned_item)?;
                cloned_turn.item_ids.push(cloned_item.id.clone());
            }
            self.store.save_turn(&cloned_turn)?;
            forked.latest_turn_id = Some(cloned_turn.id.clone());
            forked.updated_at = now;
            self.store.save_thread(&forked)?;
        }

        self.emit_event(
            &forked.id,
            None,
            None,
            "thread.forked",
            json!({
                "thread": forked,
                "source_thread_id": source.id,
                "backtrack_depth_from_tail": depth_from_tail,
                "dropped_turn_id": target_turn_id,
            }),
        )
        .await?;
        Ok((forked, original_user_text))
    }

    /// Materialize a saved session as a runtime thread record, idempotently.
    ///
    /// The thread record carries the session's **runtime state** (engine
    /// posture, queue, archive flag); the conversation itself stays in the
    /// saved session. The thread id IS the saved session id, so the desktop
    /// row and the CLI's session store address the same conversation, and the
    /// detail endpoint projects history from the session on every read
    /// instead of copying it into turn/item files. Turns added through the
    /// runtime API are written back to the session at turn end.
    ///
    /// `model`/`mode` overrides apply only when the thread is created.
    pub async fn import_saved_session(
        &self,
        session: &SavedSession,
        model: Option<String>,
        mode: Option<String>,
    ) -> Result<ThreadRecord> {
        let id = session.metadata.id.trim();
        validated_record_id(id, "session id")?;
        // A corrupt/newer-schema record still counts as present: fail loud on
        // read rather than overwrite someone else's thread.
        if self.store.thread_exists(id)? {
            return self.get_thread(id).await;
        }
        // An explicit override is a conversation-metadata write: mirror it
        // onto the session so the detail projection (which reads the session)
        // agrees with the thread's posture.
        let overrode_metadata = model.is_some() || mode.is_some();
        let model = model
            .filter(|m| !m.trim().is_empty())
            .or_else(|| {
                let saved = session.metadata.model.trim();
                (!saved.is_empty()).then(|| saved.to_string())
            })
            .unwrap_or_else(|| self.config.default_model());
        let mode = mode
            .filter(|m| !m.trim().is_empty())
            .or_else(|| {
                session
                    .metadata
                    .mode
                    .as_ref()
                    .filter(|m| !m.trim().is_empty())
                    .cloned()
            })
            .unwrap_or_else(|| "agent".to_string());
        // The REPL stores display labels (`YOLO`, `PLAN`); the runtime and
        // the desktop's permission projections read lowercase spellings.
        let mode = mode.trim().to_ascii_lowercase();
        let mut thread =
            thread_record_from_session_meta(&session.metadata, session.system_prompt.clone());
        thread.model = model;
        thread.mode = mode.clone();
        thread.allow_shell = parse_mode(&mode).shell_allowed();
        // YOLO/coordinator auto-approve, matching the CLI's own mode.
        thread.auto_approve = matches!(mode.as_str(), "yolo" | "coordinator");
        self.store.save_thread(&thread)?;
        self.emit_event(
            &thread.id,
            None,
            None,
            "thread.started",
            json!({ "thread": thread }),
        )
        .await?;
        if overrode_metadata {
            self.mirror_session_metadata(&thread).await?;
        }
        self.get_thread(id).await
    }

    /// The session behind a thread id, when the store holds one. A read error
    /// (corrupt/newer-schema file) is logged and treated as absent: the runtime
    /// can still continue from its own turn records, and a corrupt snapshot must
    /// not stop a live thread from loading.
    async fn load_saved_session(&self, id: &str) -> Option<SavedSession> {
        let store = self.sessions.clone()?;
        let id = id.to_string();
        match tokio::task::spawn_blocking(move || store.load_session(&id)).await {
            Ok(Ok(session)) => Some(session),
            Ok(Err(err)) if err.kind() == std::io::ErrorKind::NotFound => None,
            Ok(Err(err)) => {
                tracing::warn!(
                    target: "codesmith_runtime_threads",
                    "saved session read failed: {err:#}"
                );
                None
            }
            Err(err) => {
                tracing::warn!(
                    target: "codesmith_runtime_threads",
                    "saved session read task failed: {err}"
                );
                None
            }
        }
    }

    /// Write the turn's settled transcript back to the saved-session store.
    ///
    /// The session is the conversation record (`~/.codesmith/sessions`); the
    /// runtime's turn/item files are its live execution projection. Best
    /// effort by design — the turn already completed, so a failed write is
    /// logged rather than turning a completed turn into an error. Known
    /// limitation: no `SessionUpdated` for the turn (channel full, or a turn
    /// that failed before any append) means no write for it. Such a turn then
    /// lives only in the runtime turn records: the engine loads the session
    /// file, so a later turn's context does not hold it, and once a later
    /// write-back moves the session clock past it the detail view stops
    /// merging it in.
    async fn persist_session_snapshot(
        &self,
        thread: &ThreadRecord,
        messages: &[Message],
        system_prompt: Option<&SystemPrompt>,
        // The settled turn's provider usage: its token count joins `total_tokens`
        // and the whole sample joins the session's usage ledger.
        turn_usage: Option<&Usage>,
        reported_model: Option<&str>,
    ) -> Result<()> {
        let Some(store) = self.sessions.clone() else {
            return Ok(());
        };
        if thread.is_subagent() {
            return Ok(());
        }
        let thread = thread.clone();
        let messages = messages.to_vec();
        let system_prompt = system_prompt.cloned();
        let turn_usage = turn_usage.cloned();
        let turn_tokens = turn_usage.as_ref().map_or(0, |usage| {
            u64::from(usage.input_tokens) + u64::from(usage.output_tokens)
        });
        let reported_model = reported_model.map(str::to_string);
        // Held across the load → save, against the metadata mirror: its
        // concurrent save used to put back the pre-turn transcript.
        let write_lock = self.session_write_lock.clone().lock_owned().await;
        tokio::task::spawn_blocking(move || -> std::io::Result<()> {
            let _write_lock = write_lock;
            let mut saved = match store.load_session(&thread.id) {
                Ok(existing) => {
                    let total = existing.metadata.total_tokens.saturating_add(turn_tokens);
                    let mut updated =
                        update_session(existing, &messages, total, system_prompt.as_ref());
                    if let Some(title) = thread
                        .title
                        .as_deref()
                        .map(str::trim)
                        .filter(|title| !title.is_empty())
                    {
                        updated.metadata.title = title.to_string();
                    }
                    updated
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    let mut created = create_saved_session_with_id_and_mode(
                        thread.id.clone(),
                        &messages,
                        &thread.model,
                        &thread.workspace,
                        turn_tokens,
                        system_prompt.as_ref(),
                        Some(&thread.mode),
                    );
                    created.metadata.created_at = thread.created_at;
                    created.metadata.archived = thread.archived;
                    if let Some(title) = thread
                        .title
                        .as_deref()
                        .map(str::trim)
                        .filter(|title| !title.is_empty())
                    {
                        created.metadata.title = title.to_string();
                    }
                    created
                }
                Err(err) => return Err(err),
            };
            if let Some(usage) = turn_usage {
                saved.metadata.turn_usages.push(usage);
            }
            saved.metadata.model = thread.model.clone();
            saved.metadata.mode = Some(thread.mode.clone());
            saved.metadata.workspace = thread.workspace.clone();
            if let Some(reported_model) = reported_model {
                saved.metadata.reported_model = Some(reported_model);
            }
            store.save_session(&saved).map(|_| ())
        })
        .await
        .map_err(|err| anyhow!("session write-back task failed: {err}"))?
        .map_err(anyhow::Error::from)
    }
}

/// A runtime thread record standing for a saved session with no thread of
/// its own. The session owns title/model/mode/workspace/clock/archive;
/// runtime-only fields take their defaults.
pub fn thread_record_from_session_meta(
    meta: &SessionMetadata,
    system_prompt: Option<String>,
) -> ThreadRecord {
    let mode = meta
        .mode
        .as_deref()
        .unwrap_or("agent")
        .trim()
        .to_ascii_lowercase();
    ThreadRecord {
        schema_version: CURRENT_RUNTIME_SCHEMA_VERSION,
        id: meta.id.clone(),
        created_at: meta.created_at,
        updated_at: meta.updated_at,
        model: meta.model.clone(),
        worker_model: None,
        workspace: meta.workspace.clone(),
        allow_shell: parse_mode(&mode).shell_allowed(),
        trust_mode: false,
        auto_approve: matches!(mode.as_str(), "yolo" | "coordinator"),
        mode,
        // A synthesized id keeps the row non-blank for clients that read
        // `latest_turn_id`; the detail projection carries the real turn ids.
        latest_turn_id: (meta.message_count > 0).then(|| format!("turn_sess_{}", meta.id)),
        latest_response_bookmark: None,
        archived: meta.archived,
        system_prompt,
        task_id: None,
        title: Some(meta.title.trim().to_string()).filter(|t| !t.is_empty()),
        language: None,
        coherence_state: CoherenceState::default(),
        queue: Vec::new(),
        origin: None,
        parent_id: None,
        agent_type: None,
        spawn_depth: None,
        subagent_mode: None,
        subagent_status: None,
        subagent_descriptor_seq: None,
    }
}

/// Overlay the session's conversation metadata on an existing runtime thread
/// record. The session is canonical for what the conversation is (title,
/// model, mode, workspace, clock, archive); the record keeps its runtime-only
/// state (queue, approval flags, task/origin identity).
pub fn overlay_thread_with_session(thread: &mut ThreadRecord, meta: &SessionMetadata) {
    if !meta.title.trim().is_empty() {
        thread.title = Some(meta.title.clone());
    }
    if !meta.model.trim().is_empty() {
        thread.model = meta.model.clone();
    }
    if let Some(mode) = meta
        .mode
        .as_deref()
        .map(str::trim)
        .filter(|mode| !mode.is_empty())
    {
        thread.mode = mode.to_ascii_lowercase();
        thread.allow_shell = parse_mode(&thread.mode).shell_allowed();
    }
    thread.workspace = meta.workspace.clone();
    thread.created_at = meta.created_at;
    thread.updated_at = thread.updated_at.max(meta.updated_at);
    thread.archived = meta.archived;
    if thread.latest_turn_id.is_none() && meta.message_count > 0 {
        thread.latest_turn_id = Some(format!("turn_sess_{}", meta.id));
    }
}

/// Project a saved session into the thread-detail shape clients replay.
///
/// History is read fresh from the session on every call, so there is no
/// imported copy to go stale. `runtime` supplies the thread's runtime-only
/// state, any turns the session does not hold yet — an in-flight turn, or one
/// whose write-back failed — the durable tool items that restore results
/// micro-compaction cleared out of the transcript, and how each written-back
/// turn ended (status, error, end reason), a fact the transcript does not
/// record.
pub fn project_saved_session_detail(
    session: &SavedSession,
    runtime: Option<ThreadDetail>,
) -> ThreadDetail {
    struct ProjectedTurn {
        user_text: String,
        items: Vec<TurnItemRecord>,
    }

    let at = session.metadata.updated_at;
    let session_id = session.metadata.id.clone();
    let results = collect_tool_results(&session.messages);
    // Micro-compaction rewrites old tool results in the saved transcript to a
    // placeholder, but the runtime item records the tool's own result
    // durably. Completed turns project from the session, so a cleared result
    // would otherwise lose its output (the desktop's changed-files card read
    // +0 -0 for an edit whose diff the placeholder replaced). Keep the
    // durable tool items as match candidates and restore the result of the
    // call each one belongs to.
    let mut durable_tools: Vec<(&TurnItemRecord, bool)> = runtime
        .as_ref()
        .map(|runtime| {
            runtime
                .items
                .iter()
                .filter(|item| {
                    matches!(
                        item.kind,
                        TurnItemKind::ToolCall
                            | TurnItemKind::FileChange
                            | TurnItemKind::CommandExecution
                    ) && matches!(
                        item.status,
                        TurnItemLifecycleStatus::Completed | TurnItemLifecycleStatus::Failed
                    )
                })
                .map(|item| (item, false))
                .collect()
        })
        .unwrap_or_default();
    let mut projected: Vec<ProjectedTurn> = Vec::new();
    let mut open: Option<ProjectedTurn> = None;
    for message in &session.messages {
        if message.role == "user"
            && let Some(text) = prompt_text(message)
        {
            if let Some(turn) = open.take() {
                projected.push(turn);
            }
            let mut turn = ProjectedTurn {
                user_text: text.clone(),
                items: Vec::new(),
            };
            turn.items.push(projected_item(
                TurnItemKind::UserMessage,
                summarize_text(&text, SUMMARY_LIMIT),
                Some(text),
                None,
                at,
            ));
            open = Some(turn);
            continue;
        }
        if message.role != "assistant" {
            continue;
        }
        if open.is_none() {
            open = Some(ProjectedTurn {
                user_text: String::new(),
                items: Vec::new(),
            });
        }
        let Some(turn) = open.as_mut() else {
            continue;
        };
        for block in &message.content {
            match block {
                ContentBlock::Text { text, .. } if !text.trim().is_empty() => {
                    turn.items.push(projected_item(
                        TurnItemKind::AgentMessage,
                        summarize_text(text, SUMMARY_LIMIT),
                        Some(text.clone()),
                        None,
                        at,
                    ));
                }
                ContentBlock::Thinking { thinking } if !thinking.trim().is_empty() => {
                    turn.items.push(projected_item(
                        TurnItemKind::AgentReasoning,
                        summarize_text(thinking, SUMMARY_LIMIT),
                        Some(thinking.clone()),
                        None,
                        at,
                    ));
                }
                ContentBlock::ToolUse {
                    id, name, input, ..
                }
                | ContentBlock::ServerToolUse { id, name, input } => {
                    let (mut content, is_error) = results.get(id).cloned().unwrap_or_default();
                    // Pair the call with its durable runtime item in call
                    // order (the same call can repeat across turns) and
                    // restore a micro-compacted result from that record.
                    if let Some(index) = durable_tools.iter().position(|entry| {
                        !entry.1 && runtime_tool_item_matches(entry.0, name, input)
                    }) {
                        durable_tools[index].1 = true;
                        if is_cleared_tool_result(&content)
                            && let Some(detail) = durable_tools[index]
                                .0
                                .detail
                                .as_deref()
                                .filter(|detail| !detail.is_empty())
                        {
                            content = detail.to_string();
                        }
                    }
                    let mut item = projected_item(
                        tool_kind_for_name(name),
                        summarize_text(&format!("{name}: {content}"), SUMMARY_LIMIT),
                        Some(content),
                        Some(json!({ "arguments": input })),
                        at,
                    );
                    item.status = if is_error {
                        TurnItemLifecycleStatus::Failed
                    } else {
                        TurnItemLifecycleStatus::Completed
                    };
                    turn.items.push(item);
                }
                _ => {}
            }
        }
    }
    if let Some(turn) = open {
        projected.push(turn);
    }

    let mut turns: Vec<TurnRecord> = Vec::new();
    let mut items: Vec<TurnItemRecord> = Vec::new();
    for (turn_index, projected_turn) in projected.into_iter().enumerate() {
        if projected_turn.items.is_empty() {
            continue;
        }
        let turn_id = format!("turn_sr_{session_id}_{turn_index}");
        let input_summary = if projected_turn.user_text.trim().is_empty() {
            "Imported turn".to_string()
        } else {
            summarize_text(&projected_turn.user_text, SUMMARY_LIMIT)
        };
        let mut item_ids = Vec::with_capacity(projected_turn.items.len());
        for (item_index, mut item) in projected_turn.items.into_iter().enumerate() {
            item.id = format!("item_sr_{session_id}_{turn_index}_{item_index}");
            item.turn_id = turn_id.clone();
            item_ids.push(item.id.clone());
            items.push(item);
        }
        turns.push(TurnRecord {
            schema_version: CURRENT_RUNTIME_SCHEMA_VERSION,
            id: turn_id,
            thread_id: session_id.clone(),
            status: RuntimeTurnStatus::Completed,
            input_summary,
            created_at: at,
            started_at: Some(at),
            ended_at: Some(at),
            duration_ms: Some(0),
            usage: None,
            error: None,
            end_reason: None,
            item_ids,
            steer_count: 0,
            tool_catalog: None,
            base_url: None,
            model: None,
        });
    }

    let mut thread =
        thread_record_from_session_meta(&session.metadata, session.system_prompt.clone());
    let mut latest_seq = 0;
    let mut queue = Vec::new();
    if let Some(runtime) = runtime {
        latest_seq = runtime.latest_seq;
        thread.queue = runtime.thread.queue.clone();
        queue = runtime.queue;
        thread.auto_approve = runtime.thread.auto_approve;
        thread.trust_mode = runtime.thread.trust_mode;
        thread.task_id = runtime.thread.task_id.clone();
        thread.latest_response_bookmark = runtime.thread.latest_response_bookmark.clone();
        thread.coherence_state = runtime.thread.coherence_state;
        thread.updated_at = thread.updated_at.max(runtime.thread.updated_at);
        // A turn is already in the session when its write-back ran (the
        // session is stamped after the turn ended). Anything else is live or
        // was never written back and must still be shown.
        let live: HashSet<String> = runtime
            .turns
            .iter()
            .filter(|turn| {
                matches!(
                    turn.status,
                    RuntimeTurnStatus::Queued | RuntimeTurnStatus::InProgress
                ) || turn
                    .ended_at
                    .is_none_or(|ended| ended > session.metadata.updated_at)
            })
            .map(|turn| turn.id.clone())
            .collect();
        // A written-back turn's messages are in the session, but the session
        // has no record of how the turn ended: a failed, interrupted or
        // token-cut turn read as completed on replay. Stamp the runtime's
        // outcome onto the projected turn with the same prompt — both
        // summaries are `summarize_text(prompt)`, and equal prompts pair in
        // order. The transcript keeps owning the content (items, timing,
        // usage); a runtime turn whose prompt the session does not hold stays
        // dropped as before.
        let projected_len = turns.len();
        let mut stamped = HashSet::new();
        for turn in runtime.turns {
            if live.contains(&turn.id) {
                turns.push(turn);
                continue;
            }
            let target = turns[..projected_len]
                .iter_mut()
                .filter(|projected| !stamped.contains(&projected.id))
                .find(|projected| projected.input_summary == turn.input_summary);
            if let Some(projected) = target {
                stamped.insert(projected.id.clone());
                projected.status = turn.status;
                projected.error = turn.error;
                projected.end_reason = turn.end_reason;
            }
        }
        for item in runtime.items {
            if live.contains(&item.turn_id) {
                items.push(item);
            }
        }
    }
    thread.latest_turn_id = turns.last().map(|turn| turn.id.clone());
    ThreadDetail {
        thread,
        turns,
        items,
        queue,
        latest_seq,
        turn_usages: session.metadata.turn_usages.clone(),
    }
}

/// The text that makes a user message a prompt; `None` for a tool-result-only
/// message (which belongs to the open turn, not a new one).
fn prompt_text(message: &Message) -> Option<String> {
    let text = message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text, .. } => {
                // The engine stores a prompt as [`<turn_meta>` envelope, text]
                // (older sessions: the envelope inline in the text). The envelope
                // is model-facing context the user never typed; strip it the way
                // `derive_title` does, so a client replaying the turn sees what
                // the live `user/message` carried — the user's input alone.
                // Internal runtime events (sub-agent completions, plan
                // reminders, result verification) ride the transcript as
                // user-role text the person never typed — the engine's own
                // "latest user message" extraction skips the same prefix.
                // Not a prompt: one must never open a projected turn.
                let prompt = extract_user_prompt(text);
                (!prompt.is_empty() && !prompt.starts_with(RUNTIME_EVENT_PREFIX)).then_some(prompt)
            }
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    if !text.trim().is_empty() {
        return Some(text);
    }
    message
        .content
        .iter()
        .any(|block| matches!(block, ContentBlock::Image { .. }))
        .then(|| "[image]".to_string())
}

/// Tool-request id → (result text, is_error), folded from the whole
/// transcript so a projected tool item carries its result like a stored one.
fn collect_tool_results(messages: &[Message]) -> HashMap<String, (String, bool)> {
    let mut results = HashMap::new();
    for message in messages {
        for block in &message.content {
            match block {
                ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                    content_blocks,
                } => {
                    // Large outputs may live in `content_blocks` with the
                    // text field empty (the engine's split form); keep the
                    // visible text.
                    let text = if content.trim().is_empty() {
                        content_blocks
                            .as_ref()
                            .map(|blocks| serde_json::to_string(blocks).unwrap_or_default())
                            .unwrap_or_default()
                    } else {
                        content.clone()
                    };
                    results.insert(tool_use_id.clone(), (text, is_error.unwrap_or(false)));
                }
                ContentBlock::ToolSearchToolResult {
                    tool_use_id,
                    content,
                }
                | ContentBlock::CodeExecutionToolResult {
                    tool_use_id,
                    content,
                } => {
                    results.insert(tool_use_id.clone(), (content.to_string(), false));
                }
                _ => {}
            }
        }
    }
    results
}

fn projected_item(
    kind: TurnItemKind,
    summary: String,
    detail: Option<String>,
    metadata: Option<Value>,
    at: DateTime<Utc>,
) -> TurnItemRecord {
    TurnItemRecord {
        schema_version: CURRENT_RUNTIME_SCHEMA_VERSION,
        id: String::new(),
        turn_id: String::new(),
        kind,
        status: TurnItemLifecycleStatus::Completed,
        summary,
        detail,
        metadata,
        artifact_refs: Vec::new(),
        started_at: Some(at),
        ended_at: Some(at),
    }
}

impl RuntimeThreadManager {
    pub async fn start_turn(&self, thread_id: &str, req: StartTurnRequest) -> Result<TurnRecord> {
        let prompt = req.prompt.trim().to_string();
        if prompt.is_empty() && req.attachments.is_empty() {
            bail!("prompt is required");
        }

        let admitted = admit_prompt(prompt, &req.attachments).await?;
        let thread = self.get_thread(thread_id).await?;
        let engine = self.ensure_engine_loaded(&thread).await?;
        let launch = TurnLaunch {
            content: admitted.content,
            image_paths: admitted.image_paths,
            attachments_metadata: admitted.attachments_metadata,
            rpc_id: None,
            input_summary: req.input_summary,
            model: req.model,
            mode: req.mode,
            allow_shell: req.allow_shell,
            trust_mode: req.trust_mode,
            auto_approve: req.auto_approve,
        };
        self.launch_turn(thread, engine, launch).await
    }

    /// Claim the thread and send one turn to its engine — the shared tail of
    /// `start_turn` and the queue drain. The caller has already composed the
    /// message (prompt text, attachment appendix, `[image]` fallback).
    async fn launch_turn(
        &self,
        mut thread: ThreadRecord,
        engine: EngineHandle,
        launch: TurnLaunch,
    ) -> Result<TurnRecord> {
        let TurnLaunch {
            content,
            image_paths,
            attachments_metadata,
            rpc_id,
            input_summary,
            model: req_model,
            mode: req_mode,
            allow_shell: req_allow_shell,
            trust_mode: req_trust_mode,
            auto_approve: req_auto_approve,
        } = launch;
        let thread_id = thread.id.clone();
        let thread_id = thread_id.as_str();

        // Resolve the request before claiming the turn slot: auto-routing
        // may call a model, and the claim-to-op window below should stay
        // small (an idle-wake turn the engine synthesizes inside it simply
        // runs first; the single event reader attributes both).
        let requested_model = req_model.unwrap_or_else(|| thread.model.clone());
        let auto_model = requested_model.trim().eq_ignore_ascii_case("auto");
        let (model, reasoning_effort) = if auto_model {
            let selection = crate::interactive::commands::auto_route::resolve_auto_route(
                &self.config,
                &content,
                "",
                "auto",
                "auto",
            )
            .await;
            (
                selection.model,
                selection
                    .reasoning_effort
                    .map(|effort| effort.as_setting().to_string()),
            )
        } else {
            (requested_model, None)
        };
        // The record as it is now: a `PATCH` that landed while this launch
        // waited on the engine load or the route must govern the turn it
        // launches — turning `auto_approve` off is the case that matters.
        thread = self.get_thread(thread_id).await?;
        // The first user message fixes the thread's language, for the copy the
        // runtime composes for it (the approval request).
        let language = thread
            .language
            .is_none()
            .then(|| crate::approval_copy::detect_language(&content));
        let mode = parse_mode(req_mode.as_deref().unwrap_or(&thread.mode));
        // The turn's mode decides its shell. A request that states
        // `allow_shell` itself wins, and a turn that switches mode takes the
        // new mode's value. A turn that names no mode — or restates the
        // thread's own — keeps the stored value: a thread created before the
        // mode owned the shell keeps its restriction until it is patched, and
        // a thread's explicit `allow_shell` survives a client that echoes the
        // mode back on every turn.
        let allow_shell = req_allow_shell
            .or_else(|| {
                req_mode
                    .filter(|requested| parse_mode(requested) != parse_mode(&thread.mode))
                    .map(|_| mode.shell_allowed())
            })
            .unwrap_or(thread.allow_shell);
        let trust_mode = req_trust_mode.unwrap_or(thread.trust_mode);
        let auto_approve = req_auto_approve.unwrap_or(thread.auto_approve);
        let settings = crate::settings::Settings::load_off_runtime()
            .await
            .unwrap_or_default();
        let show_thinking = settings.show_thinking;
        let is_simple = settings.is_simple;

        let now = Utc::now();
        let turn_id = format!("turn_{}", &Uuid::new_v4().to_string()[..8]);
        let mut turn = TurnRecord {
            schema_version: CURRENT_RUNTIME_SCHEMA_VERSION,
            id: turn_id.clone(),
            thread_id: thread_id.to_string(),
            status: RuntimeTurnStatus::InProgress,
            input_summary: input_summary.unwrap_or_else(|| summarize_text(&content, SUMMARY_LIMIT)),
            created_at: now,
            started_at: Some(now),
            ended_at: None,
            duration_ms: None,
            usage: None,
            error: None,
            end_reason: None,
            item_ids: Vec::new(),
            steer_count: 0,
            tool_catalog: None,
            base_url: None,
            model: Some(model.clone()),
        };

        let user_item_id = format!("item_{}", &Uuid::new_v4().to_string()[..8]);
        let user_item = TurnItemRecord {
            schema_version: CURRENT_RUNTIME_SCHEMA_VERSION,
            id: user_item_id.clone(),
            turn_id: turn_id.clone(),
            kind: TurnItemKind::UserMessage,
            status: TurnItemLifecycleStatus::Completed,
            summary: summarize_text(&content, SUMMARY_LIMIT),
            detail: Some(content.clone()),
            // Additive attachment descriptors (kind, content address,
            // display fields) and the client's correlation id for clients
            // rendering the settled message; older readers ignore them.
            metadata: user_item_metadata(attachments_metadata, rpc_id.as_deref()),
            artifact_refs: Vec::new(),
            started_at: Some(now),
            ended_at: Some(now),
        };
        turn.item_ids.push(user_item_id.clone());

        // Check-and-claim under one lock: the conflict check and the claim
        // used to be two acquisitions with awaits between them, which let an
        // idle-wake turn take the slot in the gap and the client overwrite
        // it. The claim is what the thread's event reader attributes the
        // engine's next client turn to.
        {
            let mut active = self.active.lock().await;
            let Some(state) = active.engines.get_mut(thread_id) else {
                bail!("Thread engine not loaded");
            };
            if state.active_turn.is_some() {
                bail!("Thread already has an active turn");
            }
            state.active_turn = Some(ActiveTurnState {
                turn_id: turn_id.clone(),
                interrupt_requested: false,
                auto_approve,
                trust_mode,
            });
            touch_lru(&mut active.lru, thread_id);
        }

        // Everything after the claim releases it on failure, so a thread is
        // never left with a phantom active turn no op will ever drive.
        let launched: Result<()> = async {
            self.store.save_item(&user_item)?;
            self.store.save_turn(&turn)?;
            self.update_thread_record(thread_id, |thread| {
                thread.latest_turn_id = Some(turn_id.clone());
                thread.updated_at = now;
                if let Some(language) = language {
                    thread.language.get_or_insert_with(|| language.to_string());
                }
            })
            .await?;

            self.emit_event(
                thread_id,
                Some(&turn_id),
                None,
                "turn.started",
                json!({ "turn": turn.clone() }),
            )
            .await?;
            self.emit_event(
                thread_id,
                Some(&turn_id),
                Some(&user_item_id),
                "item.started",
                json!({ "item": user_item.clone() }),
            )
            .await?;
            self.emit_event(
                thread_id,
                Some(&turn_id),
                Some(&user_item_id),
                "item.completed",
                json!({ "item": user_item.clone() }),
            )
            .await?;

            let posture = thread_posture(mode, allow_shell, trust_mode, auto_approve);
            engine
                .send(Op::SendMessage {
                    content: content.clone(),
                    image_paths,
                    mode: posture.mode,
                    model: model.clone(),
                    goal_objective: None,
                    reasoning_effort: reasoning_effort.clone(),
                    reasoning_effort_auto: auto_model,
                    auto_model,
                    allow_shell: posture.allow_shell,
                    trust_mode: posture.trust_mode,
                    auto_approve: posture.auto_approve,
                    translation_enabled: false,
                    show_thinking,
                    is_simple,
                    allowed_tools: posture.allowed_tools,
                    blocked_tools: posture.blocked_tools,
                    approval_mode: posture.approval_mode,
                })
                .await
                .map_err(|e| anyhow!("Failed to start turn: {e}"))
        }
        .await;
        if let Err(err) = launched {
            self.release_claim(thread_id, &turn_id).await;
            turn.status = RuntimeTurnStatus::Failed;
            turn.error = Some(err.to_string());
            turn.ended_at = Some(Utc::now());
            let _ = self.store.save_turn(&turn);
            return Err(err);
        }

        Ok(turn)
    }

    /// Drop a claim that never (or no longer) owns an engine turn. Id-guarded
    /// so a claim that already moved on is left alone.
    async fn release_claim(&self, thread_id: &str, turn_id: &str) {
        let mut active = self.active.lock().await;
        if let Some(state) = active.engines.get_mut(thread_id)
            && state
                .active_turn
                .as_ref()
                .is_some_and(|t| t.turn_id == turn_id)
        {
            state.active_turn = None;
        }
    }

    /// Retire the thread's resident engine so its next turn rebuilds from the
    /// record. The worker model is read into the engine's tool context at
    /// build, so a `worker_model` PATCH lands only through a rebuild: an idle
    /// engine goes now; one owned by a running turn is flagged and retires
    /// when the idle monitor sees that turn end. The prompt queue lives on
    /// the record, so nothing is lost.
    async fn retire_engine_for_worker_model(&self, thread_id: &str) {
        let mut active = self.active.lock().await;
        let Some(state) = active.engines.get_mut(thread_id) else {
            return;
        };
        if state.active_turn.is_some() {
            state.retire_at_turn_end = true;
            return;
        }
        let retired = retire_engine(&mut active, thread_id);
        drop(active);
        if let Some(engine) = retired {
            let _ = engine.send(Op::Shutdown).await;
        }
    }

    pub async fn interrupt_turn(&self, thread_id: &str, turn_id: &str) -> Result<TurnRecord> {
        {
            let mut active = self.active.lock().await;
            let Some(active_thread) = active.engines.get_mut(thread_id) else {
                bail!("Thread is not loaded");
            };
            let Some(active_turn) = active_thread.active_turn.as_mut() else {
                bail!("No active turn on thread {thread_id}");
            };
            if active_turn.turn_id != turn_id {
                bail!("Turn {turn_id} is not active on thread {thread_id}");
            }
            active_turn.interrupt_requested = true;
            active_thread
                .engine
                .cancel_with_reason(CancelReason::External);
            touch_lru(&mut active.lru, thread_id);
        }

        // The engine's approval wait is cancellation-aware, so the turn
        // ends at once; the reader that owns it is parked on the decision
        // channel until a client answers, shutdown, or the timeout. Drop
        // this turn's pending approvals so it reads on now.
        self.cancel_pending_approvals_for_turn(turn_id);

        self.emit_event(
            thread_id,
            Some(turn_id),
            None,
            "turn.interrupt_requested",
            json!({ "thread_id": thread_id, "turn_id": turn_id }),
        )
        .await?;

        self.store.load_turn(turn_id)
    }

    pub async fn steer_turn(
        &self,
        thread_id: &str,
        turn_id: &str,
        req: SteerTurnRequest,
    ) -> Result<TurnRecord> {
        let prompt = req.prompt.trim().to_string();
        if prompt.is_empty() && req.attachments.is_empty() {
            bail!("prompt is required");
        }

        // Admit before claiming anything: attachments go through the same
        // intake a turn's opening message uses (all-or-nothing), so a steer
        // reaches the model in the same wire shape.
        let admitted = admit_prompt(prompt, &req.attachments).await?;

        let engine = {
            let mut active = self.active.lock().await;
            let engine = {
                let Some(active_thread) = active.engines.get_mut(thread_id) else {
                    bail!("Thread is not loaded");
                };
                let Some(active_turn) = active_thread.active_turn.as_mut() else {
                    bail!("No active turn on thread {thread_id}");
                };
                if active_turn.turn_id != turn_id {
                    bail!("Turn {turn_id} is not active on thread {thread_id}");
                }
                active_thread.engine.clone()
            };
            touch_lru(&mut active.lru, thread_id);
            engine
        };

        engine
            .steer(SteerInput {
                text: admitted.content.clone(),
                image_paths: admitted.image_paths.clone(),
            })
            .await
            .map_err(|e| anyhow!("Failed to steer turn: {e}"))?;

        self.record_steer(
            thread_id,
            turn_id,
            &admitted.content,
            admitted.attachments_metadata.clone(),
            req.rpc_id.as_deref(),
        )
        .await
    }

    /// Record one delivered steer on the turn: the count, the user item, and
    /// its events (the shared tail of the steer route and the queue's steer
    /// action). The user item announces itself with `item.started` like a
    /// turn's opening message does, so clients settle the steered text
    /// live, not only on replay. `content` is the composed message (prompt
    /// text plus any attachment appendix); `attachments_metadata` carries
    /// the attachment descriptors for clients rendering the settled message.
    async fn record_steer(
        &self,
        thread_id: &str,
        turn_id: &str,
        content: &str,
        attachments_metadata: Option<Value>,
        rpc_id: Option<&str>,
    ) -> Result<TurnRecord> {
        let now = Utc::now();
        let mut turn = self.store.load_turn(turn_id)?;
        turn.steer_count = turn.steer_count.saturating_add(1);
        self.store.save_turn(&turn)?;

        let item = TurnItemRecord {
            schema_version: CURRENT_RUNTIME_SCHEMA_VERSION,
            id: format!("item_{}", &Uuid::new_v4().to_string()[..8]),
            turn_id: turn_id.to_string(),
            kind: TurnItemKind::UserMessage,
            status: TurnItemLifecycleStatus::Completed,
            summary: summarize_text(content, SUMMARY_LIMIT),
            detail: Some(content.to_string()),
            metadata: user_item_metadata(attachments_metadata, rpc_id),
            artifact_refs: Vec::new(),
            started_at: Some(now),
            ended_at: Some(now),
        };
        turn.item_ids.push(item.id.clone());
        self.store.save_item(&item)?;
        self.store.save_turn(&turn)?;

        self.emit_event(
            thread_id,
            Some(turn_id),
            Some(&item.id),
            "turn.steered",
            json!({
                "thread_id": thread_id,
                "turn_id": turn_id,
                "input": content,
            }),
        )
        .await?;
        self.emit_event(
            thread_id,
            Some(turn_id),
            Some(&item.id),
            "item.started",
            json!({ "item": item }),
        )
        .await?;
        self.emit_event(
            thread_id,
            Some(turn_id),
            Some(&item.id),
            "item.completed",
            json!({ "item": item }),
        )
        .await?;

        Ok(turn)
    }

    /// Whether something owns the thread's next turn: an active turn claim,
    /// or an engine turn the claim has not caught up with yet — the
    /// `turn_in_flight` flag clears just before the final `TurnComplete`,
    /// so together they are the honest busy test.
    fn thread_busy(state: &ActiveThreadState) -> bool {
        state.active_turn.is_some() || state.engine.turn_in_flight()
    }

    /// Apply `apply` to the thread's record as it is on disk NOW, save it,
    /// and return it together with `apply`'s own result. Runs under the
    /// `active` lock `mutate_queue` serializes on, with the queue mirrored
    /// from the in-memory state (the mirror owns the queue while the engine
    /// is loaded). Every caller changes one or two known fields; a caller
    /// that wrote its own earlier copy back instead would revert whatever
    /// landed while it waited on an engine load or a model call — most
    /// visibly a `PATCH` answered 200 a moment before.
    async fn update_thread_record<T>(
        &self,
        thread_id: &str,
        apply: impl FnOnce(&mut ThreadRecord) -> T,
    ) -> Result<(ThreadRecord, T)> {
        let active = self.active.lock().await;
        // The same context `get_thread` adds: `map_thread_err` maps it to
        // 404, where the bare read error became a 400.
        let mut thread = self
            .store
            .load_thread(thread_id)
            .with_context(|| format!("Thread not found: {thread_id}"))?;
        if let Some(queue) = active.engines.get(thread_id).map(|state| &state.queue) {
            thread.queue = queue.clone();
        }
        let value = apply(&mut thread);
        self.store.save_thread(&thread)?;
        Ok((thread, value))
    }

    /// Apply one mutation to a loaded thread's queue. The closure sees the
    /// whole per-thread state, so a busy check and the mutation it gates
    /// are one atomic step; returning `Ok(None)` means "nothing changed"
    /// (no persist, no event). The in-memory mirror is authoritative while
    /// the engine is loaded; the thread record is overwritten from it
    /// inside the same `active` lock, so the two homes cannot disagree (the
    /// record load/save takes no store lock — the module's lock-ordering
    /// invariant concerns `store::state`, which only `append_event_blocking`
    /// takes),
    /// and `queue.updated` is emitted after the lock is released.
    async fn mutate_queue<T>(
        &self,
        thread_id: &str,
        mutate: impl FnOnce(&mut ActiveThreadState) -> Result<Option<T>>,
    ) -> Result<Option<T>> {
        let (value, queue) = {
            let mut active = self.active.lock().await;
            let Some(state) = active.engines.get_mut(thread_id) else {
                bail!("Thread engine not loaded");
            };
            let Some(value) = mutate(state)? else {
                return Ok(None);
            };
            let mut thread = self.store.load_thread(thread_id)?;
            thread.queue = state.queue.clone();
            thread.updated_at = Utc::now();
            self.store.save_thread(&thread)?;
            let queue = state.queue.clone();
            touch_lru(&mut active.lru, thread_id);
            (value, queue)
        };
        self.emit_event(
            thread_id,
            None,
            None,
            "queue.updated",
            json!({ "items": queue }),
        )
        .await?;
        Ok(Some(value))
    }

    /// `POST /threads/{id}/queue`: park one prompt, or start it right away
    /// when the thread is idle with nothing waiting — one endpoint for
    /// "send", no check-then-post race for the caller.
    ///
    /// Owns: FIFO order (one item per new turn, drained when the running
    /// turn ends with any outcome — a cancel keeps the queue, upstream
    /// parity), all-or-nothing attachment admission at enqueue time, the
    /// `rpc_id` passthrough, and a `queue.updated` event per mutation.
    ///
    /// Does not do (known limitations): `POST /turns` bypasses queued items
    /// (the queue route is the ordered path); after a process restart the
    /// persisted queue stays idle until the next enqueue or turn end
    /// (resume-idle, upstream inbox parity); queued items carry no per-turn
    /// overrides (their turn takes the thread's defaults); a queue steer
    /// raced by turn completion may be dropped by the engine's stale-steer
    /// discard — the window the REPL's flush and the steer route accept.
    pub async fn enqueue(&self, thread_id: &str, req: EnqueueRequest) -> Result<EnqueueResponse> {
        let text = req.prompt.trim().to_string();
        if text.is_empty() && req.attachments.is_empty() {
            bail!("prompt is required");
        }
        let admitted = admit_prompt(text.clone(), &req.attachments).await?;
        let thread = self.get_thread(thread_id).await?;
        let engine = self.ensure_engine_loaded(&thread).await?;
        let item = QueuedItemRecord {
            schema_version: CURRENT_RUNTIME_SCHEMA_VERSION,
            id: format!("qitem_{}", &Uuid::new_v4().to_string()[..8]),
            text,
            appendix: admitted.appendix,
            image_paths: admitted.image_paths,
            attachments_metadata: admitted.attachments_metadata,
            rpc_id: req.rpc_id,
            input_summary: req
                .input_summary
                .unwrap_or_else(|| summarize_text(&admitted.content, SUMMARY_LIMIT)),
            created_at: Utc::now(),
        };

        // Park unless the thread is idle with nothing waiting. A restored
        // queue (resume-idle) is "something waiting": the new item goes to
        // the tail and the drain starts the oldest first.
        let parked = self
            .mutate_queue(thread_id, |state| {
                if !Self::thread_busy(state) && state.queue.is_empty() {
                    return Ok(None);
                }
                state.queue.push(item.clone());
                Ok(Some(()))
            })
            .await?;
        if parked.is_none() {
            match self.launch_turn(thread, engine, item.turn_launch()).await {
                Ok(turn) => return Ok(EnqueueResponse::Started { turn }),
                // A turn started between the check and the claim: park
                // behind it instead — the item runs when that turn ends.
                Err(err) if err.to_string().contains("already has an active turn") => {
                    self.mutate_queue(thread_id, |state| {
                        state.queue.push(item.clone());
                        Ok(Some(()))
                    })
                    .await?;
                }
                Err(err) => return Err(err),
            }
        }
        // The turn this item waited on may have ended between the check and
        // the park, its own drain finding nothing; drain once more — a
        // no-op while the thread stays busy.
        self.drain_queue(thread_id).await;
        Ok(EnqueueResponse::Queued { item })
    }

    /// Drain the queue once a turn ended. The drain only runs on a loaded
    /// engine, and a `worker_model` PATCH that landed mid-turn retired this
    /// one at the turn's end (`retire_at_turn_end`): with a prompt parked,
    /// the engine is rebuilt first — the next turn reads the new model
    /// either way — so the prompt starts now instead of waiting for the
    /// next enqueue or watcher. `ensure_engine_loaded` spawns this very
    /// monitor, so awaiting it here would make the monitor's future
    /// recursive and no longer `Send` (`spawn_supervised`'s bound); the load
    /// runs on the blocking pool with its awaits driven from there, and
    /// this monitor awaits only the join.
    async fn drain_after_turn(&self, thread_id: &str) {
        if self.active.lock().await.engines.contains_key(thread_id) {
            self.drain_queue(thread_id).await;
            return;
        }
        let thread = match self.get_thread(thread_id).await {
            Ok(thread) if !thread.queue.is_empty() => thread,
            _ => return,
        };
        let manager = Arc::new(self.clone());
        let reloaded = tokio::task::spawn_blocking(move || {
            tokio::runtime::Handle::current().block_on(manager.ensure_engine_loaded(&thread))
        })
        .await
        .unwrap_or_else(|err| Err(anyhow::anyhow!("engine rebuild task failed: {err}")));
        if let Err(err) = reloaded {
            tracing::warn!(
                target: "codesmith_runtime_threads",
                thread = %thread_id,
                "worker-model retirement: engine rebuild for the parked queue failed: {err:#}"
            );
            return;
        }
        self.drain_queue(thread_id).await;
    }

    /// Start the queue's head as a turn if the thread is idle. Runs when a
    /// turn ends and after an enqueue — never at engine load, so a restored
    /// queue waits for the next activity (resume-idle). One item per call:
    /// the launched turn's own end drains the next. Only ever runs on a
    /// loaded engine (its monitor, or an enqueue that just loaded it), so it
    /// takes the engine from the active map — never `ensure_engine_loaded`,
    /// which would make the monitor's future recursive through the spawn.
    async fn drain_queue(&self, thread_id: &str) {
        let (head, engine) = match self
            .mutate_queue(thread_id, |state| {
                if Self::thread_busy(state) || state.queue.is_empty() {
                    return Ok(None);
                }
                Ok(Some((state.queue.remove(0), state.engine.clone())))
            })
            .await
        {
            Ok(Some(popped)) => popped,
            Ok(None) => return,
            Err(err) => {
                tracing::error!("Queue drain on {thread_id} failed: {err:#}");
                return;
            }
        };
        let launched = async {
            let thread = self.get_thread(thread_id).await?;
            self.launch_turn(thread, engine, head.turn_launch()).await
        }
        .await;
        if let Err(err) = launched {
            // Lost the claim to a turn that started in between, or the
            // launch failed: the item goes back to the head — duplicate
            // over loss (a launch that failed after claiming also left a
            // failed turn on record). The next turn end drains it again.
            tracing::warn!("Queue drain on {thread_id} re-parked {}: {err:#}", head.id);
            let reparked = self
                .mutate_queue(thread_id, |state| {
                    state.queue.insert(0, head.clone());
                    Ok(Some(()))
                })
                .await;
            if let Err(err) = reparked {
                tracing::error!(
                    "Queue drain on {thread_id} could not re-park {}: {err:#}",
                    head.id
                );
            }
        }
    }

    /// Resume a restored queue once a client watches the thread's event
    /// stream (resume-idle). A queued item whose engine never loaded (a
    /// serve restart) would otherwise wait for the next prompt or turn end,
    /// even though nothing is running and a watcher is now present to answer
    /// the turn's approvals. A no-op whenever the queue is empty or the
    /// thread is busy.
    pub async fn resume_queued_on_watch(&self, thread_id: &str) -> Result<()> {
        let thread = self.get_thread(thread_id).await?;
        if thread.queue.is_empty() {
            return Ok(());
        }
        self.ensure_engine_loaded(&thread).await?;
        self.drain_queue(thread_id).await;
        Ok(())
    }

    /// `PATCH /threads/{id}/queue/{item_id}`: replace one queued item's
    /// text. A text edit changes only the words — the item's attachments
    /// (appendix, image paths, metadata) stay exactly as enqueued; dropping
    /// them silently thinned a reworded prompt.
    pub async fn edit_queued(
        &self,
        thread_id: &str,
        item_id: &str,
        req: EditQueuedRequest,
    ) -> Result<QueuedItemRecord> {
        let text = req.prompt.trim().to_string();
        if text.is_empty() {
            bail!("edited prompt is required");
        }
        let thread = self.get_thread(thread_id).await?;
        self.ensure_engine_loaded(&thread).await?;
        self.mutate_queue(thread_id, |state| {
            let Some(item) = state.queue.iter_mut().find(|item| item.id == item_id) else {
                bail!("Queue item {item_id} not found on thread {thread_id}");
            };
            item.input_summary = summarize_text(&text, SUMMARY_LIMIT);
            item.text = text;
            Ok(Some(item.clone()))
        })
        .await?
        .context("queue edit returned no item")
    }

    /// `DELETE /threads/{id}/queue/{item_id}`: drop one queued item.
    pub async fn remove_queued(&self, thread_id: &str, item_id: &str) -> Result<QueuedItemRecord> {
        let thread = self.get_thread(thread_id).await?;
        self.ensure_engine_loaded(&thread).await?;
        self.mutate_queue(thread_id, |state| {
            let Some(index) = state.queue.iter().position(|item| item.id == item_id) else {
                bail!("Queue item {item_id} not found on thread {thread_id}");
            };
            Ok(Some(state.queue.remove(index)))
        })
        .await?
        .context("queue remove returned no item")
    }

    /// `POST /threads/{id}/queue/{item_id}/steer`: pull one queued item out
    /// and steer the running turn with it (upstream's queue steer). The pop
    /// is durable before the steer is sent; a steer the engine refuses puts
    /// the item back at the head. Attachments ride along: image store paths
    /// on the steer payload, the appendix folded into the text.
    pub async fn steer_queued(&self, thread_id: &str, item_id: &str) -> Result<TurnRecord> {
        let thread = self.get_thread(thread_id).await?;
        self.ensure_engine_loaded(&thread).await?;
        let (item, turn_id, engine) = self
            .mutate_queue(thread_id, |state| {
                let Some(turn_id) = state.active_turn.as_ref().map(|turn| turn.turn_id.clone())
                else {
                    bail!("No active turn on thread {thread_id}");
                };
                let Some(index) = state.queue.iter().position(|item| item.id == item_id) else {
                    bail!("Queue item {item_id} not found on thread {thread_id}");
                };
                Ok(Some((
                    state.queue.remove(index),
                    turn_id,
                    state.engine.clone(),
                )))
            })
            .await?
            .context("queue steer returned no item")?;
        // The steered message is the item's composed turn content — the same
        // text a drained turn would open with, attachments included (image
        // store paths on the steer payload, appendix folded into the text).
        let content = item.turn_content();
        if let Err(err) = engine
            .steer(SteerInput {
                text: content.clone(),
                image_paths: item.image_paths.clone(),
            })
            .await
        {
            // The steer never reached the engine: nothing is lost, the item
            // goes back to the head (the REPL's flush rule).
            self.mutate_queue(thread_id, |state| {
                state.queue.insert(0, item.clone());
                Ok(Some(()))
            })
            .await?;
            bail!("Failed to steer turn: {err}");
        }
        self.record_steer(
            thread_id,
            &turn_id,
            &content,
            item.attachments_metadata.clone(),
            item.rpc_id.as_deref(),
        )
        .await
    }

    pub async fn compact_thread(
        &self,
        thread_id: &str,
        req: CompactThreadRequest,
    ) -> Result<TurnRecord> {
        let thread = self.get_thread(thread_id).await?;
        let engine = self.ensure_engine_loaded(&thread).await?;

        let now = Utc::now();
        let turn_id = format!("turn_{}", &Uuid::new_v4().to_string()[..8]);
        let mut turn = TurnRecord {
            schema_version: CURRENT_RUNTIME_SCHEMA_VERSION,
            id: turn_id.clone(),
            thread_id: thread_id.to_string(),
            status: RuntimeTurnStatus::InProgress,
            input_summary: req
                .reason
                .as_deref()
                .map(|s| summarize_text(s, SUMMARY_LIMIT))
                .unwrap_or_else(|| "Manual context compaction".to_string()),
            created_at: now,
            started_at: Some(now),
            ended_at: None,
            duration_ms: None,
            usage: None,
            error: None,
            end_reason: None,
            item_ids: Vec::new(),
            steer_count: 0,
            tool_catalog: None,
            base_url: None,
            model: None,
        };

        // Check-and-claim under one lock (see `start_turn`). A compaction
        // turn announces itself with no `TurnStarted`; the event reader
        // attributes its first event to this claim.
        {
            let mut active = self.active.lock().await;
            let Some(state) = active.engines.get_mut(thread_id) else {
                bail!("Thread engine not loaded");
            };
            if state.active_turn.is_some() {
                bail!("Thread already has an active turn");
            }
            state.active_turn = Some(ActiveTurnState {
                turn_id: turn_id.clone(),
                interrupt_requested: false,
                auto_approve: thread.auto_approve,
                trust_mode: thread.trust_mode,
            });
            touch_lru(&mut active.lru, thread_id);
        }

        let launched: Result<()> = async {
            self.store.save_turn(&turn)?;
            self.update_thread_record(thread_id, |thread| {
                thread.latest_turn_id = Some(turn_id.clone());
                thread.updated_at = now;
            })
            .await?;

            self.emit_event(
                thread_id,
                Some(&turn_id),
                None,
                "turn.started",
                json!({ "turn": turn.clone(), "manual_compaction": true }),
            )
            .await?;

            engine
                .send(Op::CompactContext)
                .await
                .map_err(|e| anyhow!("Failed to trigger compaction: {e}"))
        }
        .await;
        if let Err(err) = launched {
            self.release_claim(thread_id, &turn_id).await;
            turn.status = RuntimeTurnStatus::Failed;
            turn.error = Some(err.to_string());
            turn.ended_at = Some(Utc::now());
            let _ = self.store.save_turn(&turn);
            return Err(err);
        }

        Ok(turn)
    }

    pub fn events_since(
        &self,
        thread_id: &str,
        since_seq: Option<u64>,
    ) -> Result<Vec<RuntimeEventRecord>> {
        self.store.events_since(thread_id, since_seq)
    }

    async fn ensure_engine_loaded(&self, thread: &ThreadRecord) -> Result<EngineHandle> {
        if thread.is_subagent() {
            bail!(
                "Child session {} is a replacement record (not resumable); it has no engine. \
                 Use /v1/subagents/{}/input for a running continuable child.",
                thread.id,
                thread.id
            );
        }
        {
            let mut active = self.active.lock().await;
            if let Some(engine) = active
                .engines
                .get(thread.id.as_str())
                .map(|state| state.engine.clone())
            {
                touch_lru(&mut active.lru, &thread.id);
                return Ok(engine);
            }
        }

        let runtime_services = crate::tools::spec::RuntimeToolServices {
            task_manager: self
                .task_manager
                .lock()
                .ok()
                .and_then(|slot| slot.clone())
                .map(wrap_task_manager),
            automations: self
                .automations
                .lock()
                .ok()
                .and_then(|slot| slot.clone())
                .map(wrap_automation_manager),
            task_data_dir: Some(self.manager_cfg.task_data_dir.clone()),
            active_task_id: thread.task_id.clone(),
            active_thread_id: Some(thread.id.clone()),
            shell_manager: None,
            hook_executor: None,
            handle_store: crate::tools::handle::new_shared_handle_store(),
            rlm_sessions: crate::rlm::session::new_shared_rlm_session_store(),
            task_v2_manager: None,
            task_mailbox: None,
            team_context: None,
            permission_request_registry: None,
            background_task_registry: None,
            team_sender: None,
            notifier: Some(crate::notifications::wrap_notifier()),
            // Background threads build their own engine context; the code
            // index service attaches per-workspace in the main session
            // (IndexManager wiring).
            index_service: None,
        };
        // Seed the engine's goal from the thread journal: the latest durable goal
        // tool result survives an engine reload. Only an active or completed
        // goal is restored — a paused/blocked goal must not be resumed by a
        // reload (the model or the desktop deliberately stopped it).
        let goal_state = self
            .store
            .goal_items_for_thread(&thread.id)
            .map_err(|err| {
                tracing::warn!(
                    target: "codesmith_runtime_threads",
                    thread = %thread.id,
                    "goal journal scan failed: {err:#}"
                );
                err
            })
            .ok()
            .and_then(|items| goal_seed_from_items(&items))
            .map(|(objective, budget, completed)| {
                new_shared_goal_state_from_host(Some(objective), budget, completed)
            })
            .unwrap_or_else(new_shared_goal_state);
        let engine_cfg = self
            .thread_engine_config(thread, goal_state.clone())
            .await?;

        let engine = spawn_engine(
            engine_cfg,
            &self.config,
            crate::core::engine::EngineHost {
                runtime_services,
                hooks: None,
                // One engine per thread, one private policy store per
                // engine: a thread's mod-policy flush must not clobber
                // another thread's set. The process default stays whatever
                // a single-engine host, if any, published.
                policy_store: Some(codesmith_agent::policy::PolicyStore::new()),
                ..Default::default()
            },
        );

        let turns = self.store.list_turns_for_thread(&thread.id)?;
        // A session-backed thread loads the canonical transcript — tool
        // calls and compaction edits included — rather than the lossy
        // text-only projection the turn records hold. Threads with no saved
        // session (a host without the store, or a pre-write-back thread)
        // keep the old reconstruction path.
        let (session_messages, sys_prompt) = match self.load_saved_session(&thread.id).await {
            Some(saved) => {
                let system_prompt = saved
                    .system_prompt
                    .as_ref()
                    .map(|text| SystemPrompt::Text(text.clone()))
                    .or_else(|| {
                        thread
                            .system_prompt
                            .as_ref()
                            .map(|text| SystemPrompt::Text(text.clone()))
                    });
                (saved.messages, system_prompt)
            }
            None => (
                self.reconstruct_messages_from_turns(&turns)?,
                thread
                    .system_prompt
                    .as_ref()
                    .map(|s| SystemPrompt::Text(s.clone())),
            ),
        };
        // Stored turns were written by another engine (often another
        // process): their RLM contexts, handles, background work and file
        // reads are not loaded here, and the next turn tells the model so.
        let resumed = !session_messages.is_empty();
        if resumed || sys_prompt.is_some() {
            engine
                .send(Op::SyncSession {
                    session_id: None,
                    messages: session_messages,
                    system_prompt: sys_prompt,
                    system_prompt_override: thread.system_prompt.is_some(),
                    model: thread.model.clone(),
                    workspace: thread.workspace.clone(),
                })
                .await
                .map_err(|e| anyhow!("Failed to sync thread session: {e}"))?;
            if resumed {
                engine
                    .send(Op::SessionResumed)
                    .await
                    .map_err(|e| anyhow!("Failed to mark the thread resumed: {e}"))?;
            }
        }

        let mut active = self.active.lock().await;
        // Two callers can pass the loaded check above and each build an
        // engine (the build spans awaits). One engine per thread: the
        // later build stands down and both share the first. Replacing the
        // entry instead orphaned the first engine — its reader never
        // exited, and a turn claimed on it ran with no journal.
        if let Some(loaded) = active
            .engines
            .get(thread.id.as_str())
            .map(|state| state.engine.clone())
        {
            drop(active);
            let _ = engine.send(Op::Shutdown).await;
            return Ok(loaded);
        }
        let evicted = enforce_lru_capacity(&mut active, self.manager_cfg.max_active_threads);
        active.engines.insert(
            thread.id.clone(),
            ActiveThreadState {
                engine: engine.clone(),
                active_turn: None,
                // Seed the mirror from the record; a restored queue stays
                // idle until the next enqueue or turn end (resume-idle).
                queue: thread.queue.clone(),
                goal_state: goal_state.clone(),
                retire_at_turn_end: false,
            },
        );
        touch_lru(&mut active.lru, &thread.id);
        drop(active);
        for handle in evicted {
            let _ = handle.send(Op::Shutdown).await;
        }
        // The thread's single event reader (round 10 TODO-69b, round 12
        // TODO-78): owns the engine's event channel for the engine's whole
        // life, attributes each turn to its claim or materializes it as an
        // idle-wake record, and forwards idle-time background events into
        // the thread's event stream.
        {
            let manager = Arc::new(self.clone());
            let thread = thread.clone();
            let engine = engine.clone();
            codesmith_agent_runtime::utils::spawn_supervised(
                "thread-idle-monitor",
                std::panic::Location::caller(),
                async move {
                    manager.run_idle_monitor(thread, engine).await;
                },
            );
        }
        Ok(engine)
    }

    /// The `EngineConfig` one runtime thread's engine is built from.
    ///
    /// The Agent posture's standing rule on ordinary workspace file writes
    /// is on for every runtime thread: the desktop's `workspace-write` preset
    /// (thread mode `agent`, `auto_approve: false`) promised it by name, and
    /// `tool_setup` scopes the flag to `Agent` + `Suggest` — a write to a
    /// path outside the workspace, under `.git/` or in the agent control
    /// plane still asks (`ToolContext::is_unprompted_workspace_write`).
    async fn thread_engine_config(
        &self,
        thread: &ThreadRecord,
        goal_state: SharedGoalState,
    ) -> Result<EngineConfig> {
        // Provider-neutral automatic compaction is enabled by default so
        // smaller-context thread engines compact before provider hard limits.
        let compaction = CompactionConfig {
            enabled: true,
            model: thread.model.clone(),
            token_threshold: self.config.compaction_threshold(&thread.model),
            strategy: self.config.compaction_strategy(),
            summary_model: self.config.compaction_summary_model(),
            ..Default::default()
        };
        let network_policy = Some(self.config.network_policy_decider());
        let lsp_config = self
            .config
            .lsp
            .clone()
            .map(crate::config::LspConfigToml::into_runtime);
        let settings = crate::settings::Settings::load_off_runtime()
            .await
            .unwrap_or_default();
        let engine_cfg = EngineConfig {
            model: thread.model.clone(),
            context_window_override: self.config.context_window_override(),
            workspace: thread.workspace.clone(),
            allow_shell: thread.allow_shell,
            trust_mode: thread.trust_mode,
            // Round 10 TODO-69b — on together with the per-thread idle
            // monitor below: the monitor owns the engine's event channel
            // while no client turn is running.
            idle_wake: true,
            unprompted_workspace_writes: true,
            turn_executor: self.config.turn_executor_id(),
            rhai_loop: self.config.rhai_loop_settings(),
            notes_path: self.config.notes_path(),
            mcp_config_path: self.config.mcp_config_path(),
            skills_dir: self.config.skills_dir(),
            instructions: self
                .config
                .instructions_paths()
                .into_iter()
                .map(Into::into)
                .collect(),
            override_system_prompt: self.config.system_prompt_override_text(),
            custom_system_prompt: None,
            coordinator_system_prompt: None,
            agent_system_prompt: None,
            append_system_prompts: self
                .config
                .append_system_prompt_paths()
                .into_iter()
                .map(crate::prompts::PromptAppendSource::file)
                .collect(),
            cache_breaker: None,
            project_context_pack_enabled: self.config.project_context_pack_enabled(),
            translation_enabled: false,
            show_thinking: settings.show_thinking,
            is_simple: settings.is_simple,
            personality: self.config.personality(),
            // Unattended scheduled runs are bounded well below the
            // interactive engine default: nobody is watching a scheduled
            // run to interrupt a runaway loop, so the step cap is what
            // protects unattended spend. Operators can raise it with
            // `[automations] max_steps`.
            max_steps: self
                .config
                .automation_max_steps()
                .unwrap_or(crate::config::AUTOMATION_DEFAULT_MAX_STEPS),
            max_subagents: self.config.max_subagents().clamp(1, MAX_SUBAGENTS),
            features: self.config.features(),
            parse_gate: self.config.edit_config().parse_gate_enabled(),
            compaction,
            cycle: crate::cycle_manager::CycleConfig::default(),
            capacity: crate::core::capacity::capacity_controller_config_from_app(&self.config),
            todos: new_shared_todo_list(),
            plan_state: new_shared_plan_state(),
            plan_mode_state: crate::tools::plan_mode::new_shared_plan_mode_state(),
            task_v2_manager: None,
            goal_state: goal_state.clone(),
            worktree_state: crate::tools::worktree::new_shared_worktree_session_state(),
            max_spawn_depth: self.config.max_spawn_depth(),
            network_policy,
            snapshots_enabled: self.config.snapshots_config().is_enabled(),
            snapshots_max_workspace_bytes: self
                .config
                .snapshots_config()
                .max_workspace_gb
                .saturating_mul(1024 * 1024 * 1024),
            lsp_config,
            // The thread's own secondary model (a workspace preference the
            // desktop applied at create or PATCH) over the global key.
            subagent_worker_model: thread
                .worker_model
                .clone()
                .or_else(|| self.config.worker_model()),
            subagent_executor_overrides: self.config.subagent_executor_overrides(),
            auto_route: self.config.auto_route_context(),
            subagent_api_timeout: std::time::Duration::from_secs(
                self.config.subagent_api_timeout_secs(),
            ),
            workflow_timeout: std::time::Duration::from_secs(self.config.workflow_timeout_secs()),
            workflow_max_agents: self.config.workflow_max_agents(),
            // The thread's workflow-run recorder: the engine's runs append
            // `workflow.*` events to this thread's stream (the desktop's
            // workflow-run panel folds them).
            workflow_recorder: Some(Self::workflow_run_recorder(
                Arc::clone(&self.store),
                thread.id.clone(),
            )),
            stream_idle_timeout: std::time::Duration::from_secs(
                self.config.stream_idle_timeout_secs(),
            ),
            stream_idle_retry_increment: std::time::Duration::from_secs(
                self.config.stream_idle_retry_increment_secs(),
            ),
            result_claim_verifier: self.config.result_claim_verifier(),
            subagent_inherit_full_registry: self.config.subagent_inherit_full_registry(),
            subagent_external_provider: crate::tools::subagent::headless::provider_from_config(
                &self.config,
            )?,
            // Runtime API threads: the thread store's event stream is the
            // authoritative record (TODO-20), so no session journal.
            session_journal: None,
            // Sub-agent conversations live in the same store under
            // `origin = "subagent"` child threads.
            child_session_journal: Some(Arc::new(
                subagent_journal::RuntimeChildJournalFactory::new(Arc::clone(&self.store)),
            )),
            session_id: None,
            prefer_bwrap: self.config.prefer_bwrap.unwrap_or(false),
            sandbox_runtime: self.config.sandbox_runtime_config(),
            memory_enabled: self.config.memory_enabled(),
            memory_path: self.config.memory_path(),
            kod_enabled: self.config.kod_enabled(),
            memory_dir: self.config.memory_dir(),
            memory_excludes: self.config.memory_excludes(),
            vision_config: self.config.vision_model_config(),
            strict_tool_mode: self.config.strict_tool_mode.unwrap_or(false),
            goal_objective: None,
            allowed_tools: None,
            blocked_tools: Vec::new(),
            locale_tag: crate::localization::resolve_locale(&settings.locale)
                .tag()
                .to_string(),
            workshop: self.config.workshop.clone(),
            web_service: Some(self.config.web_service()?),
            // Background threads run without the code index in v1; the
            // service attaches to the main session's ToolContext only.
            index_enabled: false,
            tools_always_load: self.config.tools_always_load(),
            progressive_disclosure: self.config.tools_progressive_disclosure(),
            disabled_tools: crate::capabilities::effective_disabled(self.config.tools.as_ref())
                .map_err(anyhow::Error::msg)?,
            tools: self.config.tools.clone(),
            team_context: None,
            file_freshness_tracker:
                codesmith_agent_runtime::tools::freshness::FileFreshnessTracker::new(),
            // Runtime-thread (API) engines don't carry a telemetry sink yet
            // (Plan 06 / 6.1 wires the interactive path only); capacity
            // events from these engines are dropped — the safe opt-in default.
            telemetry_sink: None,
            // The board digest provider installs in `build_engine` (it owns
            // the host's store + manager); `None` here is just the literal's
            // completeness.
            open_tickets_note: None,
        };
        Ok(engine_cfg)
    }

    /// The live goal state of one thread, loading its engine when evicted.
    async fn goal_state_for(&self, thread_id: &str) -> Result<SharedGoalState> {
        let thread = self.get_thread(thread_id).await?;
        self.ensure_engine_loaded(&thread).await?;
        let active = self.active.lock().await;
        active
            .engines
            .get(thread_id)
            .map(|state| state.goal_state.clone())
            .ok_or_else(|| anyhow!("thread {thread_id} is no longer loaded"))
    }

    /// Read the current goal **without** loading an evicted engine. Answers
    /// `(loaded, goal)`: `loaded: false` means the caller should fall back to
    /// the durable journal (viewing a session must not spawn an engine);
    /// `loaded: true, goal: None` means the engine's goal state is empty
    /// (after a clear, or before the first create).
    pub async fn goal_peek(&self, thread_id: &str) -> Result<(bool, Option<Value>)> {
        self.get_thread(thread_id).await?;
        let active = self.active.lock().await;
        let Some(state) = active
            .engines
            .get(thread_id)
            .map(|state| state.goal_state.clone())
        else {
            return Ok((false, None));
        };
        let guard = state
            .lock()
            .map_err(|_| anyhow!("goal state lock poisoned"))?;
        Ok((true, goal_view_json(&guard)))
    }

    /// Apply one desktop GoalBar mutation to the live goal state. The engine
    /// reads the same shared state at prompt/round time, so an edit, pause,
    /// resume or clear takes effect on the next turn without a model call.
    ///
    /// Known limitation: this control state is process-local (the journal
    /// records model-tool changes only); an engine eviction restores the
    /// latest journaled active/completed goal. The desktop bridge persists
    /// its pause/clear overlay and re-applies it before a prompt, so that
    /// host survives the eviction; a client that does not carry the overlay
    /// (the CLI, a foreign HTTP caller) still loses the stop.
    pub async fn apply_goal_action(
        &self,
        thread_id: &str,
        action: GoalAction,
    ) -> Result<Option<Value>> {
        let state = self.goal_state_for(thread_id).await?;
        let mut guard = state
            .lock()
            .map_err(|_| anyhow!("goal state lock poisoned"))?;
        match action {
            GoalAction::Clear => guard.clear(),
            GoalAction::Pause => {
                if !guard.is_active() {
                    bail!("no active goal to pause");
                }
                guard.pause("paused from the desktop");
            }
            GoalAction::Resume => {
                guard.resume(None).map_err(anyhow::Error::msg)?;
            }
            GoalAction::Edit {
                objective,
                token_budget,
            } => {
                let objective = objective.trim().to_string();
                if objective.is_empty() {
                    bail!("a goal objective cannot be empty");
                }
                guard.edit(objective, token_budget);
            }
        }
        Ok(goal_view_json(&guard))
    }

    /// Materialize a turn record for an idle-wake synthesized turn (round 10
    /// TODO-69b) and drive it with `monitor_turn` inline. The engine decided
    /// to synthesize (`TurnStarted { synthesized: true }`), so the turn IS
    /// running: a client claim that landed in the meantime is not a race to
    /// arbitrate — its op queues behind this turn — so the claim is parked
    /// for the duration and handed back afterwards.
    async fn run_idle_wake_turn(
        self: &Arc<Self>,
        thread: &ThreadRecord,
        engine: EngineHandle,
        started: EngineEvent,
    ) -> Result<String> {
        // The reader was spawned with a copy of the record; a `PATCH` since
        // then — `auto_approve` turned off, most importantly — must govern
        // this turn too. (`update_thread` also records a posture `PATCH`
        // with `Op::ChangeMode`, so the engine's own posture follows from
        // the next turn on. This read still covers a turn that was already
        // running, and `remember_thread_auto_approve`, which flips the
        // record without telling the engine.)
        let fresh = self.get_thread(&thread.id).await?;
        let thread = &fresh;
        let now = Utc::now();
        let turn_id = format!("turn_{}", &Uuid::new_v4().to_string()[..8]);
        let mut turn = TurnRecord {
            schema_version: CURRENT_RUNTIME_SCHEMA_VERSION,
            id: turn_id.clone(),
            thread_id: thread.id.clone(),
            status: RuntimeTurnStatus::InProgress,
            input_summary: "idle wake: background completion".to_string(),
            created_at: now,
            started_at: Some(now),
            ended_at: None,
            duration_ms: None,
            usage: None,
            error: None,
            end_reason: None,
            item_ids: Vec::new(),
            steer_count: 0,
            tool_catalog: None,
            base_url: None,
            model: None,
        };

        // Marker user item: the engine's real wake message (and the drained
        // completion sentinels) live in the engine session; the turn record
        // carries a faithful placeholder so transcript reconstruction on a
        // lazy reload keeps the turn's shape.
        let item_id = format!("item_{}", &Uuid::new_v4().to_string()[..8]);
        let item = TurnItemRecord {
            schema_version: CURRENT_RUNTIME_SCHEMA_VERSION,
            id: item_id.clone(),
            turn_id: turn_id.clone(),
            kind: TurnItemKind::UserMessage,
            status: TurnItemLifecycleStatus::Completed,
            summary: "idle wake".to_string(),
            detail: Some(
                "(idle wake: a background sub-agent completed while the thread was idle)"
                    .to_string(),
            ),
            metadata: None,
            artifact_refs: Vec::new(),
            started_at: Some(now),
            ended_at: Some(now),
        };
        turn.item_ids.push(item_id.clone());
        self.store.save_item(&item)?;
        self.store.save_turn(&turn)?;

        let parked_claim = {
            let mut active = self.active.lock().await;
            let Some(state) = active.engines.get_mut(thread.id.as_str()) else {
                bail!("Thread engine not loaded");
            };
            let parked = state.active_turn.replace(ActiveTurnState {
                turn_id: turn_id.clone(),
                interrupt_requested: false,
                auto_approve: thread.auto_approve,
                trust_mode: thread.trust_mode,
            });
            touch_lru(&mut active.lru, thread.id.as_str());
            parked
        };

        self.emit_event(
            thread.id.as_str(),
            Some(&turn_id),
            None,
            "turn.started",
            json!({ "turn": turn, "idle_wake": true }),
        )
        .await?;

        let monitored = self
            .monitor_turn(thread.id.clone(), turn_id.clone(), engine, Some(started))
            .await;
        if let Err(err) = monitored {
            tracing::error!("Idle-wake turn monitor failed: {err}");
        }
        // `monitor_turn` cleared this turn's own claim; hand a parked client
        // claim back so its queued op is attributed when the engine runs it.
        if let Some(claim) = parked_claim {
            let mut active = self.active.lock().await;
            if let Some(state) = active.engines.get_mut(thread.id.as_str())
                && state.active_turn.is_none()
            {
                state.active_turn = Some(claim);
            }
        }
        // No parked claim left holding the slot: queued prompts may start
        // now (a parked claim makes `drain_queue` a no-op — its own op runs
        // first).
        self.drain_queue(thread.id.as_str()).await;
        Ok(turn_id)
    }

    /// The thread's single event reader (round 10 TODO-69b, round 12
    /// TODO-78). Owns the engine's event channel for the engine's whole
    /// life and attributes each engine turn by what the engine says about
    /// it, not by inference from the claim state:
    ///
    /// - `TurnStarted { synthesized: true }` is an idle-wake turn the engine
    ///   decided to run — materialized as a first-class turn record and
    ///   driven by `monitor_turn` inline; a pending client claim is parked
    ///   for the duration (its op queues behind the synthesized turn).
    /// - `TurnStarted { synthesized: false }` is the engine running the
    ///   claimed client turn; `monitor_turn` drives it from this event on.
    /// - Any other event while a claim is pending belongs to a claimed turn
    ///   that announces itself with no `TurnStarted` (manual compaction
    ///   emits only its `TurnComplete`); `monitor_turn` starts from it.
    /// - Otherwise the event is idle-time background traffic (sub-agent
    ///   completions, statuses) and is forwarded into the thread's event
    ///   stream instead of leaking into the next turn's item log.
    ///
    /// One reader means no park/hand-off race, no lifecycle emitted on a
    /// monitor's behalf, and no arbitration between an idle wake and a
    /// client claim. Exits when the engine's event channel closes (LRU
    /// eviction sends `Op::Shutdown` and drops the engine).
    async fn run_idle_monitor(self: Arc<Self>, thread: ThreadRecord, engine: EngineHandle) {
        loop {
            let event = {
                let mut rx = engine.rx_event.write().await;
                rx.recv().await
            };
            let Some(event) = event else {
                return;
            };
            let claimed = {
                let active = self.active.lock().await;
                active
                    .engines
                    .get(thread.id.as_str())
                    .and_then(|state| state.active_turn.as_ref().map(|t| t.turn_id.clone()))
            };
            match (event, claimed) {
                (
                    started @ EngineEvent::TurnStarted {
                        synthesized: true, ..
                    },
                    _,
                ) => {
                    if let Err(err) = self
                        .run_idle_wake_turn(&thread, engine.clone(), started)
                        .await
                    {
                        tracing::error!("Idle-wake turn failed to record: {err}");
                    }
                }
                (EngineEvent::TurnStarted { turn_id, .. }, None) => {
                    // Only `start_turn` sends `Op::SendMessage`, so a real
                    // turn without a claim means the claim was released
                    // underneath it; say so rather than inventing a record.
                    tracing::error!(
                        "engine turn {turn_id} on thread {} started with no claimed runtime \
                         turn; its events are forwarded as background traffic",
                        thread.id
                    );
                }
                (first, Some(turn_id)) => {
                    if let Err(err) = self
                        .monitor_turn(thread.id.clone(), turn_id, engine.clone(), Some(first))
                        .await
                    {
                        tracing::error!("Failed to monitor turn: {err}");
                    }
                    // The claim is released (any outcome); queued prompts
                    // may start now, one per turn.
                    self.drain_after_turn(thread.id.as_str()).await;
                }
                // A decision the engine is blocked on, with no runtime turn to
                // route it to: answer fail-closed rather than leave the engine
                // waiting — the same answer `monitor_turn` gives when the
                // claim vanished under it.
                (EngineEvent::ApprovalRequired { id, .. }, None)
                | (EngineEvent::PathAccessRequired { id, .. }, None)
                | (EngineEvent::ElevationRequired { tool_id: id, .. }, None) => {
                    let _ = engine.deny_tool_call(id).await;
                }
                (EngineEvent::UserInputRequired { id, .. }, None) => {
                    let _ = engine.cancel_user_input(id).await;
                }
                (EngineEvent::AgentComplete { id, result }, None) => {
                    let _ = self
                        .emit_event(
                            thread.id.as_str(),
                            None,
                            None,
                            "background.agent_completed",
                            json!({ "id": id, "summary": summarize_text(&result, SUMMARY_LIMIT) }),
                        )
                        .await;
                }
                (EngineEvent::Status { message }, None) => {
                    let _ = self
                        .emit_event(
                            thread.id.as_str(),
                            None,
                            None,
                            "background.status",
                            json!({ "message": message }),
                        )
                        .await;
                }
                (_, None) => {}
            }
        }
    }

    fn reconstruct_messages_from_turns(&self, turns: &[TurnRecord]) -> Result<Vec<Message>> {
        let mut messages = Vec::new();
        for turn in turns {
            let items = self.store.list_items_for_turn(&turn.id)?;
            for item in items {
                match item.kind {
                    TurnItemKind::UserMessage => {
                        let text = item.detail.unwrap_or(item.summary);
                        messages.push(Message {
                            role: "user".to_string(),
                            content: vec![ContentBlock::Text {
                                text,
                                cache_control: None,
                            }],
                        });
                    }
                    TurnItemKind::AgentMessage => {
                        let text = item.detail.unwrap_or(item.summary);
                        messages.push(Message {
                            role: "assistant".to_string(),
                            content: vec![ContentBlock::Text {
                                text,
                                cache_control: None,
                            }],
                        });
                    }
                    _ => {}
                }
            }
        }
        Ok(messages)
    }

    /// Drive one runtime turn from the engine's events until its
    /// `TurnComplete`. Called inline by the thread's single event reader
    /// (`run_idle_monitor`); `first` is the event that reader already took
    /// off the channel when it decided this turn owns what follows.
    async fn monitor_turn(
        &self,
        thread_id: String,
        turn_id: String,
        engine: EngineHandle,
        mut first: Option<EngineEvent>,
    ) -> Result<()> {
        let mut current_message_item: Option<(String, String)> = None;
        let mut current_reasoning_item: Option<(String, String)> = None;
        // A settled message whose `item.completed` emission is deferred: the
        // turn's usage arrives only with `TurnComplete`, and attaching it to
        // this payload (where GUI clients read per-turn accounting) must not
        // reorder the journal — the next relayed engine event flushes it
        // first, and the turn end flushes it last, with the usage.
        let mut pending_message_emit: Option<(String, Value)> = None;
        let mut tool_items: HashMap<String, String> = HashMap::new();
        let mut compaction_items: HashMap<String, String> = HashMap::new();
        let mut turn_usage: Option<Usage> = None;
        // Event-sourcing slice 2 — the turn's request envelope.
        let mut turn_tool_catalog: Option<Vec<crate::models::Tool>> = None;
        let mut turn_base_url: Option<String> = None;
        let mut turn_reported_model = None;
        let mut turn_status = RuntimeTurnStatus::Completed;
        let mut turn_error: Option<String> = None;
        let mut turn_end_reason: Option<TurnEndReason> = None;
        // The last settled transcript the engine reported. `SessionUpdated`
        // carries the Arc-shared AppendLog snapshot, so keeping the latest is
        // free; the turn end writes it back to the session store.
        let mut transcript: Option<(Arc<Vec<Message>>, Option<SystemPrompt>)> = None;
        // This turn's row in `codesmith dashboard`, for the turn's whole
        // life; `exec` has one per run.
        let row = self.open_turn_row(&thread_id, &turn_id, &engine).await;

        loop {
            let event = match first.take() {
                Some(event) => Some(event),
                None => {
                    let mut rx = engine.rx_event.write().await;
                    rx.recv().await
                }
            };
            let Some(event) = event else {
                if self
                    .is_interrupt_requested(&thread_id, &turn_id)
                    .await
                    .unwrap_or(false)
                {
                    turn_status = RuntimeTurnStatus::Interrupted;
                }
                break;
            };

            // Flush a deferred message completion before anything else emits
            // (preserving journal order) — except for `TurnComplete`, whose
            // handler breaks the loop and lets the post-loop flush attach the
            // turn's usage to this very payload, and except for the events
            // this loop ignores: they emit nothing, so the completion keeps
            // waiting for that usage.
            if !matches!(event, EngineEvent::TurnComplete { .. })
                && !ignored_by_turn_loop(&event)
                && let Some((pending_id, pending_item)) = pending_message_emit.take()
            {
                self.emit_event(
                    &thread_id,
                    Some(&turn_id),
                    Some(&pending_id),
                    "item.completed",
                    json!({ "item": pending_item }),
                )
                .await?;
            }

            // The row follows the transcript and the sub-agent record; the
            // stream deltas and tool traffic between them leave it to the
            // heartbeat.
            let row_stale = matches!(
                &event,
                EngineEvent::SessionUpdated { .. }
                    | EngineEvent::AgentSpawned { .. }
                    | EngineEvent::AgentProgress { .. }
                    | EngineEvent::AgentComplete { .. }
            );

            match event {
                EngineEvent::TurnStarted { .. } => {
                    self.emit_event(
                        &thread_id,
                        Some(&turn_id),
                        None,
                        "turn.lifecycle",
                        json!({ "status": "in_progress" }),
                    )
                    .await?;
                }
                EngineEvent::MessageStarted { .. } => {
                    let item_id = format!("item_{}", &Uuid::new_v4().to_string()[..8]);
                    let item = TurnItemRecord {
                        schema_version: CURRENT_RUNTIME_SCHEMA_VERSION,
                        id: item_id.clone(),
                        turn_id: turn_id.clone(),
                        kind: TurnItemKind::AgentMessage,
                        status: TurnItemLifecycleStatus::InProgress,
                        summary: String::new(),
                        detail: Some(String::new()),
                        metadata: None,
                        artifact_refs: Vec::new(),
                        started_at: Some(Utc::now()),
                        ended_at: None,
                    };
                    self.store.save_item(&item)?;
                    self.attach_item_to_turn(&turn_id, &item.id)?;
                    self.emit_event(
                        &thread_id,
                        Some(&turn_id),
                        Some(&item_id),
                        "item.started",
                        json!({ "item": item }),
                    )
                    .await?;
                    current_message_item = Some((item_id, String::new()));
                }
                EngineEvent::MessageDelta { content, .. } => {
                    if let Some((item_id, text)) = current_message_item.as_mut() {
                        text.push_str(&content);
                        self.emit_event(
                            &thread_id,
                            Some(&turn_id),
                            Some(item_id),
                            "item.delta",
                            json!({ "delta": content, "kind": "agent_message" }),
                        )
                        .await?;
                    }
                }
                EngineEvent::MessageComplete { .. } => {
                    if let Some((item_id, text)) = current_message_item.take() {
                        let mut item = self.store.load_item(&item_id)?;
                        item.status = TurnItemLifecycleStatus::Completed;
                        item.summary = summarize_text(&text, SUMMARY_LIMIT);
                        item.detail = Some(text);
                        item.ended_at = Some(Utc::now());
                        self.store.save_item(&item)?;
                        // The store settles now; the emission defers (see
                        // `pending_message_emit`) so the completion payload
                        // can carry the turn's usage when the turn ends here.
                        pending_message_emit =
                            Some((item_id, serde_json::to_value(&item).unwrap_or_default()));
                    }
                }
                EngineEvent::ThinkingStarted { .. } => {
                    let item_id = format!("item_{}", &Uuid::new_v4().to_string()[..8]);
                    let item = TurnItemRecord {
                        schema_version: CURRENT_RUNTIME_SCHEMA_VERSION,
                        id: item_id.clone(),
                        turn_id: turn_id.clone(),
                        kind: TurnItemKind::AgentReasoning,
                        status: TurnItemLifecycleStatus::InProgress,
                        summary: String::new(),
                        detail: Some(String::new()),
                        metadata: None,
                        artifact_refs: Vec::new(),
                        started_at: Some(Utc::now()),
                        ended_at: None,
                    };
                    self.store.save_item(&item)?;
                    self.attach_item_to_turn(&turn_id, &item.id)?;
                    self.emit_event(
                        &thread_id,
                        Some(&turn_id),
                        Some(&item_id),
                        "item.started",
                        json!({ "item": item }),
                    )
                    .await?;
                    current_reasoning_item = Some((item_id, String::new()));
                }
                EngineEvent::ThinkingDelta { content, .. } => {
                    if let Some((item_id, text)) = current_reasoning_item.as_mut() {
                        text.push_str(&content);
                        self.emit_event(
                            &thread_id,
                            Some(&turn_id),
                            Some(item_id),
                            "item.delta",
                            json!({ "delta": content, "kind": "agent_reasoning" }),
                        )
                        .await?;
                    }
                }
                EngineEvent::ThinkingComplete { .. } => {
                    if let Some((item_id, text)) = current_reasoning_item.take() {
                        let mut item = self.store.load_item(&item_id)?;
                        item.status = TurnItemLifecycleStatus::Completed;
                        item.summary = summarize_text(&text, SUMMARY_LIMIT);
                        item.detail = Some(text);
                        item.ended_at = Some(Utc::now());
                        self.store.save_item(&item)?;
                        self.emit_event(
                            &thread_id,
                            Some(&turn_id),
                            Some(&item_id),
                            "item.completed",
                            json!({ "item": item }),
                        )
                        .await?;
                    }
                }
                EngineEvent::ToolCallStarted { id, name, input } => {
                    let item_id = format!("item_{}", &Uuid::new_v4().to_string()[..8]);
                    tool_items.insert(id.clone(), item_id.clone());
                    let kind = tool_kind_for_name(&name);
                    let summary = summarize_text(&format!("{name} started"), SUMMARY_LIMIT);
                    let item = TurnItemRecord {
                        schema_version: CURRENT_RUNTIME_SCHEMA_VERSION,
                        id: item_id.clone(),
                        turn_id: turn_id.clone(),
                        kind,
                        status: TurnItemLifecycleStatus::InProgress,
                        summary,
                        detail: Some(serde_json::to_string(&input).unwrap_or_default()),
                        // The call's arguments ride additive metadata so a
                        // replayed item keeps them after `detail` is replaced
                        // by the result (older readers ignore the key).
                        metadata: Some(json!({ "arguments": input })),
                        artifact_refs: Vec::new(),
                        started_at: Some(Utc::now()),
                        ended_at: None,
                    };
                    self.store.save_item(&item)?;
                    self.attach_item_to_turn(&turn_id, &item.id)?;
                    self.emit_event(
                        &thread_id,
                        Some(&turn_id),
                        Some(&item_id),
                        "item.started",
                        json!({ "item": item, "tool": { "id": id, "name": name, "input": input } }),
                    )
                    .await?;
                }
                EngineEvent::ToolCallProgress { id, output } => {
                    if let Some(item_id) = tool_items.get(&id) {
                        self.emit_event(
                            &thread_id,
                            Some(&turn_id),
                            Some(item_id),
                            "item.delta",
                            json!({ "delta": output, "kind": "tool_call" }),
                        )
                        .await?;
                    }
                }
                EngineEvent::ToolCallComplete { id, name, result } => {
                    if let Some(item_id) = tool_items.remove(&id) {
                        let mut item = self.store.load_item(&item_id)?;
                        let now = Utc::now();
                        item.ended_at = Some(now);
                        // The start-time metadata carries the call's
                        // arguments; keep them when the result's own metadata
                        // replaces it, so replays render the arguments.
                        let prior_arguments = item
                            .metadata
                            .as_ref()
                            .and_then(|metadata| metadata.get("arguments"))
                            .cloned();
                        match result {
                            Ok(output) => {
                                item.status = if output.success {
                                    TurnItemLifecycleStatus::Completed
                                } else {
                                    TurnItemLifecycleStatus::Failed
                                };
                                item.summary = summarize_text(
                                    &format!("{name}: {}", output.content),
                                    SUMMARY_LIMIT,
                                );
                                item.detail = Some(output.content.clone());
                                item.metadata = output.metadata.clone();
                                if let Some(arguments) = prior_arguments {
                                    let metadata =
                                        item.metadata.get_or_insert_with(|| serde_json::json!({}));
                                    if let Some(object) = metadata.as_object_mut() {
                                        object.entry("arguments").or_insert(arguments);
                                    }
                                }
                            }
                            Err(err) => {
                                item.status = TurnItemLifecycleStatus::Failed;
                                item.summary =
                                    summarize_text(&format!("{name} failed: {err}"), SUMMARY_LIMIT);
                                item.detail = Some(err.to_string());
                            }
                        }
                        self.store.save_item(&item)?;
                        self.emit_event(
                            &thread_id,
                            Some(&turn_id),
                            Some(&item_id),
                            if item.status == TurnItemLifecycleStatus::Completed {
                                "item.completed"
                            } else {
                                "item.failed"
                            },
                            json!({ "item": item }),
                        )
                        .await?;
                    }
                }
                EngineEvent::CompactionStarted { id, auto, message } => {
                    let item_id = format!("item_{}", &Uuid::new_v4().to_string()[..8]);
                    compaction_items.insert(id.clone(), item_id.clone());
                    let item = TurnItemRecord {
                        schema_version: CURRENT_RUNTIME_SCHEMA_VERSION,
                        id: item_id.clone(),
                        turn_id: turn_id.clone(),
                        kind: TurnItemKind::ContextCompaction,
                        status: TurnItemLifecycleStatus::InProgress,
                        summary: summarize_text(&message, SUMMARY_LIMIT),
                        detail: Some(message.clone()),
                        metadata: None,
                        artifact_refs: Vec::new(),
                        started_at: Some(Utc::now()),
                        ended_at: None,
                    };
                    self.store.save_item(&item)?;
                    self.attach_item_to_turn(&turn_id, &item.id)?;
                    self.emit_event(
                        &thread_id,
                        Some(&turn_id),
                        Some(&item_id),
                        "item.started",
                        json!({ "item": item, "auto": auto }),
                    )
                    .await?;
                }
                EngineEvent::CompactionCompleted {
                    id,
                    auto,
                    message,
                    messages_before,
                    messages_after,
                } => {
                    if let Some(item_id) = compaction_items.remove(&id) {
                        let mut item = self.store.load_item(&item_id)?;
                        item.status = TurnItemLifecycleStatus::Completed;
                        item.summary = summarize_text(&message, SUMMARY_LIMIT);
                        item.detail = Some(message);
                        item.ended_at = Some(Utc::now());
                        self.store.save_item(&item)?;
                        self.emit_event(
                            &thread_id,
                            Some(&turn_id),
                            Some(&item_id),
                            "item.completed",
                            json!({
                                "item": item,
                                "auto": auto,
                                "messages_before": messages_before,
                                "messages_after": messages_after,
                            }),
                        )
                        .await?;
                    }
                }
                EngineEvent::CompactionFailed { id, auto, message } => {
                    if let Some(item_id) = compaction_items.remove(&id) {
                        let mut item = self.store.load_item(&item_id)?;
                        item.status = TurnItemLifecycleStatus::Failed;
                        item.summary = summarize_text(&message, SUMMARY_LIMIT);
                        item.detail = Some(message);
                        item.ended_at = Some(Utc::now());
                        self.store.save_item(&item)?;
                        self.emit_event(
                            &thread_id,
                            Some(&turn_id),
                            Some(&item_id),
                            "item.failed",
                            json!({ "item": item, "auto": auto }),
                        )
                        .await?;
                    }
                }
                EngineEvent::CycleAdvanced { from, to, briefing } => {
                    // Surface the cycle boundary in the runtime event timeline so
                    // background-task subscribers and replay see it. The actual
                    // archive write is the engine's responsibility (see
                    // `cycle_manager::archive_cycle`); this event is informational.
                    self.emit_event(
                        &thread_id,
                        Some(&turn_id),
                        None,
                        "cycle.advanced",
                        json!({
                            "from": from,
                            "to": to,
                            "briefing_tokens": briefing.token_estimate,
                            "cycle": briefing.cycle,
                            "timestamp": briefing.timestamp,
                        }),
                    )
                    .await?;
                }
                EngineEvent::CoherenceState {
                    state,
                    label,
                    description,
                    reason,
                } => {
                    let (thread, ()) = self
                        .update_thread_record(&thread_id, |thread| {
                            thread.coherence_state = state;
                            thread.updated_at = Utc::now();
                        })
                        .await?;
                    self.emit_event(
                        &thread_id,
                        Some(&turn_id),
                        None,
                        "coherence.state",
                        json!({
                            "state": state,
                            "label": label,
                            "description": description,
                            "reason": reason,
                            "thread": thread,
                        }),
                    )
                    .await?;
                }
                EngineEvent::CapacityDecision {
                    risk_band,
                    action,
                    reason,
                    ..
                } => {
                    let message = format!(
                        "Capacity decision: risk={risk_band} action={action} reason={reason}"
                    );
                    let item = TurnItemRecord {
                        schema_version: CURRENT_RUNTIME_SCHEMA_VERSION,
                        id: format!("item_{}", &Uuid::new_v4().to_string()[..8]),
                        turn_id: turn_id.clone(),
                        kind: TurnItemKind::Status,
                        status: TurnItemLifecycleStatus::Completed,
                        summary: summarize_text(&message, SUMMARY_LIMIT),
                        detail: Some(message),
                        metadata: None,
                        artifact_refs: Vec::new(),
                        started_at: Some(Utc::now()),
                        ended_at: Some(Utc::now()),
                    };
                    self.store.save_item(&item)?;
                    self.attach_item_to_turn(&turn_id, &item.id)?;
                    self.emit_event(
                        &thread_id,
                        Some(&turn_id),
                        Some(&item.id),
                        "item.completed",
                        json!({ "item": item }),
                    )
                    .await?;
                }
                EngineEvent::CapacityIntervention {
                    action,
                    before_prompt_tokens,
                    after_prompt_tokens,
                    replay_outcome,
                    replan_performed,
                    ..
                } => {
                    let message = format!(
                        "Capacity intervention: {action} (~{before_prompt_tokens} -> ~{after_prompt_tokens}) replay={replay_outcome:?} replan={replan_performed}"
                    );
                    let item = TurnItemRecord {
                        schema_version: CURRENT_RUNTIME_SCHEMA_VERSION,
                        id: format!("item_{}", &Uuid::new_v4().to_string()[..8]),
                        turn_id: turn_id.clone(),
                        kind: TurnItemKind::Status,
                        status: TurnItemLifecycleStatus::Completed,
                        summary: summarize_text(&message, SUMMARY_LIMIT),
                        detail: Some(message),
                        metadata: None,
                        artifact_refs: Vec::new(),
                        started_at: Some(Utc::now()),
                        ended_at: Some(Utc::now()),
                    };
                    self.store.save_item(&item)?;
                    self.attach_item_to_turn(&turn_id, &item.id)?;
                    self.emit_event(
                        &thread_id,
                        Some(&turn_id),
                        Some(&item.id),
                        "item.completed",
                        json!({ "item": item }),
                    )
                    .await?;
                }
                EngineEvent::CapacityMemoryPersistFailed { action, error, .. } => {
                    let message =
                        format!("Capacity memory persist failed: action={action} error={error}");
                    let item = TurnItemRecord {
                        schema_version: CURRENT_RUNTIME_SCHEMA_VERSION,
                        id: format!("item_{}", &Uuid::new_v4().to_string()[..8]),
                        turn_id: turn_id.clone(),
                        kind: TurnItemKind::Status,
                        status: TurnItemLifecycleStatus::Failed,
                        summary: summarize_text(&message, SUMMARY_LIMIT),
                        detail: Some(message),
                        metadata: None,
                        artifact_refs: Vec::new(),
                        started_at: Some(Utc::now()),
                        ended_at: Some(Utc::now()),
                    };
                    self.store.save_item(&item)?;
                    self.attach_item_to_turn(&turn_id, &item.id)?;
                    self.emit_event(
                        &thread_id,
                        Some(&turn_id),
                        Some(&item.id),
                        "item.failed",
                        json!({ "item": item }),
                    )
                    .await?;
                }
                EngineEvent::AgentSpawned { id, prompt } => {
                    let message = format!(
                        "Sub-agent {id} spawned: {}",
                        summarize_text(&prompt, SUMMARY_LIMIT)
                    );
                    let item = TurnItemRecord {
                        schema_version: CURRENT_RUNTIME_SCHEMA_VERSION,
                        id: format!("item_{}", &Uuid::new_v4().to_string()[..8]),
                        turn_id: turn_id.clone(),
                        kind: TurnItemKind::Status,
                        status: TurnItemLifecycleStatus::Completed,
                        summary: summarize_text(&message, SUMMARY_LIMIT),
                        detail: Some(message),
                        metadata: None,
                        artifact_refs: Vec::new(),
                        started_at: Some(Utc::now()),
                        ended_at: Some(Utc::now()),
                    };
                    self.store.save_item(&item)?;
                    self.attach_item_to_turn(&turn_id, &item.id)?;
                    self.emit_event(
                        &thread_id,
                        Some(&turn_id),
                        Some(&item.id),
                        "agent.spawned",
                        json!({ "item": item, "agent_id": id }),
                    )
                    .await?;
                }
                EngineEvent::AgentProgress { id, status } => {
                    let message = format!("Sub-agent {id}: {status}");
                    let item = TurnItemRecord {
                        schema_version: CURRENT_RUNTIME_SCHEMA_VERSION,
                        id: format!("item_{}", &Uuid::new_v4().to_string()[..8]),
                        turn_id: turn_id.clone(),
                        kind: TurnItemKind::Status,
                        status: TurnItemLifecycleStatus::Completed,
                        summary: summarize_text(&message, SUMMARY_LIMIT),
                        detail: Some(message),
                        metadata: None,
                        artifact_refs: Vec::new(),
                        started_at: Some(Utc::now()),
                        ended_at: Some(Utc::now()),
                    };
                    self.store.save_item(&item)?;
                    self.attach_item_to_turn(&turn_id, &item.id)?;
                    self.emit_event(
                        &thread_id,
                        Some(&turn_id),
                        Some(&item.id),
                        "agent.progress",
                        json!({ "item": item, "agent_id": id }),
                    )
                    .await?;
                }
                EngineEvent::AgentComplete { id, result } => {
                    let message = format!(
                        "Sub-agent {id} completed: {}",
                        summarize_text(&result, SUMMARY_LIMIT)
                    );
                    let item = TurnItemRecord {
                        schema_version: CURRENT_RUNTIME_SCHEMA_VERSION,
                        id: format!("item_{}", &Uuid::new_v4().to_string()[..8]),
                        turn_id: turn_id.clone(),
                        kind: TurnItemKind::Status,
                        status: TurnItemLifecycleStatus::Completed,
                        summary: summarize_text(&message, SUMMARY_LIMIT),
                        detail: Some(message),
                        metadata: None,
                        artifact_refs: Vec::new(),
                        started_at: Some(Utc::now()),
                        ended_at: Some(Utc::now()),
                    };
                    self.store.save_item(&item)?;
                    self.attach_item_to_turn(&turn_id, &item.id)?;
                    self.emit_event(
                        &thread_id,
                        Some(&turn_id),
                        Some(&item.id),
                        "agent.completed",
                        json!({ "item": item, "agent_id": id }),
                    )
                    .await?;
                }
                EngineEvent::PathAccessRequired {
                    id,
                    tool_name,
                    path,
                } => {
                    let Some((auto_approve, trust_mode)) =
                        self.active_turn_flags(&thread_id, &turn_id).await
                    else {
                        let _ = engine.deny_tool_call(id).await;
                        continue;
                    };
                    if auto_approve || trust_mode {
                        // Same yolo rule as the generic approval: the reader
                        // grants the path without the user, so no
                        // `approval.required` push raises a client card.
                        let _ = engine.approve_tool_call(id).await;
                        continue;
                    }

                    // Surface the path as a normal approval request: clients
                    // answer it through POST /v1/approvals/{id} like any other
                    // approval, instead of the runtime refusing on arrival.
                    let path_text = path.display().to_string();
                    let description = crate::approval_copy::path_request(
                        &self.thread_language(&thread_id),
                        &tool_name,
                        &path_text,
                    );
                    self.emit_event(
                        &thread_id,
                        Some(&turn_id),
                        None,
                        "approval.required",
                        json!({
                            "id": id,
                            "approval_id": id,
                            "tool_name": tool_name,
                            "description": description,
                            "path": path_text,
                        }),
                    )
                    .await?;

                    match self
                        .await_external_approval(&thread_id, &turn_id, &id)
                        .await
                    {
                        Some(ExternalApprovalDecision::Allow { remember }) => {
                            if remember {
                                self.remember_external_path(&thread_id, &path).await;
                            }
                            let _ = engine.approve_tool_call(id).await;
                        }
                        Some(ExternalApprovalDecision::Deny { .. }) | None => {
                            let _ = engine.deny_tool_call(id).await;
                        }
                    }
                }
                EngineEvent::ApprovalRequired {
                    id,
                    tool_name,
                    // The tool's own description is English model-facing
                    // text; the request the user reads is composed below, in
                    // the thread's language.
                    description: _,
                    intent_summary,
                    approval_grouping_key,
                    ..
                } => {
                    let Some((auto_approve, trust_mode)) =
                        self.active_turn_flags(&thread_id, &turn_id).await
                    else {
                        let _ = engine.deny_tool_call(id).await;
                        continue;
                    };

                    if auto_approve || trust_mode {
                        // Yolo decides without the user, so the client is
                        // never shown a request: no `approval.required`
                        // push and no settling `approval.decided`. Pushing
                        // the card first made the desktop flash a prompt for
                        // every gated call a yolo turn runs — workspace
                        // calls included, which must execute without asking.
                        // The engine's gate stays; only the client-visible
                        // push is skipped, and the decision lands as the
                        // call's tool result on the transcript.
                        match Self::approval_decision(auto_approve, trust_mode, false) {
                            RuntimeApprovalDecision::ApproveTool => {
                                let _ = engine.approve_tool_call(id).await;
                            }
                            RuntimeApprovalDecision::DenyTool
                            | RuntimeApprovalDecision::RetryWithFullAccess => {
                                let _ = engine.deny_tool_call(id).await;
                            }
                        }
                        continue;
                    }

                    // An "always allow" answered earlier in this process
                    // covers the call's family — the REPL's `[a]` rule,
                    // checked before the prompt there too — so no card is
                    // raised for it.
                    if self.always_allowed_for(&thread_id, &approval_grouping_key) {
                        let _ = engine.approve_tool_call(id).await;
                        continue;
                    }

                    // The user decides: raise the card first, then park.
                    self.emit_event(
                        &thread_id,
                        Some(&turn_id),
                        None,
                        "approval.required",
                        json!({
                            "id": id,
                            "approval_id": id,
                            "tool_name": tool_name,
                            "description": crate::approval_copy::tool_request(
                                &self.thread_language(&thread_id),
                                &tool_name,
                            ),
                            "intent_summary": intent_summary,
                        }),
                    )
                    .await?;

                    match self
                        .await_external_approval(&thread_id, &turn_id, &id)
                        .await
                    {
                        Some(ExternalApprovalDecision::Allow { remember }) => {
                            if remember {
                                self.remember_always_allowed(
                                    &thread_id,
                                    &tool_name,
                                    &approval_grouping_key,
                                );
                            }
                            let _ = engine.approve_tool_call(id).await;
                        }
                        Some(ExternalApprovalDecision::Deny { .. }) | None => {
                            let _ = engine.deny_tool_call(id).await;
                        }
                    }
                }
                EngineEvent::ElevationRequired {
                    tool_id,
                    tool_name,
                    command,
                    denial_reason,
                    ..
                } => {
                    self.emit_event(
                        &thread_id,
                        Some(&turn_id),
                        None,
                        "sandbox.denied",
                        json!({
                            "tool_id": tool_id,
                            "tool_name": tool_name,
                            "reason": denial_reason,
                        }),
                    )
                    .await?;
                    let (auto_approve, trust_mode) = self
                        .active_turn_flags(&thread_id, &turn_id)
                        .await
                        .unwrap_or((false, false));
                    match Self::approval_decision(auto_approve, trust_mode, true) {
                        RuntimeApprovalDecision::RetryWithFullAccess => {
                            // `approval_decision` only reaches this branch
                            // when `auto_approve && trust_mode` (YOLO opt-in).
                            // Still strip catastrophic commands — they must
                            // never be auto-elevated, even in trust mode.
                            let decision = crate::auto_mode::decide_auto_elevation(
                                command.as_deref(),
                                true,
                                crate::sandbox::SandboxPolicy::DangerFullAccess,
                            );
                            match decision {
                                crate::auto_mode::AutoElevationDecision::Deny { reason } => {
                                    self.emit_event(
                                        &thread_id,
                                        Some(&turn_id),
                                        None,
                                        "sandbox.denied.stripped",
                                        json!({
                                            "tool_id": tool_id,
                                            "tool_name": tool_name,
                                            "reason": reason,
                                        }),
                                    )
                                    .await?;
                                    let _ = engine.deny_tool_call(tool_id).await;
                                }
                                crate::auto_mode::AutoElevationDecision::ElevateTo(policy) => {
                                    let _ = engine.retry_tool_with_policy(tool_id, policy).await;
                                }
                            }
                        }
                        RuntimeApprovalDecision::ApproveTool
                        | RuntimeApprovalDecision::DenyTool => {
                            let _ = engine.deny_tool_call(tool_id).await;
                        }
                    }
                }
                EngineEvent::UserInputRequired { id, request } => {
                    self.emit_event(
                        &thread_id,
                        Some(&turn_id),
                        None,
                        "user_input.required",
                        json!({
                            "id": id,
                            "request": request,
                        }),
                    )
                    .await?;
                }
                EngineEvent::Status { message } => {
                    let item = TurnItemRecord {
                        schema_version: CURRENT_RUNTIME_SCHEMA_VERSION,
                        id: format!("item_{}", &Uuid::new_v4().to_string()[..8]),
                        turn_id: turn_id.clone(),
                        kind: TurnItemKind::Status,
                        status: TurnItemLifecycleStatus::Completed,
                        summary: summarize_text(&message, SUMMARY_LIMIT),
                        detail: Some(message.clone()),
                        metadata: None,
                        artifact_refs: Vec::new(),
                        started_at: Some(Utc::now()),
                        ended_at: Some(Utc::now()),
                    };
                    self.store.save_item(&item)?;
                    self.attach_item_to_turn(&turn_id, &item.id)?;
                    self.emit_event(
                        &thread_id,
                        Some(&turn_id),
                        Some(&item.id),
                        "item.completed",
                        json!({ "item": item }),
                    )
                    .await?;
                }
                EngineEvent::Error { envelope, .. } => {
                    turn_status = RuntimeTurnStatus::Failed;
                    turn_error = Some(envelope.message.clone());
                    let message = envelope.message.clone();
                    let item = TurnItemRecord {
                        schema_version: CURRENT_RUNTIME_SCHEMA_VERSION,
                        id: format!("item_{}", &Uuid::new_v4().to_string()[..8]),
                        turn_id: turn_id.clone(),
                        kind: TurnItemKind::Error,
                        status: TurnItemLifecycleStatus::Failed,
                        summary: summarize_text(&message, SUMMARY_LIMIT),
                        detail: Some(message),
                        metadata: None,
                        artifact_refs: Vec::new(),
                        started_at: Some(Utc::now()),
                        ended_at: Some(Utc::now()),
                    };
                    self.store.save_item(&item)?;
                    self.attach_item_to_turn(&turn_id, &item.id)?;
                    self.emit_event(
                        &thread_id,
                        Some(&turn_id),
                        Some(&item.id),
                        "item.failed",
                        json!({ "item": item }),
                    )
                    .await?;
                }
                // Event-sourcing slice 5 — persist the per-step request
                // envelope into the append-only event stream (step-level
                // facts the turn record does not carry).
                EngineEvent::LlmRequest { summary } => {
                    let payload = serde_json::to_value(&summary).unwrap_or_else(|e| {
                        // LlmRequestSummary is a plain Serialize struct of
                        // primitives today, so this is theoretical — but a
                        // future field that fails to serialize must not
                        // silently erase per-step envelope facts from the
                        // durable event stream.
                        tracing::warn!("llm.request summary failed to serialize: {e}");
                        serde_json::json!({})
                    });
                    self.emit_event(&thread_id, Some(&turn_id), None, "llm.request", payload)
                        .await?;
                }
                EngineEvent::SessionUpdated {
                    messages,
                    system_prompt,
                    ..
                } => {
                    // A capture only: this event refreshes the host's
                    // transcript view, and the turn loop already withholds
                    // its pending message completion for it (see
                    // `ignored_by_turn_loop`).
                    transcript = Some((messages, system_prompt));
                }
                EngineEvent::TurnComplete {
                    usage,
                    status,
                    error,
                    end_reason,
                    tool_catalog,
                    base_url,
                    // The model the turn actually ran on, registry fallback
                    // included — usage is priced by it.
                    reported_model,
                    // REPL-persist bookkeeping (SavedSession); the runtime
                    // turn record does not carry it.
                    failed_attempts: _,
                } => {
                    turn_usage = Some(usage);
                    turn_end_reason = end_reason.and_then(TurnEndReason::from_extension_reason);
                    // Event-sourcing slice 2 — stop dropping the envelope:
                    // persist what the turn's model request actually carried.
                    turn_tool_catalog = tool_catalog;
                    turn_base_url = base_url;
                    turn_reported_model = reported_model;
                    turn_status = match status {
                        TurnOutcomeStatus::Completed => RuntimeTurnStatus::Completed,
                        TurnOutcomeStatus::Interrupted => RuntimeTurnStatus::Interrupted,
                        TurnOutcomeStatus::Failed => RuntimeTurnStatus::Failed,
                    };
                    if let Some(err) = error {
                        turn_error = Some(err);
                    }
                    break;
                }
                _ => {}
            }
            if row_stale && let Some(row) = row.as_ref() {
                self.publish_turn_row(row, transcript.as_ref(), &engine)
                    .await;
            }
        }

        if self
            .is_interrupt_requested(&thread_id, &turn_id)
            .await
            .unwrap_or(false)
        {
            turn_status = RuntimeTurnStatus::Interrupted;
        }

        // Released below on every outcome. A finalization that failed (a
        // transient store error) used to return early with the claim still
        // set, and with the engine turn over nothing drove it to release:
        // every later prompt was refused with "Thread already has an active
        // turn".
        let finalized: Result<()> = async {
            // The turn's provider usage settles with the final agent item: this
            // flush runs after `TurnComplete` was consumed, so the item's
            // completion payload can carry it (additive key — clients that don't
            // read it ignore it). Exactly one item takes it, so a turn with a
            // trailing message AND reasoning doesn't double-account.
            let mut final_usage = turn_usage
                .as_ref()
                .map(|usage| serde_json::to_value(usage).unwrap_or(Value::Null))
                .filter(|usage| !usage.is_null());

            // A message that settled during the turn emits now (deferred, see
            // `pending_message_emit`) — first in line for the usage, because a
            // text message outranks a trailing reasoning item.
            if let Some((item_id, item)) = pending_message_emit.take() {
                let mut payload = json!({ "item": item });
                if let Some(usage) = final_usage.take() {
                    payload["usage"] = usage;
                }
                self.emit_event(
                    &thread_id,
                    Some(&turn_id),
                    Some(&item_id),
                    "item.completed",
                    payload,
                )
                .await?;
            }

            if let Some((item_id, text)) = current_message_item.take() {
                let mut item = self.store.load_item(&item_id)?;
                if turn_status == RuntimeTurnStatus::Interrupted {
                    item.status = TurnItemLifecycleStatus::Interrupted;
                } else {
                    item.status = TurnItemLifecycleStatus::Completed;
                }
                item.summary = summarize_text(&text, SUMMARY_LIMIT);
                item.detail = Some(text);
                item.ended_at = Some(Utc::now());
                self.store.save_item(&item)?;
                let mut payload = json!({ "item": item });
                if let Some(usage) = final_usage.take() {
                    payload["usage"] = usage;
                }
                self.emit_event(
                    &thread_id,
                    Some(&turn_id),
                    Some(&item_id),
                    if item.status == TurnItemLifecycleStatus::Interrupted {
                        "item.interrupted"
                    } else {
                        "item.completed"
                    },
                    payload,
                )
                .await?;
            }

            if let Some((item_id, text)) = current_reasoning_item.take() {
                let mut item = self.store.load_item(&item_id)?;
                if turn_status == RuntimeTurnStatus::Interrupted {
                    item.status = TurnItemLifecycleStatus::Interrupted;
                } else {
                    item.status = TurnItemLifecycleStatus::Completed;
                }
                item.summary = summarize_text(&text, SUMMARY_LIMIT);
                item.detail = Some(text);
                item.ended_at = Some(Utc::now());
                self.store.save_item(&item)?;
                let mut payload = json!({ "item": item });
                if let Some(usage) = final_usage.take() {
                    payload["usage"] = usage;
                }
                self.emit_event(
                    &thread_id,
                    Some(&turn_id),
                    Some(&item_id),
                    if item.status == TurnItemLifecycleStatus::Interrupted {
                        "item.interrupted"
                    } else {
                        "item.completed"
                    },
                    payload,
                )
                .await?;
            }

            let ended_at = Utc::now();
            let mut turn = self.store.load_turn(&turn_id)?;
            turn.status = turn_status;
            turn.ended_at = Some(ended_at);
            turn.duration_ms = turn.started_at.map(|start| duration_ms(start, ended_at));
            turn.usage = turn_usage;
            turn.error = turn_error;
            turn.end_reason = turn_end_reason;
            turn.tool_catalog = turn_tool_catalog;
            turn.base_url = turn_base_url;
            turn.model = turn_reported_model.or(turn.model);
            self.store.save_turn(&turn)?;

            self.update_thread_record(&thread_id, |thread| {
                thread.latest_turn_id = Some(turn_id.clone());
                thread.updated_at = Utc::now();
            })
            .await?;

            // The conversation lives in the saved-session store; the turn's
            // settled transcript goes back there before the turn is
            // announced complete. A failure is logged, never retried into a
            // failed turn — the model already did the work.
            if let Some((messages, system_prompt)) = transcript.as_ref() {
                match self.get_thread(&thread_id).await {
                    Ok(thread) => {
                        if let Err(err) = self
                            .persist_session_snapshot(
                                &thread,
                                messages,
                                system_prompt.as_ref(),
                                turn.usage.as_ref(),
                                turn.model.as_deref(),
                            )
                            .await
                        {
                            tracing::error!(
                                target: "codesmith_runtime_threads",
                                thread = %thread_id,
                                "session write-back failed: {err:#}"
                            );
                        }
                    }
                    Err(err) => tracing::error!(
                        target: "codesmith_runtime_threads",
                        thread = %thread_id,
                        "session write-back skipped: cannot read thread: {err:#}"
                    ),
                }
            }

            self.emit_event_inline(
                &thread_id,
                Some(&turn_id),
                "turn.completed",
                // Event-stream dedup design (see EngineEvent::LlmRequest in
                // agent-runtime events.rs): the authoritative tool catalog rides
                // the TURN RECORD (save_turn above); embedding the full turn
                // clone here would duplicate the whole catalog into the
                // append-only stream on every completed turn. The event carries
                // the turn view with the catalog reduced to its length — the
                // SSE compat layer reads only `turn.usage`.
                turn_completed_payload(&mut turn),
            )?;
            Ok(())
        }
        .await;

        let mut retired = None;
        {
            let mut active = self.active.lock().await;
            let mut retire = false;
            if let Some(state) = active.engines.get_mut(&thread_id)
                && state
                    .active_turn
                    .as_ref()
                    .is_some_and(|t| t.turn_id == turn_id)
            {
                state.active_turn = None;
                // A worker-model PATCH waited for this turn: retire the engine
                // so the next one rebuilds with the new model.
                retire = std::mem::take(&mut state.retire_at_turn_end);
            }
            if retire {
                retired = retire_engine(&mut active, &thread_id);
            }
            touch_lru(&mut active.lru, &thread_id);
        }
        if let Some(engine) = retired {
            let _ = engine.send(Op::Shutdown).await;
        }

        // The row goes with the turn rather than expiring as a stale beat.
        if let Some(row) = row {
            row.live.close().await;
        }

        finalized
    }

    /// Open an in-flight runtime turn's row in `codesmith dashboard`, from
    /// the records its claim saved: model and start from the turn, id and
    /// workspace from its thread. Only for a manager that carries the
    /// saved-session store (the host `serve --http` and the task manager
    /// build): the row is filed under the id that store files the
    /// conversation under, and a host without it keeps no presence in the
    /// sessions directory the dashboard reads. `None` when the claim's
    /// records are gone or the sessions directory cannot be resolved — the
    /// dashboard is presentation, so the turn runs on without a row.
    async fn open_turn_row(
        &self,
        thread_id: &str,
        turn_id: &str,
        engine: &EngineHandle,
    ) -> Option<TurnRow> {
        self.sessions.as_ref()?;
        let turn = self.store.load_turn(turn_id).ok()?;
        let thread = self.get_thread(thread_id).await.ok()?;
        let agents = engine.subagent_api.list().await;
        let live = crate::dashboard::registry::LiveSession::start(
            self.turn_live_snapshot(&turn, &thread, None, &agents),
        )?;
        Some(TurnRow { live, turn, thread })
    }

    /// Fold the latest transcript the engine reported and the sub-agent
    /// record as it stands into the row.
    async fn publish_turn_row(
        &self,
        row: &TurnRow,
        transcript: Option<&(Arc<Vec<Message>>, Option<SystemPrompt>)>,
        engine: &EngineHandle,
    ) {
        let agents = engine.subagent_api.list().await;
        row.live
            .publish(self.turn_live_snapshot(&row.turn, &row.thread, transcript, &agents));
    }

    /// A runtime turn as the dashboard shows it. The row's session id is the
    /// thread id: the saved session the turn writes back to is filed under
    /// it, so it is the id `codesmith resume` takes. Before the engine's
    /// first `SessionUpdated` there is no transcript, hence no title and no
    /// occupancy yet — as `exec`'s row.
    fn turn_live_snapshot<'a>(
        &self,
        turn: &'a TurnRecord,
        thread: &'a ThreadRecord,
        transcript: Option<&'a (Arc<Vec<Message>>, Option<SystemPrompt>)>,
        agents: &'a [crate::tools::subagent::SubAgentResult],
    ) -> crate::dashboard::registry::LiveSnapshot<'a> {
        let no_transcript: &'static [Message] = &[];
        let (messages, system_prompt) = transcript
            .map_or((no_transcript, None), |(messages, prompt)| {
                (messages.as_slice(), prompt.as_ref())
            });
        let model = turn.model.as_deref().unwrap_or(&thread.model);
        crate::dashboard::registry::LiveSnapshot {
            session_id: Some(&thread.id),
            workspace: &thread.workspace,
            messages,
            system_prompt,
            model: model.to_string(),
            turn_started_at: turn.started_at,
            context_window: self.config.effective_context_window(model),
            last_prompt_tokens: None,
            agents,
        }
    }

    fn attach_item_to_turn(&self, turn_id: &str, item_id: &str) -> Result<()> {
        let mut turn = self.store.load_turn(turn_id)?;
        if !turn.item_ids.iter().any(|id| id == item_id) {
            turn.item_ids.push(item_id.to_string());
            self.store.save_turn(&turn)?;
        }
        Ok(())
    }

    async fn is_interrupt_requested(&self, thread_id: &str, turn_id: &str) -> Result<bool> {
        let active = self.active.lock().await;
        let Some(state) = active.engines.get(thread_id) else {
            return Ok(false);
        };
        let Some(turn) = state.active_turn.as_ref() else {
            return Ok(false);
        };
        Ok(turn.turn_id == turn_id && turn.interrupt_requested)
    }

    async fn active_turn_flags(&self, thread_id: &str, turn_id: &str) -> Option<(bool, bool)> {
        let active = self.active.lock().await;
        let state = active.engines.get(thread_id)?;
        let turn = state.active_turn.as_ref()?;
        if turn.turn_id != turn_id {
            return None;
        }
        Some((turn.auto_approve, turn.trust_mode))
    }

    fn approval_decision(
        auto_approve: bool,
        trust_mode: bool,
        requires_full_access: bool,
    ) -> RuntimeApprovalDecision {
        if !auto_approve {
            return RuntimeApprovalDecision::DenyTool;
        }
        if requires_full_access {
            if trust_mode {
                RuntimeApprovalDecision::RetryWithFullAccess
            } else {
                RuntimeApprovalDecision::DenyTool
            }
        } else {
            RuntimeApprovalDecision::ApproveTool
        }
    }

    fn recover_interrupted_state(&self) -> Result<()> {
        let now = Utc::now();
        // One pass over the turns directory, not one full scan per thread:
        // the per-thread listing re-parses every turn file each call, so a
        // store with many threads spent the whole startup budget re-parsing
        // the same records before the server bound — the desktop's 10s
        // health wait expired first.
        let mut turns_by_thread = self.store.turns_by_thread()?;
        for mut thread in self.store.list_threads()? {
            let mut thread_changed = false;
            for mut turn in turns_by_thread.remove(&thread.id).unwrap_or_default() {
                if !matches!(
                    turn.status,
                    RuntimeTurnStatus::Queued | RuntimeTurnStatus::InProgress
                ) {
                    continue;
                }

                turn.status = RuntimeTurnStatus::Interrupted;
                turn.error = Some(RUNTIME_RESTART_REASON.to_string());
                turn.ended_at = Some(now);
                if let Some(started_at) = turn.started_at {
                    let elapsed = now.signed_duration_since(started_at);
                    turn.duration_ms = Some(elapsed.num_milliseconds().max(0) as u64);
                }
                self.store.save_turn(&turn)?;

                for item_id in &turn.item_ids {
                    let mut item = self.store.load_item(item_id)?;
                    if matches!(
                        item.status,
                        TurnItemLifecycleStatus::Queued | TurnItemLifecycleStatus::InProgress
                    ) {
                        item.status = TurnItemLifecycleStatus::Interrupted;
                        item.ended_at = Some(now);
                        self.store.save_item(&item)?;
                    }
                }

                thread.updated_at = now;
                thread_changed = true;
            }
            // Replacement semantics: a child that was running when the
            // process died is interrupted, never resumed. Its transcript and
            // the interrupted turn stay readable in the catalog.
            if thread.is_subagent() && thread.subagent_status.as_deref() == Some("running") {
                thread.subagent_status = Some("interrupted".to_string());
                thread.updated_at = now;
                thread_changed = true;
            }

            if thread_changed {
                self.store.save_thread(&thread)?;
            }
        }

        Ok(())
    }

    #[cfg(test)]
    pub(crate) async fn install_test_engine(
        &self,
        thread_id: &str,
        engine: EngineHandle,
    ) -> Result<()> {
        let thread = self.get_thread(thread_id).await?;
        {
            let mut active = self.active.lock().await;
            active.engines.insert(
                thread_id.to_string(),
                ActiveThreadState {
                    engine: engine.clone(),
                    active_turn: None,
                    queue: thread.queue.clone(),
                    goal_state: new_shared_goal_state(),
                    retire_at_turn_end: false,
                },
            );
            touch_lru(&mut active.lru, thread_id);
        }
        // Single event reader parity on the test attach path.
        let manager = Arc::new(self.clone());
        codesmith_agent_runtime::utils::spawn_supervised(
            "thread-idle-monitor-attach",
            std::panic::Location::caller(),
            async move {
                manager.run_idle_monitor(thread, engine).await;
            },
        );
        Ok(())
    }
}

/// Remove one thread's resident engine from the active map and the LRU,
/// handing back its handle for the caller's `Op::Shutdown`.
fn retire_engine(active: &mut ActiveThreads, thread_id: &str) -> Option<EngineHandle> {
    active.lru.retain(|id| id != thread_id);
    active.engines.remove(thread_id).map(|state| state.engine)
}

/// A model id off the wire: trimmed, and blank reads as unset.
fn clean_model_id(model: Option<&str>) -> Option<String> {
    model
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .map(str::to_string)
}

fn touch_lru(lru: &mut VecDeque<String>, thread_id: &str) {
    if let Some(idx) = lru.iter().position(|id| id == thread_id) {
        lru.remove(idx);
    }
    lru.push_back(thread_id.to_string());
}

fn enforce_lru_capacity(
    active: &mut ActiveThreads,
    max_active_threads: usize,
) -> Vec<EngineHandle> {
    let mut evicted = Vec::new();
    if max_active_threads == 0 || active.engines.len() < max_active_threads {
        return evicted;
    }
    let protected = active
        .engines
        .iter()
        .filter_map(|(thread_id, state)| {
            if state.active_turn.is_some() {
                Some(thread_id.clone())
            } else {
                None
            }
        })
        .collect::<HashSet<_>>();

    let scan_limit = active.lru.len();
    for _ in 0..scan_limit {
        let Some(candidate) = active.lru.pop_front() else {
            break;
        };
        if protected.contains(&candidate) {
            active.lru.push_back(candidate);
            continue;
        }
        if let Some(state) = active.engines.remove(&candidate) {
            evicted.push(state.engine);
        }
        break;
    }
    evicted
}

/// Cut a torn final event line before appending, so a crash fragment never
/// fuses into a middle line. Only bytes that never formed a complete line
/// are removed.
fn drop_torn_event_tail(path: &Path) -> Result<()> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .with_context(|| format!("Failed to open {}", path.display()))?;
    let len = file.metadata()?.len();
    if len == 0 {
        return Ok(());
    }
    file.seek(SeekFrom::Start(len - 1))?;
    let mut last = [0u8; 1];
    file.read_exact(&mut last)?;
    if last[0] == b'\n' {
        return Ok(());
    }
    let mut bytes = Vec::new();
    file.seek(SeekFrom::Start(0))?;
    file.read_to_end(&mut bytes)?;
    let keep = bytes
        .iter()
        .rposition(|&byte| byte == b'\n')
        .map_or(0, |index| index + 1) as u64;
    file.set_len(keep)?;
    tracing::warn!(
        target: "codesmith_runtime_threads",
        path = %path.display(),
        dropped = len - keep,
        "cut a torn final event line before appending"
    );
    Ok(())
}

/// Accumulate one turn's usage into a catalog total.
fn add_usage(total: &mut Option<Usage>, sample: &Usage) {
    let sum = total.get_or_insert_with(Usage::default);
    sum.input_tokens = sum.input_tokens.saturating_add(sample.input_tokens);
    sum.output_tokens = sum.output_tokens.saturating_add(sample.output_tokens);
    add_optional(
        &mut sum.prompt_cache_hit_tokens,
        sample.prompt_cache_hit_tokens,
    );
    add_optional(
        &mut sum.prompt_cache_miss_tokens,
        sample.prompt_cache_miss_tokens,
    );
    add_optional(&mut sum.reasoning_tokens, sample.reasoning_tokens);
    add_optional(
        &mut sum.reasoning_replay_tokens,
        sample.reasoning_replay_tokens,
    );
}

fn add_optional(total: &mut Option<u32>, sample: Option<u32>) {
    if let Some(sample) = sample {
        *total = Some(total.unwrap_or(0).saturating_add(sample));
    }
}

fn parse_mode(mode: &str) -> AppMode {
    match mode.trim().to_ascii_lowercase().as_str() {
        "plan" => AppMode::Plan,
        "yolo" => AppMode::Yolo,
        _ => AppMode::Agent,
    }
}

/// The `UpdateThreadRequest` fields that move a thread's turn posture.
const POSTURE_FIELDS: [&str; 4] = ["mode", "allow_shell", "trust_mode", "auto_approve"];

/// The posture a turn of a runtime thread runs under, off the flags that
/// govern it. `start_turn` sends it (with the request's overrides applied)
/// and a posture `PATCH` records it with `Op::ChangeMode`, so a turn the
/// engine synthesizes between client turns runs under the posture the next
/// `start_turn` would send.
fn thread_posture(
    mode: AppMode,
    allow_shell: bool,
    trust_mode: bool,
    auto_approve: bool,
) -> TurnPosture {
    TurnPosture {
        mode,
        allow_shell,
        trust_mode,
        auto_approve,
        approval_mode: if auto_approve {
            codesmith_agent_runtime::mode::ApprovalMode::Auto
        } else {
            codesmith_agent_runtime::mode::ApprovalMode::Suggest
        },
        allowed_tools: None,
        blocked_tools: Vec::new(),
    }
}

fn tool_kind_for_name(name: &str) -> TurnItemKind {
    let lower = name.to_ascii_lowercase();
    if lower == "exec_shell" || lower == "exec_shell_wait" || lower == "exec_shell_interact" {
        return TurnItemKind::CommandExecution;
    }
    if lower.contains("patch") || lower.contains("write") || lower.contains("edit") {
        return TurnItemKind::FileChange;
    }
    TurnItemKind::ToolCall
}

/// Whether `item` is the durable record of the tool call `name` with `input`:
/// the same mapped kind, the same argument object, and the tool name its
/// summary opens with (`<name>: …` for a result, `<name> failed: …` for an
/// error).
fn runtime_tool_item_matches(item: &TurnItemRecord, name: &str, input: &Value) -> bool {
    item.kind == tool_kind_for_name(name)
        && item
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.get("arguments"))
            == Some(input)
        && runtime_tool_item_name(item) == Some(name)
}

/// The tool name a durable tool item's summary opens with (`<name>: …` for a
/// result, `<name> failed: …` for an error), when it carries one.
fn runtime_tool_item_name(item: &TurnItemRecord) -> Option<&str> {
    let (prefix, _) = item.summary.split_once(": ")?;
    Some(prefix.strip_suffix(" failed").unwrap_or(prefix))
}

/// One sub-agent rebind hint extracted from a thread's persisted event
/// timeline (issue #128). When the REPL resumes a session that was
/// mid-fanout, the in-transcript card stack is empty — these hints let the
/// UI know which agent_ids were live (or recently terminal) so it can
/// reconstruct the matching `DelegateCard` / `FanoutCard` placeholders
/// before fresh mailbox envelopes arrive on a re-attached engine.
///
/// The helper is the testable contract here — actual REPL wire-up to the
/// resume flow is a follow-up; the runtime API consumer (`runtime_api.rs`)
/// can already call `resume_thread_with_agent_rebind` to drive it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)] // consumed by #128 follow-up REPL resume wiring; tested here.
pub struct AgentRebindHint {
    pub agent_id: String,
    pub status: AgentRebindStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub enum AgentRebindStatus {
    Spawned,
    InProgress,
    Completed,
}

/// Collapse a chronologically ordered slice of `RuntimeEventRecord` into
/// the latest known status per `agent_id`. Drops entries that aren't in
/// the `agent.*` family. Cards built from these hints are immediately
/// open to mutation by subsequent live mailbox envelopes (each envelope's
/// `agent_id` matches one already in the rebind map).
#[must_use]
#[allow(dead_code)]
pub fn collect_agent_rebind_hints(events: &[RuntimeEventRecord]) -> Vec<AgentRebindHint> {
    use std::collections::BTreeMap;
    let mut latest: BTreeMap<String, AgentRebindStatus> = BTreeMap::new();
    for event in events {
        let id = match event.payload.get("agent_id").and_then(|v| v.as_str()) {
            Some(id) => id.to_string(),
            None => continue,
        };
        let next_status = match event.event.as_str() {
            "agent.spawned" => Some(AgentRebindStatus::Spawned),
            "agent.progress" => Some(AgentRebindStatus::InProgress),
            "agent.completed" => Some(AgentRebindStatus::Completed),
            _ => None,
        };
        if let Some(status) = next_status {
            // Don't downgrade Completed → InProgress on out-of-order events.
            let entry = latest.entry(id).or_insert(status);
            if !matches!(*entry, AgentRebindStatus::Completed) {
                *entry = status;
            }
        }
    }
    latest
        .into_iter()
        .map(|(agent_id, status)| AgentRebindHint { agent_id, status })
        .collect()
}

pub fn summarize_text(text: &str, limit: usize) -> String {
    let take = limit.saturating_sub(3);
    let mut count = 0;
    let mut out = String::new();
    for ch in text.chars() {
        if count >= take {
            out.push_str("...");
            return out;
        }
        if ch.is_control() && ch != '\n' && ch != '\t' {
            continue;
        }
        out.push(ch);
        count += 1;
    }
    out
}

fn duration_ms(start: DateTime<Utc>, end: DateTime<Utc>) -> u64 {
    let millis = (end - start).num_milliseconds();
    if millis.is_negative() {
        0
    } else {
        u64::try_from(millis).unwrap_or(u64::MAX)
    }
}

fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("Failed to create directory {}", parent.display()))?;
    }
    let payload = serde_json::to_string_pretty(value)?;
    codesmith_agent_runtime::utils::write_atomic(path, payload.as_bytes())
        .with_context(|| format!("Failed to write {}", path.display()))
}

/// One desktop GoalBar mutation against a thread's live goal state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GoalAction {
    /// Replace the objective and/or token budget (an unchanged objective
    /// keeps its progress; a changed one starts a fresh goal).
    Edit {
        objective: String,
        token_budget: Option<u32>,
    },
    /// Stop the round driver without clearing the goal.
    Pause,
    /// Re-arm a paused/blocked/completed goal.
    Resume,
    /// Remove the current goal (the projection becomes `null`).
    Clear,
}

/// The wire shape the desktop bridge maps onto the client's GoalProjection:
/// CodeSmith's snapshot fields plus the round counters the client renders.
fn goal_view_json(state: &codesmith_agent_runtime::tool_state::goal::GoalState) -> Option<Value> {
    let snapshot: GoalSnapshot = state.snapshot();
    let objective = snapshot.objective.as_deref()?.trim().to_string();
    if objective.is_empty() {
        return None;
    }
    Some(json!({
        "objective": objective,
        "status": snapshot.status,
        "token_budget": snapshot.token_budget,
        "elapsed_seconds": snapshot.elapsed_seconds,
        "evidence": snapshot.evidence,
        "blocker": snapshot.blocker,
        "rounds_started": state.rounds_driven(),
        "max_goal_rounds": codesmith_agent_runtime::tool_state::goal::MAX_GOAL_ROUNDS,
    }))
}

/// A child session is a replacement record: forking it would clone
/// `origin`/`parent_id`/status into a phantom child that the thread list
/// hides, no engine can load, and the parent's catalog shows forever.
fn refuse_subagent_fork(source: &ThreadRecord) -> Result<()> {
    if source.is_subagent() {
        bail!(
            "Child session {} is a replacement record and cannot be forked",
            source.id
        );
    }
    Ok(())
}

/// Seed an engine's goal from the thread journal: the latest completed
/// `create_goal`/`update_goal` result. A paused or blocked goal is not
/// restored (a reload must not resume work the model or the desktop
/// deliberately stopped); active and completed goals survive an eviction.
fn goal_seed_from_items(items: &[TurnItemRecord]) -> Option<(String, Option<u32>, bool)> {
    let item = items.iter().rev().find(|item| {
        item.status == TurnItemLifecycleStatus::Completed
            && (item.summary.starts_with("create_goal") || item.summary.starts_with("update_goal"))
    })?;
    let snapshot: Value = serde_json::from_str(item.detail.as_deref()?).ok()?;
    let objective = snapshot
        .get("objective")
        .and_then(Value::as_str)?
        .trim()
        .to_string();
    if objective.is_empty() {
        return None;
    }
    let status = snapshot
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("active");
    if status == "paused" || status == "blocked" {
        return None;
    }
    let budget = snapshot
        .get("token_budget")
        .and_then(Value::as_u64)
        .and_then(|budget| u32::try_from(budget).ok());
    Some((objective, budget, status == "complete"))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::config::DEFAULT_TEXT_MODEL;
    use crate::core::engine::{MockApprovalEvent, mock_engine_handle};
    use crate::core::events::{Event as EngineEvent, TurnOutcomeStatus};
    use std::time::{Duration, Instant};
    use tokio::sync::oneshot;
    use tokio::time::sleep;
    use uuid::Uuid;

    fn test_runtime_dir() -> PathBuf {
        std::env::temp_dir().join(format!("deepseek-runtime-threads-{}", Uuid::new_v4()))
    }

    /// Event-sourcing slice 2 — a TurnRecord round-trips its request
    /// envelope (tool catalog + base URL), and records serialized before
    /// the fields existed still load (envelope reads back as `None`).
    #[test]
    fn turn_record_round_trips_request_envelope() {
        let turn = TurnRecord {
            schema_version: CURRENT_RUNTIME_SCHEMA_VERSION,
            id: "turn_x".into(),
            thread_id: "thr_x".into(),
            status: RuntimeTurnStatus::Completed,
            input_summary: "s".into(),
            created_at: Utc::now(),
            started_at: None,
            ended_at: None,
            duration_ms: None,
            usage: None,
            error: None,
            end_reason: None,
            item_ids: Vec::new(),
            steer_count: 0,
            tool_catalog: Some(vec![crate::models::Tool {
                tool_type: Some("function".into()),
                name: "read_file".into(),
                description: "Read a file".into(),
                input_schema: serde_json::json!({"type": "object"}),
                output_schema: None,
                allowed_callers: None,
                cache_control: None,
                strict: None,
                defer_loading: None,
                input_examples: None,
            }]),
            base_url: Some("https://api.example.test/v1".into()),
            model: None,
        };
        let json = serde_json::to_string(&turn).expect("serialize");
        assert!(json.contains("read_file"), "catalog persisted: {json}");
        let back: TurnRecord = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(
            back.base_url.as_deref(),
            Some("https://api.example.test/v1")
        );
        assert_eq!(
            back.tool_catalog.as_ref().map(|t| t.len()),
            Some(1),
            "catalog round-trips"
        );

        // Pre-field record (no envelope keys) stays loadable.
        let legacy = r#"{"schema_version":1,"id":"t","thread_id":"h","status":"completed",
            "input_summary":"s","created_at":"2026-01-01T00:00:00Z",
            "item_ids":[],"steer_count":0}"#;
        let old: TurnRecord = serde_json::from_str(legacy).expect("legacy record loads");
        assert!(old.tool_catalog.is_none());
        assert!(old.base_url.is_none());
    }

    fn test_manager_config(data_dir: PathBuf) -> RuntimeThreadManagerConfig {
        RuntimeThreadManagerConfig {
            task_data_dir: data_dir.clone(),
            data_dir,
            max_active_threads: 4,
        }
    }

    fn test_manager(data_dir: PathBuf) -> Result<RuntimeThreadManager> {
        RuntimeThreadManager::open(
            Config::default(),
            PathBuf::from("."),
            test_manager_config(data_dir),
        )
    }

    /// A saved REPL session becomes one runtime thread whose id IS the
    /// session id, carrying the session's title/workspace/model/clock. A
    /// second import (the next server start) must neither duplicate the
    /// turns nor overwrite state the UI changed in the meantime.
    #[tokio::test]
    async fn import_saved_session_is_one_thread_and_idempotent() -> Result<()> {
        let manager = test_manager(test_runtime_dir())?;
        let text = |role: &str, body: &str| Message {
            role: role.to_string(),
            content: vec![ContentBlock::Text {
                text: body.to_string(),
                cache_control: None,
            }],
        };
        let messages = vec![
            text("user", "first question"),
            text("assistant", "first answer"),
            text("user", "second question"),
            text("assistant", "second answer"),
        ];
        let mut session = codesmith_session::store::create_saved_session_with_id_and_mode(
            "sess_import_1".to_string(),
            &messages,
            "claude-sonnet-4-5",
            std::path::Path::new("/tmp/legacy-workspace"),
            42,
            None,
            Some("PLAN"),
        );
        session.metadata.title = "Legacy chat".to_string();
        session.metadata.created_at = Utc::now() - chrono::Duration::hours(2);
        session.metadata.updated_at = Utc::now() - chrono::Duration::hours(1);

        let thread = manager.import_saved_session(&session, None, None).await?;
        assert_eq!(thread.id, "sess_import_1");
        assert_eq!(thread.title.as_deref(), Some("Legacy chat"));
        assert_eq!(thread.workspace, PathBuf::from("/tmp/legacy-workspace"));
        assert_eq!(thread.model, "claude-sonnet-4-5");
        assert_eq!(thread.mode, "plan");
        assert_eq!(thread.created_at, session.metadata.created_at);
        assert_eq!(thread.updated_at, session.metadata.updated_at);

        // Materialization stores runtime state, not a transcript copy: the
        // session file is the conversation, and `get_thread_detail` for a
        // session-backed thread is the API's projection (no store here).
        let detail = manager.get_thread_detail("sess_import_1").await?;
        assert_eq!(detail.turns.len(), 0);

        // The next start finds the thread and leaves it alone, including a
        // UI-side rename.
        manager
            .update_thread_record("sess_import_1", |thread| {
                thread.title = Some("Renamed in UI".to_string())
            })
            .await?;
        let again = manager.import_saved_session(&session, None, None).await?;
        assert_eq!(again.title.as_deref(), Some("Renamed in UI"));
        assert_eq!(again.id, "sess_import_1");
        Ok(())
    }

    /// Found in the desktop: a plan-mode turn that spawned two sub-agents
    /// replayed from the session as three turns, the two completion notices
    /// rendered as user prompts between the assistant's segments. A
    /// `<codesmith:runtime_event … visibility="internal">` user message is
    /// runtime data the person never typed; only a person's prompt opens a
    /// turn.
    #[test]
    fn saved_session_runtime_event_messages_do_not_open_a_turn() {
        let messages = vec![
            Message {
                role: "user".to_string(),
                content: vec![ContentBlock::Text {
                    text: "question".to_string(),
                    cache_control: None,
                }],
            },
            Message {
                role: "assistant".to_string(),
                content: vec![ContentBlock::Text {
                    text: "first segment".to_string(),
                    cache_control: None,
                }],
            },
            Message {
                role: "user".to_string(),
                content: vec![ContentBlock::Text {
                    text: format!(
                        "{RUNTIME_EVENT_PREFIX} kind=\"subagent_completion\" visibility=\"internal\">\nThis is an internal runtime event, not user input.\n</codesmith:runtime_event>"
                    ),
                    cache_control: None,
                }],
            },
            Message {
                role: "assistant".to_string(),
                content: vec![ContentBlock::Text {
                    text: "final answer".to_string(),
                    cache_control: None,
                }],
            },
        ];
        let session = codesmith_session::store::create_saved_session_with_id_and_mode(
            "sess_runtime_event".to_string(),
            &messages,
            "test-model",
            std::path::Path::new("/tmp/projected"),
            0,
            None,
            Some("agent"),
        );
        let detail = project_saved_session_detail(&session, None);
        assert_eq!(detail.turns.len(), 1, "one prompt, one turn");
        let kinds: Vec<TurnItemKind> = detail.items.iter().map(|item| item.kind).collect();
        assert_eq!(
            kinds,
            vec![
                TurnItemKind::UserMessage,
                TurnItemKind::AgentMessage,
                TurnItemKind::AgentMessage,
            ],
            "the runtime event is not a user message and splits nothing"
        );
    }

    /// A saved transcript projects into the turn/item shape the desktop
    /// replays: user prompts start turns (tool-result messages do not), and
    /// assistant text/reasoning/tool calls become items with their results
    /// folded in.
    #[test]
    fn saved_session_projects_turns_items_and_tool_results() {
        let messages = vec![
            Message {
                role: "user".to_string(),
                content: vec![ContentBlock::Text {
                    text: "question".to_string(),
                    cache_control: None,
                }],
            },
            Message {
                role: "assistant".to_string(),
                content: vec![
                    ContentBlock::Thinking {
                        thinking: "think".to_string(),
                    },
                    ContentBlock::Text {
                        text: "answer".to_string(),
                        cache_control: None,
                    },
                    ContentBlock::ToolUse {
                        id: "call_1".to_string(),
                        name: "read_file".to_string(),
                        input: json!({ "path": "a.rs" }),
                        caller: None,
                    },
                ],
            },
            Message {
                role: "user".to_string(),
                content: vec![ContentBlock::ToolResult {
                    tool_use_id: "call_1".to_string(),
                    content: "file body".to_string(),
                    is_error: None,
                    content_blocks: None,
                }],
            },
            Message {
                role: "assistant".to_string(),
                content: vec![ContentBlock::Text {
                    text: "done".to_string(),
                    cache_control: None,
                }],
            },
            Message {
                role: "user".to_string(),
                content: vec![ContentBlock::Text {
                    text: "again".to_string(),
                    cache_control: None,
                }],
            },
            Message {
                role: "assistant".to_string(),
                content: vec![ContentBlock::Text {
                    text: "bye".to_string(),
                    cache_control: None,
                }],
            },
        ];
        let session = codesmith_session::store::create_saved_session_with_id_and_mode(
            "sess_proj".to_string(),
            &messages,
            "test-model",
            std::path::Path::new("/tmp/projected"),
            0,
            None,
            Some("agent"),
        );
        let detail = project_saved_session_detail(&session, None);
        assert_eq!(detail.turns.len(), 2, "two user prompts, two turns");
        assert_eq!(detail.thread.title.as_deref(), Some("question"));
        assert_eq!(detail.thread.workspace, PathBuf::from("/tmp/projected"));
        let kinds: Vec<TurnItemKind> = detail.items.iter().map(|item| item.kind).collect();
        assert_eq!(
            kinds,
            vec![
                TurnItemKind::UserMessage,
                TurnItemKind::AgentReasoning,
                TurnItemKind::AgentMessage,
                TurnItemKind::ToolCall,
                TurnItemKind::AgentMessage,
                TurnItemKind::UserMessage,
                TurnItemKind::AgentMessage,
            ]
        );
        let tool = detail
            .items
            .iter()
            .find(|item| item.kind == TurnItemKind::ToolCall)
            .expect("tool item");
        assert_eq!(tool.detail.as_deref(), Some("file body"));
        assert_eq!(
            tool.metadata
                .as_ref()
                .and_then(|metadata| metadata.pointer("/arguments/path"))
                .and_then(Value::as_str),
            Some("a.rs")
        );
        assert_eq!(tool.status, TurnItemLifecycleStatus::Completed);
        assert_eq!(
            detail.thread.latest_turn_id,
            detail.turns.last().map(|t| t.id.clone())
        );
    }

    /// Found in the desktop (`thr_3331a55a`): micro-compaction rewrote an
    /// `edit_file` result in the saved transcript to its placeholder, so the
    /// projected `file_change` item carried no diff and the changed-files
    /// card counted +0 -0. The durable runtime item still holds the diff; the
    /// projection restores the result of the call it matches.
    #[test]
    fn saved_session_projection_restores_a_micro_compacted_tool_result() {
        let input = json!({
            "path": "frontend/src/views/system/semantic/SuggestionPanel.vue",
            "search": "old",
            "replace": "new",
        });
        let diff = "--- a/frontend/src/views/system/semantic/SuggestionPanel.vue\n\
+++ b/frontend/src/views/system/semantic/SuggestionPanel.vue\n\
@@ -1 +1 @@\n\
-old\n\
+new\n\
Replaced 1 occurrence in frontend/src/views/system/semantic/SuggestionPanel.vue";
        let messages = vec![
            Message {
                role: "user".to_string(),
                content: vec![ContentBlock::Text {
                    text: "fix the panel".to_string(),
                    cache_control: None,
                }],
            },
            Message {
                role: "assistant".to_string(),
                content: vec![ContentBlock::ToolUse {
                    id: "call_edit".to_string(),
                    name: "edit_file".to_string(),
                    input: input.clone(),
                    caller: None,
                }],
            },
            Message {
                role: "user".to_string(),
                content: vec![ContentBlock::ToolResult {
                    tool_use_id: "call_edit".to_string(),
                    content: "[tool result cleared for context economy]".to_string(),
                    is_error: None,
                    content_blocks: None,
                }],
            },
            Message {
                role: "assistant".to_string(),
                content: vec![ContentBlock::Text {
                    text: "done".to_string(),
                    cache_control: None,
                }],
            },
        ];
        let session = codesmith_session::store::create_saved_session_with_id_and_mode(
            "sess_cleared".to_string(),
            &messages,
            "test-model",
            std::path::Path::new("/tmp/projected"),
            0,
            None,
            Some("agent"),
        );
        // The runtime turn ended before the session's last write-back, so the
        // projection treats it as completed and reads the turn from the
        // session — the runtime item is not appended as a live item.
        let ended = session.metadata.updated_at - chrono::Duration::seconds(1);
        let runtime = ThreadDetail {
            thread: sample_thread("sess_cleared"),
            turns: vec![TurnRecord {
                schema_version: CURRENT_RUNTIME_SCHEMA_VERSION,
                id: "turn_runtime".to_string(),
                thread_id: "sess_cleared".to_string(),
                status: RuntimeTurnStatus::Completed,
                input_summary: "fix the panel".to_string(),
                created_at: ended,
                started_at: Some(ended),
                ended_at: Some(ended),
                duration_ms: Some(0),
                usage: None,
                error: None,
                end_reason: None,
                item_ids: vec!["item_edit".to_string()],
                steer_count: 0,
                tool_catalog: None,
                base_url: None,
                model: None,
            }],
            items: vec![TurnItemRecord {
                schema_version: CURRENT_RUNTIME_SCHEMA_VERSION,
                id: "item_edit".to_string(),
                turn_id: "turn_runtime".to_string(),
                kind: TurnItemKind::FileChange,
                status: TurnItemLifecycleStatus::Completed,
                summary: format!("edit_file: {diff}"),
                detail: Some(diff.to_string()),
                metadata: Some(json!({ "arguments": input })),
                artifact_refs: Vec::new(),
                started_at: Some(ended),
                ended_at: Some(ended),
            }],
            queue: Vec::new(),
            latest_seq: 0,
            turn_usages: Vec::new(),
        };

        let detail = project_saved_session_detail(&session, Some(runtime));
        assert_eq!(
            detail.turns.len(),
            1,
            "the completed runtime turn is not re-added as live"
        );
        let edit = detail
            .items
            .iter()
            .find(|item| item.kind == TurnItemKind::FileChange)
            .expect("projected edit item");
        assert_eq!(
            edit.detail.as_deref(),
            Some(diff),
            "the durable diff replaces the cleared placeholder"
        );
        assert!(
            edit.summary.starts_with("edit_file: --- "),
            "the summary carries the restored result: {}",
            edit.summary
        );
    }

    /// A written-back turn's messages are in the session, but the session has
    /// no record of how the turn ended, and the projection stamped every
    /// transcript turn `completed`: a turn the runtime closed as `failed`
    /// lost its error on reopen, so the transcript showed no failure while
    /// the overview filed the session under 待介入 from the live envelope
    /// (desktop: `thr_0dc9dace`, a reasoning repetition loop).
    #[test]
    fn saved_session_projection_keeps_a_written_back_turns_outcome() {
        let messages = vec![
            Message {
                role: "user".to_string(),
                content: vec![ContentBlock::Text {
                    text: "fix the panel".to_string(),
                    cache_control: None,
                }],
            },
            Message {
                role: "assistant".to_string(),
                content: vec![ContentBlock::Text {
                    text: "working on it".to_string(),
                    cache_control: None,
                }],
            },
        ];
        let session = codesmith_session::store::create_saved_session_with_id_and_mode(
            "sess_failed".to_string(),
            &messages,
            "test-model",
            std::path::Path::new("/tmp/projected"),
            0,
            None,
            Some("agent"),
        );
        // Ended before the session's last write-back: not live, so the
        // projection reads the turn from the transcript.
        let ended = session.metadata.updated_at - chrono::Duration::seconds(1);
        let error = "reasoning repetition loop: the last 256 bytes of reasoning recurred 8+ times within 64 KiB; aborting the stream";
        let runtime = ThreadDetail {
            thread: sample_thread("sess_failed"),
            turns: vec![TurnRecord {
                schema_version: CURRENT_RUNTIME_SCHEMA_VERSION,
                id: "turn_failed".to_string(),
                thread_id: "sess_failed".to_string(),
                status: RuntimeTurnStatus::Failed,
                input_summary: summarize_text("fix the panel", SUMMARY_LIMIT),
                created_at: ended,
                started_at: Some(ended),
                ended_at: Some(ended),
                duration_ms: Some(1_668_666),
                usage: None,
                error: Some(error.to_string()),
                end_reason: None,
                item_ids: Vec::new(),
                steer_count: 0,
                tool_catalog: None,
                base_url: None,
                model: None,
            }],
            items: Vec::new(),
            queue: Vec::new(),
            latest_seq: 0,
            turn_usages: Vec::new(),
        };

        let detail = project_saved_session_detail(&session, Some(runtime));

        assert_eq!(
            detail.turns.len(),
            1,
            "the written-back turn is not re-added as live"
        );
        let turn = &detail.turns[0];
        assert!(
            turn.id.starts_with("turn_sr_"),
            "the transcript's own turn, stamped: {}",
            turn.id
        );
        assert_eq!(turn.status, RuntimeTurnStatus::Failed);
        assert_eq!(turn.error.as_deref(), Some(error));
        assert!(turn.usage.is_none(), "usage stays on the session ledger");
    }

    /// The engine frames every prompt as [`<turn_meta>` envelope, prompt text]
    /// (`engine::turn_meta`): the envelope is model-facing context the user
    /// never typed. The live `user/message` carries the raw input, so a replay
    /// that showed the envelope read as the message changing after a reload
    /// (desktop: `thr_a5795570`, the working-set block above the prompt).
    #[test]
    fn saved_session_projection_strips_the_turn_meta_envelope() {
        let envelope = "<turn_meta>\nCurrent local date: 2026-12-16\nWorking directory: /tmp/projected\n</turn_meta>";
        let messages = vec![
            Message {
                role: "user".to_string(),
                content: vec![
                    ContentBlock::Text {
                        text: envelope.to_string(),
                        cache_control: None,
                    },
                    ContentBlock::Text {
                        text: "fix it".to_string(),
                        cache_control: None,
                    },
                ],
            },
            Message {
                role: "assistant".to_string(),
                content: vec![ContentBlock::Text {
                    text: "done".to_string(),
                    cache_control: None,
                }],
            },
            // Older sessions carry the envelope inline in the first text block.
            Message {
                role: "user".to_string(),
                content: vec![ContentBlock::Text {
                    text: format!("{envelope}\nagain"),
                    cache_control: None,
                }],
            },
            Message {
                role: "assistant".to_string(),
                content: vec![ContentBlock::Text {
                    text: "bye".to_string(),
                    cache_control: None,
                }],
            },
        ];
        let session = codesmith_session::store::create_saved_session_with_id_and_mode(
            "sess_meta".to_string(),
            &messages,
            "test-model",
            std::path::Path::new("/tmp/projected"),
            0,
            None,
            Some("agent"),
        );
        let detail = project_saved_session_detail(&session, None);
        let prompts: Vec<&str> = detail
            .items
            .iter()
            .filter(|item| item.kind == TurnItemKind::UserMessage)
            .filter_map(|item| item.detail.as_deref())
            .collect();
        assert_eq!(prompts, vec!["fix it", "again"]);
        assert!(
            detail
                .turns
                .iter()
                .all(|turn| !turn.input_summary.contains("turn_meta")),
            "the turn summaries name the prompt, not the envelope: {:?}",
            detail
                .turns
                .iter()
                .map(|t| &t.input_summary)
                .collect::<Vec<_>>()
        );
    }

    /// The turn-end write-back is the one-way snapshot's replacement: a UI
    /// conversation creates its session file on the first completed turn and
    /// later turns update that same file (messages, token total, title).
    #[tokio::test]
    async fn turn_write_back_creates_and_updates_the_saved_session() -> Result<()> {
        let dir = test_runtime_dir();
        let store = Arc::new(FileSessionStore::new(dir.join("sessions"))?);
        let manager = test_manager(dir)?.with_session_store(store.clone());
        let thread = manager
            .create_thread(CreateThreadRequest {
                worker_model: None,
                model: Some("test-model".to_string()),
                workspace: Some(PathBuf::from("/tmp/ui-workspace")),
                mode: Some("agent".to_string()),
                allow_shell: None,
                trust_mode: None,
                auto_approve: None,
                archived: false,
                system_prompt: None,
                task_id: None,
            })
            .await?;
        manager
            .update_thread_record(&thread.id, |record| {
                record.title = Some("UI chat".to_string());
            })
            .await?;
        // What `monitor_turn` does before writing back: read the record as
        // it is now, so a UI edit during the turn lands in the session.
        let thread = manager.get_thread(&thread.id).await?;
        let text = |role: &str, body: &str| Message {
            role: role.to_string(),
            content: vec![ContentBlock::Text {
                text: body.to_string(),
                cache_control: None,
            }],
        };
        let first = vec![text("user", "hello"), text("assistant", "hi")];
        let first_usage = Usage {
            input_tokens: 10,
            output_tokens: 2,
            ..Usage::default()
        };
        manager
            .persist_session_snapshot(
                &thread,
                &first,
                None,
                Some(&first_usage),
                Some("test-model"),
            )
            .await?;
        let saved = store.load_session(&thread.id)?;
        assert_eq!(saved.messages.len(), 2);
        assert_eq!(saved.metadata.total_tokens, 12);
        assert_eq!(
            saved.metadata.turn_usages,
            vec![first_usage.clone()],
            "the first write-back opens the ledger"
        );
        assert_eq!(saved.metadata.title, "UI chat");
        assert_eq!(saved.metadata.workspace, PathBuf::from("/tmp/ui-workspace"));
        assert_eq!(saved.metadata.mode.as_deref(), Some("agent"));

        let second = vec![
            text("user", "hello"),
            text("assistant", "hi"),
            text("user", "more"),
            text("assistant", "sure"),
        ];
        let second_usage = Usage {
            input_tokens: 5,
            output_tokens: 3,
            prompt_cache_hit_tokens: Some(4),
            ..Usage::default()
        };
        manager
            .persist_session_snapshot(
                &thread,
                &second,
                None,
                Some(&second_usage),
                Some("test-model"),
            )
            .await?;
        let saved = store.load_session(&thread.id)?;
        assert_eq!(saved.messages.len(), 4);
        assert_eq!(saved.metadata.total_tokens, 20, "token totals accumulate");
        assert_eq!(
            saved.metadata.turn_usages,
            vec![first_usage, second_usage],
            "each write-back appends its turn's sample to the ledger"
        );
        // The detail projection carries the ledger whole, so a client sums
        // whole-log usage the transcript-only turns cannot show.
        let projected = project_saved_session_detail(&saved, None);
        assert_eq!(projected.turn_usages.len(), 2);
        assert!(projected.turns.iter().all(|turn| turn.usage.is_none()));
        assert_eq!(saved.metadata.created_at, thread.created_at);
        Ok(())
    }

    fn sample_thread(thread_id: &str) -> ThreadRecord {
        let now = Utc::now();
        ThreadRecord {
            schema_version: CURRENT_RUNTIME_SCHEMA_VERSION,
            id: thread_id.to_string(),
            created_at: now,
            updated_at: now,
            model: DEFAULT_TEXT_MODEL.to_string(),
            workspace: PathBuf::from("."),
            mode: AppMode::Agent.as_setting().to_string(),
            allow_shell: false,
            trust_mode: false,
            auto_approve: false,
            latest_turn_id: None,
            latest_response_bookmark: None,
            archived: false,
            system_prompt: None,
            task_id: None,
            title: None,
            language: None,
            coherence_state: CoherenceState::default(),
            queue: Vec::new(),
            origin: None,
            parent_id: None,
            agent_type: None,
            spawn_depth: None,
            subagent_mode: None,
            subagent_status: None,
            subagent_descriptor_seq: None,
            worker_model: None,
        }
    }

    fn sample_turn(thread_id: &str, turn_id: &str, status: RuntimeTurnStatus) -> TurnRecord {
        let now = Utc::now();
        TurnRecord {
            schema_version: CURRENT_RUNTIME_SCHEMA_VERSION,
            id: turn_id.to_string(),
            thread_id: thread_id.to_string(),
            status,
            input_summary: "sample".to_string(),
            created_at: now,
            started_at: Some(now),
            ended_at: None,
            duration_ms: None,
            usage: None,
            error: None,
            end_reason: None,
            item_ids: Vec::new(),
            steer_count: 0,
            tool_catalog: None,
            base_url: None,
            model: None,
        }
    }

    fn sample_item(
        turn_id: &str,
        item_id: &str,
        status: TurnItemLifecycleStatus,
    ) -> TurnItemRecord {
        TurnItemRecord {
            schema_version: CURRENT_RUNTIME_SCHEMA_VERSION,
            id: item_id.to_string(),
            turn_id: turn_id.to_string(),
            kind: TurnItemKind::Status,
            status,
            summary: "sample item".to_string(),
            detail: None,
            metadata: None,
            artifact_refs: Vec::new(),
            started_at: Some(Utc::now()),
            ended_at: None,
        }
    }

    async fn install_mock_engine(
        manager: &RuntimeThreadManager,
        thread_id: &str,
    ) -> crate::core::engine::MockEngineHandle {
        let harness = mock_engine_handle();
        let mut active = manager.active.lock().await;
        let queue = manager
            .get_thread(thread_id)
            .await
            .map(|thread| thread.queue.clone())
            .unwrap_or_default();
        active.engines.insert(
            thread_id.to_string(),
            ActiveThreadState {
                engine: harness.handle.clone(),
                active_turn: None,
                queue,
                goal_state: new_shared_goal_state(),
                retire_at_turn_end: false,
            },
        );
        touch_lru(&mut active.lru, thread_id);
        drop(active);
        // Production parity: the single event reader owns the fake engine's
        // events, exactly as `ensure_engine_loaded` spawns one for a real
        // engine.
        if let Ok(thread) = manager.get_thread(thread_id).await {
            let manager = Arc::new(manager.clone());
            let engine = harness.handle.clone();
            codesmith_agent_runtime::utils::spawn_supervised(
                "thread-idle-monitor-test",
                std::panic::Location::caller(),
                async move {
                    manager.run_idle_monitor(thread, engine).await;
                },
            );
        }
        harness
    }

    async fn wait_for_terminal_turn(
        manager: &RuntimeThreadManager,
        turn_id: &str,
        timeout: Duration,
    ) -> Result<TurnRecord> {
        let deadline = Instant::now() + timeout;
        loop {
            let turn = manager.store.load_turn(turn_id)?;
            if matches!(
                turn.status,
                RuntimeTurnStatus::Completed
                    | RuntimeTurnStatus::Failed
                    | RuntimeTurnStatus::Interrupted
                    | RuntimeTurnStatus::Canceled
            ) {
                return Ok(turn);
            }
            if Instant::now() >= deadline {
                bail!("Timed out waiting for turn {turn_id}");
            }
            sleep(Duration::from_millis(20)).await;
        }
    }

    /// Poll the thread's event stream until one record matches.
    async fn wait_for_thread_event(
        manager: &RuntimeThreadManager,
        thread_id: &str,
        timeout: Duration,
        matches: impl Fn(&RuntimeEventRecord) -> bool,
    ) -> Result<()> {
        let deadline = Instant::now() + timeout;
        loop {
            if manager.events_since(thread_id, None)?.iter().any(&matches) {
                return Ok(());
            }
            if Instant::now() >= deadline {
                bail!("Timed out waiting for a thread event on {thread_id}");
            }
            sleep(Duration::from_millis(20)).await;
        }
    }

    #[test]
    fn store_load_thread_rejects_newer_schema_version() {
        let dir = test_runtime_dir();
        let store = RuntimeThreadStore::open(dir.clone()).expect("open store");

        // Construct a thread record persisted with a future schema version.
        let mut thread = sample_thread("thr_future");
        thread.schema_version = CURRENT_RUNTIME_SCHEMA_VERSION + 1;

        // Bypass save_thread (which would respect our local schema_version)
        // by writing the JSON directly so we can simulate a future writer.
        let path = store.threads_dir.join(format!("{}.json", thread.id));
        std::fs::create_dir_all(path.parent().unwrap()).expect("mkdirs");
        let payload = serde_json::to_string(&thread).expect("serialize thread");
        std::fs::write(&path, payload).expect("write thread");

        let err = store
            .load_thread(&thread.id)
            .expect_err("load_thread must reject newer schema");
        let msg = format!("{err:#}");
        assert!(msg.contains("newer than supported"), "got: {msg}");

        // Cleanup so we don't leak across tests.
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn current_runtime_schema_version_is_two_on_v066() {
        // Locks the bump in (issue #124). Bump deliberately when persisted
        // shape changes.
        assert_eq!(CURRENT_RUNTIME_SCHEMA_VERSION, 2);
    }

    #[test]
    fn store_rejects_path_like_record_ids() {
        let dir = test_runtime_dir();
        let store = RuntimeThreadStore::open(dir.clone()).expect("open store");

        let err = store
            .load_thread("../outside")
            .expect_err("path traversal id should fail");
        assert!(
            format!("{err:#}").contains("unsupported characters"),
            "got: {err:#}"
        );

        let mut thread = sample_thread("thr_bad/id");
        let err = store
            .save_thread(&thread)
            .expect_err("path separator id should fail");
        assert!(
            format!("{err:#}").contains("unsupported characters"),
            "got: {err:#}"
        );

        thread.id = " thr_bad".to_string();
        let err = store
            .save_thread(&thread)
            .expect_err("whitespace id should fail");
        assert!(format!("{err:#}").contains("whitespace"), "got: {err:#}");

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn store_load_turn_rejects_newer_schema_version() {
        let dir = test_runtime_dir();
        let store = RuntimeThreadStore::open(dir.clone()).expect("open store");

        let mut turn = sample_turn("thr_t", "trn_future", RuntimeTurnStatus::InProgress);
        turn.schema_version = CURRENT_RUNTIME_SCHEMA_VERSION + 1;

        let path = store.turns_dir.join(format!("{}.json", turn.id));
        std::fs::create_dir_all(path.parent().unwrap()).expect("mkdirs");
        std::fs::write(&path, serde_json::to_string(&turn).expect("serialize turn"))
            .expect("write turn");

        let err = store
            .load_turn(&turn.id)
            .expect_err("load_turn must reject newer schema");
        assert!(
            format!("{err:#}").contains("newer than supported"),
            "got: {err:#}"
        );

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn store_load_item_rejects_newer_schema_version() {
        let dir = test_runtime_dir();
        let store = RuntimeThreadStore::open(dir.clone()).expect("open store");

        let mut item = sample_item("trn_t", "itm_future", TurnItemLifecycleStatus::InProgress);
        item.schema_version = CURRENT_RUNTIME_SCHEMA_VERSION + 1;

        let path = store.items_dir.join(format!("{}.json", item.id));
        std::fs::create_dir_all(path.parent().unwrap()).expect("mkdirs");
        std::fs::write(&path, serde_json::to_string(&item).expect("serialize item"))
            .expect("write item");

        let err = store
            .load_item(&item.id)
            .expect_err("load_item must reject newer schema");
        assert!(
            format!("{err:#}").contains("newer than supported"),
            "got: {err:#}"
        );

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn enforce_lru_capacity_does_not_loop_when_all_threads_are_active() {
        let mut active = ActiveThreads::default();
        let harness_a = mock_engine_handle();
        let harness_b = mock_engine_handle();

        active.engines.insert(
            "thr_a".to_string(),
            ActiveThreadState {
                engine: harness_a.handle,
                active_turn: Some(ActiveTurnState {
                    turn_id: "turn_a".to_string(),
                    interrupt_requested: false,
                    auto_approve: true,
                    trust_mode: false,
                }),
                queue: Vec::new(),
                goal_state: new_shared_goal_state(),
                retire_at_turn_end: false,
            },
        );
        active.engines.insert(
            "thr_b".to_string(),
            ActiveThreadState {
                engine: harness_b.handle,
                active_turn: Some(ActiveTurnState {
                    turn_id: "turn_b".to_string(),
                    interrupt_requested: false,
                    auto_approve: true,
                    trust_mode: false,
                }),
                queue: Vec::new(),
                goal_state: new_shared_goal_state(),
                retire_at_turn_end: false,
            },
        );
        active.lru.push_back("thr_a".to_string());
        active.lru.push_back("thr_b".to_string());

        let evicted = enforce_lru_capacity(&mut active, 2);
        assert!(evicted.is_empty(), "no idle threads should be evicted");
        assert_eq!(active.engines.len(), 2);
        assert_eq!(active.lru.len(), 2);
    }

    #[test]
    fn approval_decision_matches_auto_approve_and_trust_mode() {
        assert!(matches!(
            RuntimeThreadManager::approval_decision(false, false, false),
            RuntimeApprovalDecision::DenyTool
        ));
        assert!(matches!(
            RuntimeThreadManager::approval_decision(true, false, false),
            RuntimeApprovalDecision::ApproveTool
        ));
        assert!(matches!(
            RuntimeThreadManager::approval_decision(true, false, true),
            RuntimeApprovalDecision::DenyTool
        ));
        assert!(matches!(
            RuntimeThreadManager::approval_decision(true, true, true),
            RuntimeApprovalDecision::RetryWithFullAccess
        ));
    }

    #[test]
    fn open_recovers_queued_and_in_progress_turns() -> Result<()> {
        let runtime_dir = test_runtime_dir();
        let store = RuntimeThreadStore::open(runtime_dir.clone())?;
        let thread = sample_thread("thr_recover");
        store.save_thread(&thread)?;

        let mut queued_turn = sample_turn(&thread.id, "turn_queued", RuntimeTurnStatus::Queued);
        let mut in_progress_turn =
            sample_turn(&thread.id, "turn_running", RuntimeTurnStatus::InProgress);
        let completed_turn = sample_turn(&thread.id, "turn_done", RuntimeTurnStatus::Completed);

        let queued_item = sample_item(
            &queued_turn.id,
            "item_queued",
            TurnItemLifecycleStatus::Queued,
        );
        let in_progress_item = sample_item(
            &in_progress_turn.id,
            "item_running",
            TurnItemLifecycleStatus::InProgress,
        );
        let completed_item = sample_item(
            &completed_turn.id,
            "item_done",
            TurnItemLifecycleStatus::Completed,
        );

        queued_turn.item_ids = vec![queued_item.id.clone()];
        in_progress_turn.item_ids = vec![in_progress_item.id.clone()];

        store.save_item(&queued_item)?;
        store.save_item(&in_progress_item)?;
        store.save_item(&completed_item)?;
        store.save_turn(&queued_turn)?;
        store.save_turn(&in_progress_turn)?;
        store.save_turn(&completed_turn)?;

        let manager = test_manager(runtime_dir)?;

        let queued_turn = manager.store.load_turn(&queued_turn.id)?;
        assert_eq!(queued_turn.status, RuntimeTurnStatus::Interrupted);
        assert_eq!(queued_turn.error.as_deref(), Some(RUNTIME_RESTART_REASON));
        assert!(queued_turn.ended_at.is_some());
        assert!(queued_turn.duration_ms.is_some());

        let in_progress_turn = manager.store.load_turn(&in_progress_turn.id)?;
        assert_eq!(in_progress_turn.status, RuntimeTurnStatus::Interrupted);
        assert_eq!(
            in_progress_turn.error.as_deref(),
            Some(RUNTIME_RESTART_REASON)
        );
        assert!(in_progress_turn.ended_at.is_some());
        assert!(in_progress_turn.duration_ms.is_some());

        let completed_turn = manager.store.load_turn(&completed_turn.id)?;
        assert_eq!(completed_turn.status, RuntimeTurnStatus::Completed);
        assert!(completed_turn.error.is_none());

        let queued_item = manager.store.load_item("item_queued")?;
        assert_eq!(queued_item.status, TurnItemLifecycleStatus::Interrupted);
        assert!(queued_item.ended_at.is_some());

        let in_progress_item = manager.store.load_item("item_running")?;
        assert_eq!(
            in_progress_item.status,
            TurnItemLifecycleStatus::Interrupted
        );
        assert!(in_progress_item.ended_at.is_some());

        let completed_item = manager.store.load_item("item_done")?;
        assert_eq!(completed_item.status, TurnItemLifecycleStatus::Completed);

        Ok(())
    }

    #[tokio::test]
    async fn thread_lifecycle_persists_across_restart() -> Result<()> {
        let runtime_dir = test_runtime_dir();
        let manager = test_manager(runtime_dir.clone())?;
        let thread = manager
            .create_thread(CreateThreadRequest {
                worker_model: None,
                model: None,
                workspace: None,
                mode: None,
                allow_shell: None,
                trust_mode: None,
                auto_approve: None,
                archived: false,
                system_prompt: None,
                task_id: None,
            })
            .await?;

        let harness = install_mock_engine(&manager, &thread.id).await;
        let mut rx_op = harness.rx_op;
        let tx_event = harness.tx_event;
        tokio::spawn(async move {
            if matches!(rx_op.recv().await, Some(Op::SendMessage { .. })) {
                let _ = tx_event
                    .send(EngineEvent::TurnStarted {
                        turn_id: "engine_turn_1".to_string(),
                        synthesized: false,
                    })
                    .await;
                let _ = tx_event
                    .send(EngineEvent::MessageStarted { index: 0 })
                    .await;
                let _ = tx_event
                    .send(EngineEvent::MessageDelta {
                        index: 0,
                        content: "mock response".to_string(),
                    })
                    .await;
                let _ = tx_event
                    .send(EngineEvent::MessageComplete { index: 0 })
                    .await;
                let _ = tx_event
                    .send(EngineEvent::CoherenceState {
                        state: CoherenceState::GettingCrowded,
                        label: "getting crowded".to_string(),
                        description: "The session is approaching context pressure.".to_string(),
                        reason: "test capacity signal".to_string(),
                    })
                    .await;
                let _ = tx_event
                    .send(EngineEvent::TurnComplete {
                        usage: Usage {
                            input_tokens: 10,
                            output_tokens: 12,
                            ..Usage::default()
                        },
                        status: TurnOutcomeStatus::Completed,
                        error: None,
                        end_reason: None,
                        tool_catalog: None,
                        base_url: None,
                        reported_model: None,
                        failed_attempts: Vec::new(),
                    })
                    .await;
            }
        });

        let turn = manager
            .start_turn(
                &thread.id,
                StartTurnRequest {
                    prompt: "first prompt".to_string(),
                    input_summary: None,
                    model: None,
                    mode: None,
                    allow_shell: None,
                    trust_mode: None,
                    auto_approve: None,
                    attachments: Vec::new(),
                },
            )
            .await?;
        let completed = wait_for_terminal_turn(&manager, &turn.id, Duration::from_secs(2)).await?;
        assert_eq!(completed.status, RuntimeTurnStatus::Completed);

        drop(manager);

        let reopened = test_manager(runtime_dir)?;
        let detail = reopened.get_thread_detail(&thread.id).await?;
        assert_eq!(detail.thread.id, thread.id);
        assert_eq!(
            detail.thread.coherence_state,
            CoherenceState::GettingCrowded
        );
        assert_eq!(detail.turns.len(), 1);
        assert!(detail.latest_seq >= 1);
        assert!(!detail.items.is_empty());
        let events = reopened.events_since(&thread.id, None)?;
        assert!(
            events.iter().any(|ev| ev.event == "turn.completed"),
            "expected turn.completed event after restart"
        );
        assert!(
            events.iter().any(|ev| ev.event == "coherence.state"
                && ev.payload.get("state").and_then(serde_json::Value::as_str)
                    == Some("getting_crowded")),
            "expected machine-readable coherence event after restart"
        );
        Ok(())
    }

    #[tokio::test]
    async fn final_message_completion_carries_turn_usage_and_tool_items_keep_arguments()
    -> Result<()> {
        let runtime_dir = test_runtime_dir();
        let manager = test_manager(runtime_dir)?;
        let thread = manager
            .create_thread(CreateThreadRequest {
                worker_model: None,
                model: None,
                workspace: None,
                mode: None,
                allow_shell: None,
                trust_mode: None,
                auto_approve: None,
                archived: false,
                system_prompt: None,
                task_id: None,
            })
            .await?;

        let harness = install_mock_engine(&manager, &thread.id).await;
        let mut rx_op = harness.rx_op;
        let tx_event = harness.tx_event;
        tokio::spawn(async move {
            if matches!(rx_op.recv().await, Some(Op::SendMessage { .. })) {
                let _ = tx_event
                    .send(EngineEvent::TurnStarted {
                        turn_id: "engine_turn_1".to_string(),
                        synthesized: false,
                    })
                    .await;
                // Tool first: its item must complete BEFORE the message's.
                let _ = tx_event
                    .send(EngineEvent::ToolCallStarted {
                        id: "call_1".to_string(),
                        name: "write_file".to_string(),
                        input: json!({ "path": "a.txt", "content": "hi" }),
                    })
                    .await;
                let _ = tx_event
                    .send(EngineEvent::ToolCallComplete {
                        id: "call_1".to_string(),
                        name: "write_file".to_string(),
                        result: Ok(codesmith_tools::ToolResult {
                            canonical: None,
                            content: "wrote a.txt".to_string(),
                            success: true,
                            metadata: Some(json!({ "bytes": 2 })),
                        }),
                    })
                    .await;
                let _ = tx_event
                    .send(EngineEvent::MessageStarted { index: 0 })
                    .await;
                let _ = tx_event
                    .send(EngineEvent::MessageDelta {
                        index: 0,
                        content: "done".to_string(),
                    })
                    .await;
                let _ = tx_event
                    .send(EngineEvent::MessageComplete { index: 0 })
                    .await;
                let _ = tx_event
                    .send(EngineEvent::TurnComplete {
                        usage: Usage {
                            input_tokens: 100,
                            output_tokens: 7,
                            prompt_cache_hit_tokens: Some(90),
                            prompt_cache_miss_tokens: Some(10),
                            ..Usage::default()
                        },
                        status: TurnOutcomeStatus::Completed,
                        error: None,
                        end_reason: None,
                        tool_catalog: None,
                        base_url: None,
                        reported_model: None,
                        failed_attempts: Vec::new(),
                    })
                    .await;
            }
        });

        let turn = manager
            .start_turn(
                &thread.id,
                StartTurnRequest {
                    prompt: "write and summarize".to_string(),
                    input_summary: None,
                    model: None,
                    mode: None,
                    allow_shell: None,
                    trust_mode: None,
                    auto_approve: None,
                    attachments: Vec::new(),
                },
            )
            .await?;
        let completed = wait_for_terminal_turn(&manager, &turn.id, Duration::from_secs(2)).await?;
        assert_eq!(completed.status, RuntimeTurnStatus::Completed);

        let events = manager.events_since(&thread.id, None)?;
        // The message's deferred completion carries the turn's usage, and it
        // lands after the tool's completion but before the turn's.
        let message_completed = events
            .iter()
            .position(|ev| {
                ev.event == "item.completed"
                    && ev
                        .payload
                        .pointer("/item/kind")
                        .and_then(serde_json::Value::as_str)
                        == Some("agent_message")
            })
            .expect("message item.completed emitted");
        let tool_completed = events
            .iter()
            .position(|ev| {
                ev.event == "item.completed"
                    && ev
                        .payload
                        .pointer("/item/kind")
                        .and_then(serde_json::Value::as_str)
                        == Some("file_change")
            })
            .expect("tool item.completed emitted (write_file maps to file_change)");
        let turn_completed = events
            .iter()
            .position(|ev| ev.event == "turn.completed")
            .expect("turn.completed emitted");
        assert!(tool_completed < message_completed, "tool settles first");
        assert!(
            message_completed < turn_completed,
            "message before turn end"
        );
        let usage = events[message_completed].payload.get("usage").cloned();
        assert_eq!(
            usage,
            Some(json!({
                "input_tokens": 100, "output_tokens": 7,
                "prompt_cache_hit_tokens": 90, "prompt_cache_miss_tokens": 10,
            })),
            "the final agent completion carries the turn's usage"
        );

        // The durable tool item keeps its arguments alongside the result's
        // own metadata, so replays render the call's input.
        let detail = manager.get_thread_detail(&thread.id).await?;
        let tool_item = detail
            .items
            .iter()
            .find(|item| item.kind == TurnItemKind::FileChange)
            .expect("durable tool item (write_file maps to file_change)");
        let metadata = tool_item.metadata.as_ref().expect("tool metadata");
        assert_eq!(
            metadata.get("arguments"),
            Some(&json!({ "path": "a.txt", "content": "hi" })),
            "arguments survive the result's metadata replacement"
        );
        assert_eq!(metadata.get("bytes"), Some(&json!(2)));
        Ok(())
    }

    /// Found through the desktop: on a live turn the final message's
    /// `item.completed` never carried the turn's usage, so a GUI client
    /// showed per-turn accounting only after a replay. The engine reports
    /// `SessionUpdated` as it files that message — between `MessageComplete`
    /// and `TurnComplete` — and the loop let that unrelayed report flush the
    /// deferred completion first.
    #[tokio::test]
    async fn an_unrelayed_engine_event_does_not_flush_the_deferred_message_completion() -> Result<()>
    {
        let manager = test_manager(test_runtime_dir())?;
        let thread = manager
            .create_thread(CreateThreadRequest {
                worker_model: None,
                model: None,
                workspace: None,
                mode: None,
                allow_shell: None,
                trust_mode: None,
                auto_approve: None,
                archived: false,
                system_prompt: None,
                task_id: None,
            })
            .await?;

        let harness = install_mock_engine(&manager, &thread.id).await;
        let mut rx_op = harness.rx_op;
        let tx_event = harness.tx_event;
        let session_id = thread.id.clone();
        tokio::spawn(async move {
            if matches!(rx_op.recv().await, Some(Op::SendMessage { .. })) {
                let _ = tx_event
                    .send(EngineEvent::TurnStarted {
                        turn_id: "engine_turn_1".to_string(),
                        synthesized: false,
                    })
                    .await;
                let _ = tx_event
                    .send(EngineEvent::MessageStarted { index: 0 })
                    .await;
                let _ = tx_event
                    .send(EngineEvent::MessageDelta {
                        index: 0,
                        content: "done".to_string(),
                    })
                    .await;
                let _ = tx_event
                    .send(EngineEvent::MessageComplete { index: 0 })
                    .await;
                // `SessionChatHistory::push` reports the filed message.
                let _ = tx_event
                    .send(EngineEvent::SessionUpdated {
                        session_id,
                        messages: std::sync::Arc::new(Vec::new()),
                        system_prompt: None,
                        model: String::new(),
                        workspace: std::path::PathBuf::new(),
                    })
                    .await;
                let _ = tx_event
                    .send(EngineEvent::TurnComplete {
                        usage: Usage {
                            input_tokens: 100,
                            output_tokens: 7,
                            prompt_cache_hit_tokens: Some(90),
                            prompt_cache_miss_tokens: Some(10),
                            ..Usage::default()
                        },
                        status: TurnOutcomeStatus::Completed,
                        error: None,
                        end_reason: None,
                        tool_catalog: None,
                        base_url: None,
                        reported_model: None,
                        failed_attempts: Vec::new(),
                    })
                    .await;
            }
        });

        let turn = manager
            .start_turn(
                &thread.id,
                StartTurnRequest {
                    prompt: "say done".to_string(),
                    input_summary: None,
                    model: None,
                    mode: None,
                    allow_shell: None,
                    trust_mode: None,
                    auto_approve: None,
                    attachments: Vec::new(),
                },
            )
            .await?;
        let completed = wait_for_terminal_turn(&manager, &turn.id, Duration::from_secs(2)).await?;
        assert_eq!(completed.status, RuntimeTurnStatus::Completed);

        let events = manager.events_since(&thread.id, None)?;
        let message_completed = events
            .iter()
            .position(|ev| {
                ev.event == "item.completed"
                    && ev
                        .payload
                        .pointer("/item/kind")
                        .and_then(serde_json::Value::as_str)
                        == Some("agent_message")
            })
            .expect("message item.completed emitted");
        let usage = events[message_completed].payload.get("usage").cloned();
        assert_eq!(
            usage,
            Some(json!({
                "input_tokens": 100, "output_tokens": 7,
                "prompt_cache_hit_tokens": 90, "prompt_cache_miss_tokens": 10,
            })),
            "the unrelayed session report must not cost the completion its usage"
        );
        Ok(())
    }

    #[tokio::test]
    async fn whole_record_saves_keep_a_parked_prompt_alive() -> Result<()> {
        let manager = test_manager(test_runtime_dir())?;
        let thread = manager
            .create_thread(CreateThreadRequest {
                worker_model: None,
                model: None,
                workspace: None,
                mode: None,
                allow_shell: None,
                trust_mode: None,
                auto_approve: None,
                archived: false,
                system_prompt: None,
                task_id: None,
            })
            .await?;
        let _harness = install_mock_engine(&manager, &thread.id).await;

        // A prompt parked while another writer's record snapshot was already
        // in flight: the in-memory mirror holds it, the durable record does
        // not yet — exactly the divergence a whole-record save outside the
        // `active` lock makes permanent (a restart or LRU eviction re-seeds
        // the mirror from the record, losing the user's prompt).
        {
            let mut active = manager.active.lock().await;
            let state = active
                .engines
                .get_mut(thread.id.as_str())
                .expect("mock engine installed");
            state.queue.push(QueuedItemRecord {
                schema_version: CURRENT_RUNTIME_SCHEMA_VERSION,
                id: "qitem_parked".to_string(),
                text: "parked prompt".to_string(),
                appendix: None,
                image_paths: Vec::new(),
                attachments_metadata: None,
                rpc_id: None,
                input_summary: "parked prompt".to_string(),
                created_at: Utc::now(),
            });
        }

        // The stale-snapshot field write: update_thread loads the record,
        // whose queue predates the park.
        manager
            .update_thread(
                &thread.id,
                UpdateThreadRequest {
                    title: Some("Renamed".to_string()),
                    ..Default::default()
                },
            )
            .await?;

        let record = manager.store.load_thread(&thread.id)?;
        assert_eq!(
            record
                .queue
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            vec!["qitem_parked"],
            "the parked prompt survives a concurrent whole-record save"
        );
        assert_eq!(record.title.as_deref(), Some("Renamed"));
        Ok(())
    }

    #[tokio::test]
    async fn create_thread_defaults_auto_approve_to_false() -> Result<()> {
        let manager = test_manager(test_runtime_dir())?;
        let thread = manager
            .create_thread(CreateThreadRequest {
                worker_model: None,
                model: None,
                workspace: None,
                mode: None,
                allow_shell: None,
                trust_mode: None,
                auto_approve: None,
                archived: false,
                system_prompt: None,
                task_id: None,
            })
            .await?;

        assert!(!thread.auto_approve);
        assert_eq!(thread.coherence_state, CoherenceState::Healthy);
        Ok(())
    }

    /// The mode owns a thread's shell (`AppMode::shell_allowed`): a thread
    /// created without `allow_shell` gets its mode's value, a request that
    /// states one keeps it (an unattended automation's restriction), and a
    /// mode `PATCH` carries the shell along unless it states its own.
    #[tokio::test]
    async fn a_threads_shell_follows_its_mode() -> Result<()> {
        let manager = test_manager(test_runtime_dir())?;
        let create = |mode: Option<&str>, allow_shell: Option<bool>| {
            manager.create_thread(CreateThreadRequest {
                mode: mode.map(str::to_string),
                allow_shell,
                ..create_request(None)
            })
        };

        // No mode, no shell flag: the agent default, with the shell.
        assert!(create(None, None).await?.allow_shell);
        assert!(!create(Some("plan"), None).await?.allow_shell);
        assert!(create(Some("yolo"), None).await?.allow_shell);
        // A request that states its own value is a restriction that stands.
        assert!(!create(Some("agent"), Some(false)).await?.allow_shell);

        // A mode PATCH moves the shell with it...
        let thread = create(Some("agent"), None).await?;
        let patched = manager
            .update_thread(
                &thread.id,
                UpdateThreadRequest {
                    mode: Some("plan".to_string()),
                    ..Default::default()
                },
            )
            .await?;
        assert!(!patched.allow_shell, "plan has no shell");
        // ...unless the same request states its own value.
        let patched = manager
            .update_thread(
                &thread.id,
                UpdateThreadRequest {
                    mode: Some("agent".to_string()),
                    allow_shell: Some(false),
                    ..Default::default()
                },
            )
            .await?;
        assert_eq!(patched.mode, "agent");
        assert!(!patched.allow_shell, "an explicit value is kept");

        Ok(())
    }

    /// A turn that restates the thread's own mode is not a mode switch: the
    /// thread's stored `allow_shell` stands. Only a turn that names a
    /// different mode takes that mode's shell (OCR review 2026-12-09: a
    /// client echoing the mode back on every turn lifted an unattended
    /// thread's explicit `allow_shell: false`).
    #[tokio::test]
    async fn a_turn_restating_the_threads_mode_keeps_its_shell_restriction() -> Result<()> {
        let manager = test_manager(test_runtime_dir())?;
        let turn = |mode: &str| StartTurnRequest {
            prompt: "run".to_string(),
            input_summary: None,
            model: None,
            mode: Some(mode.to_string()),
            allow_shell: None,
            trust_mode: None,
            auto_approve: None,
            attachments: Vec::new(),
        };
        let create = |mode: &str| CreateThreadRequest {
            mode: Some(mode.to_string()),
            allow_shell: Some(false),
            ..create_request(None)
        };

        // Same mode, other spelling: the stored restriction is what runs.
        let thread = manager.create_thread(create("agent")).await?;
        let harness = install_mock_engine(&manager, &thread.id).await;
        let mut rx_op = harness.rx_op;
        let _ = manager.start_turn(&thread.id, turn("Agent")).await?;
        match rx_op.recv().await {
            Some(Op::SendMessage { allow_shell, .. }) => assert!(
                !allow_shell,
                "restating the thread's mode lifted its restriction"
            ),
            other => panic!("expected SendMessage op, got {other:?}"),
        }

        // A real switch still takes the new mode's shell.
        let thread = manager.create_thread(create("plan")).await?;
        let harness = install_mock_engine(&manager, &thread.id).await;
        let mut rx_op = harness.rx_op;
        let _ = manager.start_turn(&thread.id, turn("yolo")).await?;
        match rx_op.recv().await {
            Some(Op::SendMessage {
                allow_shell, mode, ..
            }) => {
                assert!(allow_shell, "a turn that switches to YOLO has the shell");
                assert_eq!(mode, AppMode::Yolo);
            }
            other => panic!("expected SendMessage op, got {other:?}"),
        }

        Ok(())
    }

    #[tokio::test]
    async fn start_turn_passes_effective_auto_approve_to_engine() -> Result<()> {
        let manager = test_manager(test_runtime_dir())?;
        let thread = manager
            .create_thread(CreateThreadRequest {
                worker_model: None,
                model: None,
                workspace: None,
                mode: None,
                allow_shell: None,
                trust_mode: None,
                auto_approve: Some(false),
                archived: false,
                system_prompt: None,
                task_id: None,
            })
            .await?;

        let harness = install_mock_engine(&manager, &thread.id).await;
        let mut rx_op = harness.rx_op;

        let _turn = manager
            .start_turn(
                &thread.id,
                StartTurnRequest {
                    prompt: "override approval".to_string(),
                    input_summary: None,
                    model: None,
                    mode: None,
                    allow_shell: None,
                    trust_mode: None,
                    auto_approve: Some(true),
                    attachments: Vec::new(),
                },
            )
            .await?;

        match rx_op.recv().await {
            Some(Op::SendMessage { auto_approve, .. }) => assert!(auto_approve),
            other => panic!("expected SendMessage op, got {other:?}"),
        }

        Ok(())
    }

    /// A runtime thread's engine opts into the Agent posture's standing rule
    /// on ordinary workspace file writes. `tool_setup` scopes the flag to
    /// `Agent` + `Suggest` — the desktop's `workspace-write` preset (thread
    /// mode `agent`, `auto_approve: false`) — so its `edit_file` on a
    /// workspace path no longer raises `approval.required`; a path outside
    /// the workspace, under `.git/` or in the control plane still asks.
    #[tokio::test]
    async fn a_runtime_thread_engine_leaves_ordinary_workspace_writes_unprompted() -> Result<()> {
        let manager = test_manager(test_runtime_dir())?;
        let thread = manager.create_thread(create_request(Some(false))).await?;
        assert_eq!(thread.mode, "agent");

        let engine_cfg = manager
            .thread_engine_config(&thread, new_shared_goal_state())
            .await?;

        assert!(
            engine_cfg.unprompted_workspace_writes,
            "the workspace-write posture must not ask for ordinary workspace writes"
        );
        Ok(())
    }
    /// A posture `PATCH` on a loaded thread reaches the engine without a
    /// turn. The reader's approval auto-decision already read the record
    /// (`idle_wake_turn_honours_a_later_patch_of_auto_approve`), but the
    /// engine's own posture moved only with the next real turn, so a turn
    /// it synthesized while idle ran under the posture the `PATCH` had just
    /// replaced.
    #[tokio::test]
    async fn a_posture_patch_records_the_posture_with_the_loaded_engine() -> Result<()> {
        let manager = test_manager(test_runtime_dir())?;
        let thread = manager.create_thread(create_request(Some(true))).await?;
        let harness = install_mock_engine(&manager, &thread.id).await;
        let mut rx_op = harness.rx_op;

        let updated = manager
            .update_thread(
                &thread.id,
                UpdateThreadRequest {
                    mode: Some("plan".to_string()),
                    auto_approve: Some(false),
                    ..Default::default()
                },
            )
            .await?;

        match tokio::time::timeout(Duration::from_secs(2), rx_op.recv()).await {
            Ok(Some(Op::ChangeMode { posture })) => assert_eq!(
                posture,
                TurnPosture {
                    mode: AppMode::Plan,
                    allow_shell: updated.allow_shell,
                    trust_mode: false,
                    auto_approve: false,
                    approval_mode: codesmith_agent_runtime::mode::ApprovalMode::Suggest,
                    allowed_tools: None,
                    blocked_tools: Vec::new(),
                }
            ),
            other => panic!("expected a ChangeMode op, got {other:?}"),
        }

        // A `PATCH` that moves no posture field records nothing.
        manager
            .update_thread(
                &thread.id,
                UpdateThreadRequest {
                    title: Some("renamed".to_string()),
                    ..Default::default()
                },
            )
            .await?;
        assert!(
            tokio::time::timeout(Duration::from_millis(200), rx_op.recv())
                .await
                .is_err(),
            "a title PATCH must not record a posture"
        );

        Ok(())
    }

    /// The per-thread secondary model: a create stores it trimmed (blank =
    /// unset), a `PATCH` selects it or clears it with an empty string, and
    /// because a resident engine reads the worker model into its tool
    /// context at build, the PATCH retires an idle engine (`Op::Shutdown`) so
    /// the next turn rebuilds with the new model. An empty `model` PATCH
    /// restores the runtime's default model — the desktop's "follow the
    /// global config" once a workspace preference is cleared.
    #[tokio::test]
    async fn worker_model_rides_create_and_patch_and_retires_the_idle_engine() -> Result<()> {
        let manager = test_manager(test_runtime_dir())?;
        let pinned = manager
            .create_thread(CreateThreadRequest {
                worker_model: Some("  beta ".to_string()),
                ..create_request(None)
            })
            .await?;
        assert_eq!(pinned.worker_model.as_deref(), Some("beta"));
        let blank = manager
            .create_thread(CreateThreadRequest {
                worker_model: Some("   ".to_string()),
                ..create_request(None)
            })
            .await?;
        assert_eq!(
            blank.worker_model, None,
            "a blank create follows the global setting"
        );
        assert_eq!(
            manager
                .create_thread(create_request(None))
                .await?
                .worker_model,
            None
        );

        let harness = install_mock_engine(&manager, &blank.id).await;
        let mut rx_op = harness.rx_op;
        let patched = manager
            .update_thread(
                &blank.id,
                UpdateThreadRequest {
                    worker_model: Some("gamma".to_string()),
                    ..Default::default()
                },
            )
            .await?;
        assert_eq!(patched.worker_model.as_deref(), Some("gamma"));
        match tokio::time::timeout(Duration::from_secs(2), rx_op.recv()).await {
            Ok(Some(Op::Shutdown)) => {}
            other => panic!("an idle engine retires on a worker-model PATCH, got {other:?}"),
        }
        assert!(
            !manager.active.lock().await.engines.contains_key(&blank.id),
            "the retired engine left the active map"
        );

        let cleared = manager
            .update_thread(
                &blank.id,
                UpdateThreadRequest {
                    worker_model: Some(String::new()),
                    ..Default::default()
                },
            )
            .await?;
        assert_eq!(
            cleared.worker_model, None,
            "an empty string clears the per-thread choice"
        );
        assert_eq!(cleared.model, blank.model, "the main model is untouched");

        let reset = manager
            .update_thread(
                &blank.id,
                UpdateThreadRequest {
                    model: Some(String::new()),
                    ..Default::default()
                },
            )
            .await?;
        assert_eq!(
            reset.model,
            manager.config.default_model(),
            "an empty model restores the runtime default"
        );
        assert!(
            manager
                .update_thread(&blank.id, UpdateThreadRequest::default())
                .await
                .is_err(),
            "a PATCH naming no field is still refused"
        );

        Ok(())
    }

    /// Answers the first `SendMessage` with `TurnStarted` and holds its
    /// `TurnComplete` until `release` fires, so a test can land a change
    /// mid-turn; every later send completes at once, as `answer_every_send`.
    async fn hold_first_turn(
        mut rx_op: tokio::sync::mpsc::Receiver<Op>,
        tx_event: tokio::sync::mpsc::Sender<EngineEvent>,
        release: tokio::sync::oneshot::Receiver<()>,
    ) {
        let mut release = Some(release);
        while let Some(op) = rx_op.recv().await {
            if !matches!(op, Op::SendMessage { .. }) {
                continue;
            }
            let _ = tx_event
                .send(EngineEvent::TurnStarted {
                    turn_id: "engine_turn".to_string(),
                    synthesized: false,
                })
                .await;
            if let Some(release) = release.take() {
                let _ = release.await;
            }
            let _ = tx_event
                .send(EngineEvent::TurnComplete {
                    usage: Usage::default(),
                    status: TurnOutcomeStatus::Completed,
                    error: None,
                    end_reason: None,
                    tool_catalog: None,
                    base_url: None,
                    reported_model: None,
                    failed_attempts: Vec::new(),
                })
                .await;
        }
    }

    /// A `worker_model` PATCH that lands mid-turn retires the engine when
    /// the turn ends. A prompt parked behind that turn used to wait on the
    /// retirement too: the drain after the turn found no loaded engine
    /// ("Thread engine not loaded") and the prompt sat in the inbox until
    /// the next enqueue. The drain now rebuilds the engine first, so the
    /// parked prompt starts on the one that reads the new model.
    #[tokio::test]
    async fn a_worker_model_patch_mid_turn_keeps_the_parked_prompt_running() -> Result<()> {
        let _home = ScratchHome::mount();
        let manager = test_manager(test_runtime_dir())?;
        let thread = attachment_thread(&manager).await?;
        let harness = install_mock_engine(&manager, &thread.id).await;
        let retired = harness.handle.clone();
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(hold_first_turn(
            harness.rx_op,
            harness.tx_event.clone(),
            released,
        ));

        let first = manager
            .start_turn(&thread.id, plain_start_turn("first"))
            .await?;
        manager
            .enqueue(&thread.id, plain_enqueue("queued A", None))
            .await?;
        manager
            .update_thread(
                &thread.id,
                UpdateThreadRequest {
                    worker_model: Some("gamma".to_string()),
                    ..Default::default()
                },
            )
            .await?;
        {
            let active = manager.active.lock().await;
            assert!(
                active
                    .engines
                    .get(&thread.id)
                    .is_some_and(|state| state.retire_at_turn_end),
                "the retirement waits for the running turn"
            );
        }
        release
            .send(())
            .map_err(|_| anyhow::anyhow!("the held turn's reader is gone"))?;

        wait_for_terminal_turn(&manager, &first.id, Duration::from_secs(5)).await?;
        // The retired engine is rebuilt (a different one) and the parked
        // prompt is launched on it: its claim is the thread's active turn
        // and the queue is empty.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            {
                let active = manager.active.lock().await;
                if let Some(state) = active.engines.get(&thread.id)
                    && !Arc::ptr_eq(&state.engine.rx_event, &retired.rx_event)
                    && state.active_turn.is_some()
                    && state.queue.is_empty()
                {
                    break;
                }
            }
            if Instant::now() >= deadline {
                bail!("the parked prompt never started after the retirement");
            }
            sleep(Duration::from_millis(20)).await;
        }
        Ok(())
    }

    #[tokio::test]
    async fn start_turn_can_override_thread_auto_approve_to_false() -> Result<()> {
        let manager = test_manager(test_runtime_dir())?;
        let thread = manager
            .create_thread(CreateThreadRequest {
                worker_model: None,
                model: None,
                workspace: None,
                mode: None,
                allow_shell: None,
                trust_mode: None,
                auto_approve: Some(true),
                archived: false,
                system_prompt: None,
                task_id: None,
            })
            .await?;

        let harness = install_mock_engine(&manager, &thread.id).await;
        let mut rx_op = harness.rx_op;

        let _turn = manager
            .start_turn(
                &thread.id,
                StartTurnRequest {
                    prompt: "disable approval".to_string(),
                    input_summary: None,
                    model: None,
                    mode: None,
                    allow_shell: None,
                    trust_mode: None,
                    auto_approve: Some(false),
                    attachments: Vec::new(),
                },
            )
            .await?;

        match rx_op.recv().await {
            Some(Op::SendMessage { auto_approve, .. }) => assert!(!auto_approve),
            other => panic!("expected SendMessage op, got {other:?}"),
        }

        Ok(())
    }

    /// Test-only CODESMITH_HOME scoping: the attachment intake stores into
    /// the home it names, so the attachment tests here and in `runtime_api`
    /// run against a scratch home instead of the user's. One global lock —
    /// env mutation is process-wide; the same idiom config's tests use. The process-wide
    /// env mutex is held too: these tests await while mounted, and without
    /// it a concurrently-running team/mailbox test (which holds that mutex
    /// across its own awaits) could observe this home swap mid-flight.
    pub(crate) struct ScratchHome {
        _env_lock: std::sync::MutexGuard<'static, ()>,
        _lock: std::sync::MutexGuard<'static, ()>,
        previous: Option<std::ffi::OsString>,
        dir: PathBuf,
    }

    static HOME_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    impl ScratchHome {
        pub(crate) fn mount() -> Self {
            let lock = HOME_LOCK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let env_lock = codesmith_agent_runtime::test_support::lock_test_env();
            let dir = std::env::temp_dir().join(format!("codesmith-home-{}", Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            let previous = std::env::var_os("CODESMITH_HOME");
            // Safety: test-only environment mutation guarded by HOME_LOCK.
            unsafe { std::env::set_var("CODESMITH_HOME", &dir) };
            ScratchHome {
                _env_lock: env_lock,
                _lock: lock,
                previous,
                dir,
            }
        }

        /// The scratch home itself: `~/.codesmith` for as long as mounted.
        pub(crate) fn path(&self) -> &std::path::Path {
            &self.dir
        }
    }

    impl Drop for ScratchHome {
        fn drop(&mut self) {
            // Safety: test-only environment mutation guarded by HOME_LOCK.
            unsafe { std::env::remove_var("CODESMITH_HOME") };
            if let Some(previous) = self.previous.take() {
                unsafe { std::env::set_var("CODESMITH_HOME", previous) };
            }
        }
    }

    fn png_attachment(name: &str) -> TurnAttachment {
        let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
        bytes.extend_from_slice(&[0; 16]);
        use base64::Engine as _;
        TurnAttachment {
            data: base64::engine::general_purpose::STANDARD.encode(bytes),
            name: Some(name.to_string()),
            media_type: Some("image/png".to_string()),
            width: Some(3),
            height: Some(2),
        }
    }

    async fn attachment_thread(manager: &RuntimeThreadManager) -> Result<ThreadRecord> {
        manager
            .create_thread(CreateThreadRequest {
                worker_model: None,
                model: None,
                workspace: None,
                mode: None,
                allow_shell: None,
                trust_mode: None,
                auto_approve: None,
                archived: false,
                system_prompt: None,
                task_id: None,
            })
            .await
    }

    #[tokio::test]
    async fn start_turn_hands_wire_images_to_the_engine() -> Result<()> {
        let _home = ScratchHome::mount();
        let manager = test_manager(test_runtime_dir())?;
        let thread = attachment_thread(&manager).await?;
        let harness = install_mock_engine(&manager, &thread.id).await;
        let mut rx_op = harness.rx_op;

        let turn = manager
            .start_turn(
                &thread.id,
                StartTurnRequest {
                    prompt: "what is this".to_string(),
                    input_summary: None,
                    model: None,
                    mode: None,
                    allow_shell: None,
                    trust_mode: None,
                    auto_approve: None,
                    attachments: vec![png_attachment("shot.png")],
                },
            )
            .await?;

        match rx_op.recv().await {
            Some(Op::SendMessage {
                content,
                image_paths,
                ..
            }) => {
                assert_eq!(content, "what is this", "images add no message text");
                assert_eq!(image_paths.len(), 1, "the engine gets the store path");
                assert!(
                    image_paths[0].to_string_lossy().contains("attachments"),
                    "the image lives in the content-addressed store: {:?}",
                    image_paths
                );
            }
            other => panic!("expected SendMessage op, got {other:?}"),
        }

        // The settled user item records what the transcript must echo.
        let detail = manager.get_thread_detail(&thread.id).await?;
        let user_item = detail
            .items
            .iter()
            .find(|item| item.id == turn.item_ids[0])
            .unwrap();
        assert_eq!(user_item.detail.as_deref(), Some("what is this"));
        let record = &user_item.metadata.as_ref().unwrap()["attachments"][0];
        assert_eq!(record["kind"], json!("image"));
        assert_eq!(record["name"], json!("shot.png"));
        assert_eq!(record["mediaType"], json!("image/png"));
        assert_eq!(record["width"], json!(3));
        assert!(
            record["attachmentId"]
                .as_str()
                .is_some_and(|id| id.starts_with("sha256:"))
        );
        Ok(())
    }

    #[tokio::test]
    async fn start_turn_folds_file_attachments_into_the_message_text() -> Result<()> {
        let _home = ScratchHome::mount();
        let manager = test_manager(test_runtime_dir())?;
        let thread = attachment_thread(&manager).await?;
        let harness = install_mock_engine(&manager, &thread.id).await;
        let mut rx_op = harness.rx_op;

        use base64::Engine as _;
        let file = TurnAttachment {
            data: base64::engine::general_purpose::STANDARD.encode(b"# notes\nbody"),
            name: Some("notes.md".to_string()),
            media_type: None,
            width: None,
            height: None,
        };
        let turn = manager
            .start_turn(
                &thread.id,
                StartTurnRequest {
                    prompt: "read this".to_string(),
                    input_summary: None,
                    model: None,
                    mode: None,
                    allow_shell: None,
                    trust_mode: None,
                    auto_approve: None,
                    attachments: vec![file],
                },
            )
            .await?;

        match rx_op.recv().await {
            Some(Op::SendMessage {
                content,
                image_paths,
                ..
            }) => {
                assert!(
                    content.starts_with("read this\n\n[Attached file: notes.md"),
                    "the durable record carries the appendix verbatim: {content}"
                );
                assert!(content.contains("# notes"), "{content}");
                assert!(
                    image_paths.is_empty(),
                    "a text file rides the message, not the wire"
                );
            }
            other => panic!("expected SendMessage op, got {other:?}"),
        }

        let detail = manager.get_thread_detail(&thread.id).await?;
        let user_item = detail
            .items
            .iter()
            .find(|item| item.id == turn.item_ids[0])
            .unwrap();
        assert_eq!(
            record_kind(user_item),
            Some("file"),
            "the metadata still echoes the attachment"
        );
        Ok(())
    }

    fn plain_enqueue(prompt: &str, rpc_id: Option<&str>) -> EnqueueRequest {
        EnqueueRequest {
            prompt: prompt.to_string(),
            input_summary: None,
            attachments: Vec::new(),
            rpc_id: rpc_id.map(str::to_string),
        }
    }

    #[tokio::test]
    async fn enqueue_parks_when_the_thread_is_busy() -> Result<()> {
        let manager = test_manager(test_runtime_dir())?;
        let thread = attachment_thread(&manager).await?;
        let _harness = install_mock_engine(&manager, &thread.id).await;

        manager
            .start_turn(&thread.id, plain_start_turn("first"))
            .await?;

        let parked = manager
            .enqueue(&thread.id, plain_enqueue("second", Some("rpc_2")))
            .await?;
        let EnqueueResponse::Queued { item } = &parked else {
            panic!("a busy thread must park, got {parked:?}");
        };
        assert_eq!(item.text, "second");
        assert_eq!(item.rpc_id.as_deref(), Some("rpc_2"));

        let detail = manager.get_thread_detail(&thread.id).await?;
        assert_eq!(detail.queue.len(), 1, "the item is on the thread record");
        assert_eq!(detail.queue[0].id, item.id);
        assert!(
            manager
                .events_since(&thread.id, None)?
                .iter()
                .any(|event| event.event == "queue.updated"),
            "the park is announced"
        );
        Ok(())
    }

    #[tokio::test]
    async fn enqueue_starts_the_turn_when_idle() -> Result<()> {
        let manager = test_manager(test_runtime_dir())?;
        let thread = attachment_thread(&manager).await?;
        let harness = install_mock_engine(&manager, &thread.id).await;
        let mut rx_op = harness.rx_op;

        let started = manager
            .enqueue(&thread.id, plain_enqueue("right away", None))
            .await?;
        assert!(
            matches!(started, EnqueueResponse::Started { .. }),
            "an idle thread starts instead of parking: {started:?}"
        );
        match rx_op.recv().await {
            Some(Op::SendMessage { content, .. }) => assert_eq!(content, "right away"),
            other => panic!("expected SendMessage op, got {other:?}"),
        }
        assert!(
            manager
                .get_thread_detail(&thread.id)
                .await?
                .queue
                .is_empty(),
            "nothing parked"
        );
        Ok(())
    }

    /// Answers every `SendMessage` the mock engine receives with a completed
    /// turn, so each drain-started turn settles and drains the next.
    async fn answer_every_send(
        mut rx_op: tokio::sync::mpsc::Receiver<Op>,
        tx_event: tokio::sync::mpsc::Sender<EngineEvent>,
    ) {
        while let Some(op) = rx_op.recv().await {
            if !matches!(op, Op::SendMessage { .. }) {
                continue;
            }
            let _ = tx_event
                .send(EngineEvent::TurnStarted {
                    turn_id: "engine_turn".to_string(),
                    synthesized: false,
                })
                .await;
            let _ = tx_event
                .send(EngineEvent::TurnComplete {
                    usage: Usage::default(),
                    status: TurnOutcomeStatus::Completed,
                    error: None,
                    end_reason: None,
                    tool_catalog: None,
                    base_url: None,
                    reported_model: None,
                    failed_attempts: Vec::new(),
                })
                .await;
        }
    }

    #[tokio::test]
    async fn queue_drains_fifo_one_item_per_turn() -> Result<()> {
        let manager = test_manager(test_runtime_dir())?;
        let thread = attachment_thread(&manager).await?;
        let harness = install_mock_engine(&manager, &thread.id).await;
        tokio::spawn(answer_every_send(harness.rx_op, harness.tx_event.clone()));

        let first = manager
            .start_turn(&thread.id, plain_start_turn("first"))
            .await?;
        let item_a = match manager
            .enqueue(&thread.id, plain_enqueue("queued A", Some("rpc_a")))
            .await?
        {
            EnqueueResponse::Queued { item } => item,
            other => panic!("busy thread parks, got {other:?}"),
        };
        manager
            .enqueue(&thread.id, plain_enqueue("queued B", None))
            .await?;

        // Without the drain this hangs: the first turn completes and the
        // queued items never start (the regression this test pins).
        let _completed =
            wait_for_terminal_turn(&manager, &first.id, Duration::from_secs(5)).await?;
        wait_for_thread_event(&manager, &thread.id, Duration::from_secs(5), |event| {
            event.event == "turn.started"
                && event
                    .payload
                    .pointer("/turn/input_summary")
                    .and_then(Value::as_str)
                    == Some("queued A")
        })
        .await?;
        wait_for_thread_event(&manager, &thread.id, Duration::from_secs(5), |event| {
            event.event == "turn.started"
                && event
                    .payload
                    .pointer("/turn/input_summary")
                    .and_then(Value::as_str)
                    == Some("queued B")
        })
        .await?;

        // FIFO, and the pop is announced before the item's turn starts.
        let events = manager.events_since(&thread.id, None)?;
        let a_started = events
            .iter()
            .find(|event| {
                event.event == "turn.started"
                    && event
                        .payload
                        .pointer("/turn/input_summary")
                        .and_then(Value::as_str)
                        == Some("queued A")
            })
            .expect("queued A turn started");
        assert!(
            events.iter().any(|event| {
                event.event == "queue.updated"
                    && event.seq < a_started.seq
                    && event
                        .payload
                        .pointer("/items")
                        .and_then(Value::as_array)
                        .is_some_and(|items| {
                            !items
                                .iter()
                                .any(|queued| queued.get("id") == Some(&json!(item_a.id)))
                        })
            }),
            "queue.updated announces the pop before queued A's turn starts"
        );
        // The drained turn's user item carries the item's correlation id, so
        // a client matches it by identity rather than arrival order.
        assert!(
            events.iter().any(|event| {
                event.event == "item.started"
                    && event.turn_id == a_started.turn_id
                    && event
                        .payload
                        .pointer("/item/metadata/rpc_id")
                        .and_then(Value::as_str)
                        == Some("rpc_a")
            }),
            "queued A's user item carries rpc_a"
        );
        Ok(())
    }

    #[tokio::test]
    async fn edit_queued_replaces_text_and_keeps_attachments() -> Result<()> {
        let _home = ScratchHome::mount();
        let manager = test_manager(test_runtime_dir())?;
        let thread = attachment_thread(&manager).await?;
        let _harness = install_mock_engine(&manager, &thread.id).await;
        manager
            .start_turn(&thread.id, plain_start_turn("busy"))
            .await?;

        let item = match manager
            .enqueue(
                &thread.id,
                EnqueueRequest {
                    prompt: "with a picture".to_string(),
                    input_summary: None,
                    attachments: vec![png_attachment("shot.png")],
                    rpc_id: None,
                },
            )
            .await?
        {
            EnqueueResponse::Queued { item } => item,
            other => panic!("busy thread parks, got {other:?}"),
        };
        assert!(
            !item.image_paths.is_empty() && item.attachments_metadata.is_some(),
            "the parked item carries its attachments"
        );

        let edited = manager
            .edit_queued(
                &thread.id,
                &item.id,
                EditQueuedRequest {
                    prompt: "edited words".to_string(),
                },
            )
            .await?;
        assert_eq!(edited.text, "edited words");
        assert!(
            !edited.image_paths.is_empty() && edited.attachments_metadata.is_some(),
            "a text edit changes only the words: the attachments stay as enqueued"
        );
        let detail = manager.get_thread_detail(&thread.id).await?;
        assert_eq!(detail.queue[0].text, "edited words");

        let blank = manager
            .edit_queued(
                &thread.id,
                &item.id,
                EditQueuedRequest {
                    prompt: "   ".to_string(),
                },
            )
            .await;
        assert!(blank.is_err(), "whitespace-only edits are refused");

        let missing = manager
            .edit_queued(
                &thread.id,
                "qitem_missing",
                EditQueuedRequest {
                    prompt: "no such item".to_string(),
                },
            )
            .await;
        let message = format!("{}", missing.expect_err("unknown id must fail"));
        assert!(message.contains("not found"), "{message}");
        Ok(())
    }

    #[tokio::test]
    async fn remove_queued_drops_the_item() -> Result<()> {
        let manager = test_manager(test_runtime_dir())?;
        let thread = attachment_thread(&manager).await?;
        let _harness = install_mock_engine(&manager, &thread.id).await;
        manager
            .start_turn(&thread.id, plain_start_turn("busy"))
            .await?;
        let item = match manager
            .enqueue(&thread.id, plain_enqueue("to remove", None))
            .await?
        {
            EnqueueResponse::Queued { item } => item,
            other => panic!("busy thread parks, got {other:?}"),
        };

        let removed = manager.remove_queued(&thread.id, &item.id).await?;
        assert_eq!(removed.id, item.id);
        assert!(
            manager
                .get_thread_detail(&thread.id)
                .await?
                .queue
                .is_empty(),
            "the record no longer carries the item"
        );
        assert!(
            manager.remove_queued(&thread.id, &item.id).await.is_err(),
            "removing twice fails"
        );
        Ok(())
    }

    #[tokio::test]
    async fn steer_queued_injects_the_running_turn() -> Result<()> {
        let manager = test_manager(test_runtime_dir())?;
        let thread = attachment_thread(&manager).await?;
        let harness = install_mock_engine(&manager, &thread.id).await;
        let mut rx_steer = harness.rx_steer;

        // An idle thread refuses the steer outright.
        let refused = manager
            .steer_queued(&thread.id, "qitem_any")
            .await
            .expect_err("steer with no active turn must fail");
        assert!(format!("{refused}").contains("No active turn"), "{refused}");

        manager
            .start_turn(&thread.id, plain_start_turn("running"))
            .await?;
        let item = match manager
            .enqueue(&thread.id, plain_enqueue("steer me", None))
            .await?
        {
            EnqueueResponse::Queued { item } => item,
            other => panic!("busy thread parks, got {other:?}"),
        };

        let steered = manager.steer_queued(&thread.id, &item.id).await?;
        assert_eq!(steered.steer_count, 1, "the turn records the steer");
        match rx_steer.recv().await {
            Some(payload) => assert_eq!(payload.text, "steer me"),
            other => panic!("expected a steer on the engine channel, got {other:?}"),
        }
        assert!(
            manager
                .get_thread_detail(&thread.id)
                .await?
                .queue
                .is_empty(),
            "the steered item is gone from the queue"
        );
        assert!(
            manager
                .events_since(&thread.id, None)?
                .iter()
                .any(|event| event.event == "turn.steered"),
            "the steer is announced"
        );
        Ok(())
    }

    #[tokio::test]
    async fn steer_queued_delivers_attachment_items_with_their_images() -> Result<()> {
        let _home = ScratchHome::mount();
        let manager = test_manager(test_runtime_dir())?;
        let thread = attachment_thread(&manager).await?;
        let harness = install_mock_engine(&manager, &thread.id).await;
        let mut rx_steer = harness.rx_steer;
        manager
            .start_turn(&thread.id, plain_start_turn("busy"))
            .await?;
        let item = match manager
            .enqueue(
                &thread.id,
                EnqueueRequest {
                    prompt: "with a picture".to_string(),
                    input_summary: None,
                    attachments: vec![png_attachment("shot.png")],
                    rpc_id: None,
                },
            )
            .await?
        {
            EnqueueResponse::Queued { item } => item,
            other => panic!("busy thread parks, got {other:?}"),
        };

        let steered = manager.steer_queued(&thread.id, &item.id).await?;
        assert_eq!(steered.steer_count, 1, "the turn records the steer");
        match rx_steer.recv().await {
            Some(payload) => {
                assert_eq!(payload.text, "with a picture", "{payload:?}");
                assert_eq!(payload.image_paths.len(), 1, "the image rides the steer");
                assert!(
                    payload.image_paths[0]
                        .to_string_lossy()
                        .contains("attachments"),
                    "the engine gets the store path: {payload:?}"
                );
            }
            other => panic!("expected a steer on the engine channel, got {other:?}"),
        }
        // The steered item is recorded with its attachment descriptors, so a
        // client renders the settled message like any attachment-carrying
        // user item.
        let detail = manager.get_thread_detail(&thread.id).await?;
        assert!(detail.queue.is_empty(), "the steered item is gone");
        let steer_item = detail
            .items
            .iter()
            .find(|item| {
                item.metadata
                    .as_ref()
                    .is_some_and(|m| m.get("attachments").is_some())
            })
            .unwrap_or_else(|| panic!("no item carries attachments metadata: {:?}", detail.items));
        assert_eq!(steer_item.turn_id, steered.id);
        Ok(())
    }

    #[tokio::test]
    async fn queue_survives_restart_without_autodraining() -> Result<()> {
        let runtime_dir = test_runtime_dir();
        let manager = test_manager(runtime_dir.clone())?;
        let thread = attachment_thread(&manager).await?;
        let _harness = install_mock_engine(&manager, &thread.id).await;
        manager
            .start_turn(&thread.id, plain_start_turn("interrupted by restart"))
            .await?;
        manager
            .enqueue(&thread.id, plain_enqueue("survives", None))
            .await?;

        drop(manager);
        let reopened = test_manager(runtime_dir)?;
        let detail = reopened.get_thread_detail(&thread.id).await?;
        assert_eq!(detail.queue.len(), 1, "the queue rides the thread record");
        assert_eq!(detail.queue[0].text, "survives");

        // Engine load alone must not start the queued item (resume-idle).
        let _fresh = install_mock_engine(&reopened, &thread.id).await;
        sleep(Duration::from_millis(100)).await;
        let detail = reopened.get_thread_detail(&thread.id).await?;
        assert_eq!(detail.queue.len(), 1, "no drain without activity");
        assert_eq!(
            detail.turns.len(),
            1,
            "no extra turn record appeared out of nowhere"
        );
        Ok(())
    }

    fn plain_start_turn(prompt: &str) -> StartTurnRequest {
        StartTurnRequest {
            prompt: prompt.to_string(),
            input_summary: None,
            model: None,
            mode: None,
            allow_shell: None,
            trust_mode: None,
            auto_approve: None,
            attachments: Vec::new(),
        }
    }

    #[tokio::test]
    async fn an_image_only_prompt_keeps_a_non_empty_text() -> Result<()> {
        let _home = ScratchHome::mount();
        let manager = test_manager(test_runtime_dir())?;
        let thread = attachment_thread(&manager).await?;
        let harness = install_mock_engine(&manager, &thread.id).await;
        let mut rx_op = harness.rx_op;

        manager
            .start_turn(
                &thread.id,
                StartTurnRequest {
                    prompt: "  ".to_string(),
                    input_summary: None,
                    model: None,
                    mode: None,
                    allow_shell: None,
                    trust_mode: None,
                    auto_approve: None,
                    attachments: vec![png_attachment("only.png")],
                },
            )
            .await?;

        match rx_op.recv().await {
            Some(Op::SendMessage {
                content,
                image_paths,
                ..
            }) => {
                assert_eq!(
                    content, "[image]",
                    "an empty text never reaches the provider"
                );
                assert_eq!(image_paths.len(), 1);
            }
            other => panic!("expected SendMessage op, got {other:?}"),
        }
        Ok(())
    }

    #[tokio::test]
    async fn start_turn_refuses_attachment_garbage_loudly() -> Result<()> {
        let manager = test_manager(test_runtime_dir())?;
        let thread = attachment_thread(&manager).await?;
        let _harness = install_mock_engine(&manager, &thread.id).await;

        // A promptless, attachment-less request still refuses.
        let err = manager
            .start_turn(
                &thread.id,
                StartTurnRequest {
                    prompt: "  ".to_string(),
                    input_summary: None,
                    model: None,
                    mode: None,
                    allow_shell: None,
                    trust_mode: None,
                    auto_approve: None,
                    attachments: Vec::new(),
                },
            )
            .await
            .expect_err("an empty prompt with no attachments must refuse");
        assert_eq!(err.to_string(), "prompt is required");

        // Non-base64 data names the attachment.
        let err = manager
            .start_turn(
                &thread.id,
                StartTurnRequest {
                    prompt: "hi".to_string(),
                    input_summary: None,
                    model: None,
                    mode: None,
                    allow_shell: None,
                    trust_mode: None,
                    auto_approve: None,
                    attachments: vec![TurnAttachment {
                        data: "!!!".to_string(),
                        name: Some("broken.png".to_string()),
                        media_type: Some("image/png".to_string()),
                        width: None,
                        height: None,
                    }],
                },
            )
            .await
            .expect_err("non-base64 attachment data must refuse");
        assert!(err.to_string().contains("broken.png"), "{err}");
        assert!(err.to_string().contains("base64"), "{err}");
        Ok(())
    }

    fn record_kind(item: &TurnItemRecord) -> Option<&str> {
        item.metadata
            .as_ref()?
            .pointer("/attachments/0/kind")
            .and_then(Value::as_str)
    }

    /// Round 10 TODO-69b / round 12 TODO-78 — an idle-wake synthesized turn
    /// (the engine says so on its `TurnStarted`) becomes a first-class,
    /// terminal turn record on the thread instead of leaking into the next
    /// client turn's item log.
    #[tokio::test]
    async fn idle_monitor_runs_synthesized_turn_as_thread_record() -> Result<()> {
        let manager = test_manager(test_runtime_dir())?;
        let thread = manager
            .create_thread(CreateThreadRequest {
                worker_model: None,
                model: None,
                workspace: None,
                mode: None,
                allow_shell: None,
                trust_mode: None,
                auto_approve: None,
                archived: false,
                system_prompt: None,
                task_id: None,
            })
            .await?;
        let harness = install_mock_engine(&manager, &thread.id).await;

        // No client turn: the engine synthesizes one (idle wake) and tags
        // its TurnStarted. The reader materializes the record and monitors
        // the turn inline.
        harness
            .tx_event
            .send(EngineEvent::TurnStarted {
                turn_id: "turn_synth".to_string(),
                synthesized: true,
            })
            .await?;
        harness
            .tx_event
            .send(EngineEvent::TurnComplete {
                usage: Usage::default(),
                status: TurnOutcomeStatus::Completed,
                error: None,
                end_reason: None,
                tool_catalog: None,
                base_url: None,
                reported_model: None,
                failed_attempts: Vec::new(),
            })
            .await?;

        wait_for_idle_wake_records(&manager, &thread.id, 1, Duration::from_secs(5)).await?;
        Ok(())
    }

    /// Poll until exactly `expected` terminal idle-wake records exist on
    /// the thread (more than `expected` fails at once: the reader invented
    /// a record it should not have).
    async fn wait_for_idle_wake_records(
        manager: &RuntimeThreadManager,
        thread_id: &str,
        expected: usize,
        timeout: Duration,
    ) -> Result<()> {
        let deadline = Instant::now() + timeout;
        loop {
            let turns = manager.store.list_turns_for_thread(thread_id)?;
            let settled = turns
                .iter()
                .filter(|turn| {
                    turn.input_summary.contains("idle wake")
                        && matches!(turn.status, RuntimeTurnStatus::Completed)
                })
                .count();
            if settled > expected {
                bail!("{settled} idle-wake records, expected {expected}");
            }
            if settled == expected {
                return Ok(());
            }
            if Instant::now() >= deadline {
                bail!("expected {expected} idle-wake record(s), saw {settled}");
            }
            sleep(Duration::from_millis(20)).await;
        }
    }

    /// Round 12 TODO-78 — the reader classifies by the engine's tag, not by
    /// "no claim ⇒ synthesized": a real (`synthesized: false`) turn start
    /// with no claimed runtime turn is an error to log, not an idle wake to
    /// record. The synthesized pair sent afterwards proves the reader kept
    /// running and that exactly one idle-wake record exists.
    #[tokio::test]
    async fn an_unclaimed_real_turn_start_is_not_recorded_as_an_idle_wake() -> Result<()> {
        let manager = test_manager(test_runtime_dir())?;
        let thread = manager
            .create_thread(CreateThreadRequest {
                worker_model: None,
                model: None,
                workspace: None,
                mode: None,
                allow_shell: None,
                trust_mode: None,
                auto_approve: None,
                archived: false,
                system_prompt: None,
                task_id: None,
            })
            .await?;
        let harness = install_mock_engine(&manager, &thread.id).await;
        let complete = || EngineEvent::TurnComplete {
            usage: Usage::default(),
            status: TurnOutcomeStatus::Completed,
            error: None,
            end_reason: None,
            tool_catalog: None,
            base_url: None,
            reported_model: None,
            failed_attempts: Vec::new(),
        };

        harness
            .tx_event
            .send(EngineEvent::TurnStarted {
                turn_id: "turn_unclaimed".to_string(),
                synthesized: false,
            })
            .await?;
        harness.tx_event.send(complete()).await?;
        harness
            .tx_event
            .send(EngineEvent::TurnStarted {
                turn_id: "turn_synth".to_string(),
                synthesized: true,
            })
            .await?;
        harness.tx_event.send(complete()).await?;

        wait_for_idle_wake_records(&manager, &thread.id, 1, Duration::from_secs(5)).await?;
        Ok(())
    }

    /// Round 12 TODO-78 — the engine may synthesize an idle-wake turn in the
    /// window between a client's claim and its op landing; the client's op
    /// then runs second. One event reader attributes each turn by its
    /// `TurnStarted` tag: the synthesized turn gets its own record and the
    /// client's record carries the client's reply. (The retired two-reader
    /// design let the client's monitor swallow the synthesized turn and the
    /// idle monitor record the client's reply as an "idle wake".)
    #[tokio::test]
    async fn a_synthesized_turn_inside_the_claim_window_keeps_both_records_straight() -> Result<()>
    {
        let manager = test_manager(test_runtime_dir())?;
        let thread = manager
            .create_thread(CreateThreadRequest {
                worker_model: None,
                model: None,
                workspace: None,
                mode: None,
                allow_shell: None,
                trust_mode: None,
                auto_approve: None,
                archived: false,
                system_prompt: None,
                task_id: None,
            })
            .await?;
        let harness = install_mock_engine(&manager, &thread.id).await;
        let mut rx_op = harness.rx_op;
        let tx_event = harness.tx_event;
        tokio::spawn(async move {
            if !matches!(rx_op.recv().await, Some(Op::SendMessage { .. })) {
                return;
            }
            let complete = || EngineEvent::TurnComplete {
                usage: Usage::default(),
                status: TurnOutcomeStatus::Completed,
                error: None,
                end_reason: None,
                tool_catalog: None,
                base_url: None,
                reported_model: None,
                failed_attempts: Vec::new(),
            };
            // The synthesized turn the engine squeezed in first…
            let _ = tx_event
                .send(EngineEvent::TurnStarted {
                    turn_id: "engine_synth".to_string(),
                    synthesized: true,
                })
                .await;
            let _ = tx_event.send(complete()).await;
            // …then the client's own turn.
            let _ = tx_event
                .send(EngineEvent::TurnStarted {
                    turn_id: "engine_client".to_string(),
                    synthesized: false,
                })
                .await;
            let _ = tx_event
                .send(EngineEvent::MessageStarted { index: 0 })
                .await;
            let _ = tx_event
                .send(EngineEvent::MessageDelta {
                    index: 0,
                    content: "client reply".to_string(),
                })
                .await;
            let _ = tx_event
                .send(EngineEvent::MessageComplete { index: 0 })
                .await;
            let _ = tx_event.send(complete()).await;
        });

        let turn = manager
            .start_turn(
                &thread.id,
                StartTurnRequest {
                    prompt: "hello".to_string(),
                    input_summary: None,
                    model: None,
                    mode: None,
                    allow_shell: None,
                    trust_mode: None,
                    auto_approve: None,
                    attachments: Vec::new(),
                },
            )
            .await?;
        let client_turn =
            wait_for_terminal_turn(&manager, &turn.id, Duration::from_secs(5)).await?;
        assert!(
            matches!(client_turn.status, RuntimeTurnStatus::Completed),
            "client turn ends completed: {client_turn:?}"
        );
        let replies: Vec<String> = manager
            .store
            .list_items_for_turn(&turn.id)?
            .into_iter()
            .filter(|item| item.kind == TurnItemKind::AgentMessage)
            .map(|item| item.detail.unwrap_or(item.summary))
            .collect();
        assert_eq!(
            replies,
            vec!["client reply".to_string()],
            "the client's reply is attributed to the client's turn"
        );
        wait_for_idle_wake_records(&manager, &thread.id, 1, Duration::from_secs(5)).await?;
        let idle: Vec<TurnRecord> = manager
            .store
            .list_turns_for_thread(&thread.id)?
            .into_iter()
            .filter(|t| t.input_summary.contains("idle wake"))
            .collect();
        let idle_replies = manager
            .store
            .list_items_for_turn(&idle[0].id)?
            .into_iter()
            .filter(|item| item.kind == TurnItemKind::AgentMessage)
            .count();
        assert_eq!(
            idle_replies, 0,
            "the idle-wake record carries no client reply"
        );
        assert!(
            manager
                .active
                .lock()
                .await
                .engines
                .get(thread.id.as_str())
                .is_some_and(|state| state.active_turn.is_none()),
            "no claim is left behind once both turns settled"
        );
        Ok(())
    }

    #[tokio::test]
    async fn compact_thread_preserves_thread_auto_approve_policy() -> Result<()> {
        let manager = test_manager(test_runtime_dir())?;
        let thread = manager
            .create_thread(CreateThreadRequest {
                worker_model: None,
                model: None,
                workspace: None,
                mode: None,
                allow_shell: None,
                trust_mode: None,
                auto_approve: Some(false),
                archived: false,
                system_prompt: None,
                task_id: None,
            })
            .await?;

        let harness = install_mock_engine(&manager, &thread.id).await;
        let mut rx_op = harness.rx_op;

        let turn = manager
            .compact_thread(&thread.id, CompactThreadRequest::default())
            .await?;

        assert!(matches!(rx_op.recv().await, Some(Op::CompactContext)));
        assert_eq!(
            manager.active_turn_flags(&thread.id, &turn.id).await,
            Some((false, false))
        );

        Ok(())
    }

    #[tokio::test]
    async fn compact_thread_with_real_engine_reaches_terminal_status() -> Result<()> {
        let manager = test_manager(test_runtime_dir())?;
        let thread = manager
            .create_thread(CreateThreadRequest {
                worker_model: None,
                model: None,
                workspace: None,
                mode: None,
                allow_shell: None,
                trust_mode: None,
                auto_approve: None,
                archived: false,
                system_prompt: None,
                task_id: None,
            })
            .await?;

        let turn = manager
            .compact_thread(&thread.id, CompactThreadRequest::default())
            .await?;
        let terminal = wait_for_terminal_turn(&manager, &turn.id, Duration::from_secs(2)).await?;

        assert!(matches!(
            terminal.status,
            RuntimeTurnStatus::Completed | RuntimeTurnStatus::Failed
        ));
        assert!(
            terminal.ended_at.is_some(),
            "manual compaction should reach a terminal turn state"
        );
        assert_eq!(manager.active_turn_flags(&thread.id, &turn.id).await, None);

        let expected_status = match terminal.status {
            RuntimeTurnStatus::Completed => "completed",
            RuntimeTurnStatus::Failed => "failed",
            other => panic!("unexpected non-terminal compaction status: {other:?}"),
        };
        let events = manager.events_since(&thread.id, None)?;
        assert!(events.iter().any(|ev| {
            ev.event == "turn.completed"
                && ev
                    .payload
                    .get("turn")
                    .and_then(|turn| turn.get("status"))
                    .and_then(Value::as_str)
                    == Some(expected_status)
        }));
        Ok(())
    }

    #[tokio::test]
    async fn multi_turn_continuity_same_thread() -> Result<()> {
        let manager = test_manager(test_runtime_dir())?;
        let thread = manager
            .create_thread(CreateThreadRequest {
                worker_model: None,
                model: None,
                workspace: None,
                mode: None,
                allow_shell: None,
                trust_mode: None,
                auto_approve: None,
                archived: false,
                system_prompt: None,
                task_id: None,
            })
            .await?;

        let harness = install_mock_engine(&manager, &thread.id).await;
        let mut rx_op = harness.rx_op;
        let tx_event = harness.tx_event;
        tokio::spawn(async move {
            let mut turn_index = 0u8;
            while let Some(op) = rx_op.recv().await {
                if !matches!(op, Op::SendMessage { .. }) {
                    continue;
                }
                turn_index = turn_index.saturating_add(1);
                let _ = tx_event
                    .send(EngineEvent::TurnStarted {
                        turn_id: format!("engine_turn_{turn_index}"),
                        synthesized: false,
                    })
                    .await;
                let _ = tx_event
                    .send(EngineEvent::MessageStarted { index: 0 })
                    .await;
                let _ = tx_event
                    .send(EngineEvent::MessageDelta {
                        index: 0,
                        content: format!("reply {turn_index}"),
                    })
                    .await;
                let _ = tx_event
                    .send(EngineEvent::MessageComplete { index: 0 })
                    .await;
                let _ = tx_event
                    .send(EngineEvent::TurnComplete {
                        usage: Usage {
                            input_tokens: 5,
                            output_tokens: 5,
                            ..Usage::default()
                        },
                        status: TurnOutcomeStatus::Completed,
                        error: None,
                        end_reason: None,
                        tool_catalog: None,
                        base_url: None,
                        reported_model: None,
                        failed_attempts: Vec::new(),
                    })
                    .await;
                if turn_index >= 2 {
                    break;
                }
            }
        });

        let turn_1 = manager
            .start_turn(
                &thread.id,
                StartTurnRequest {
                    prompt: "first".to_string(),
                    input_summary: None,
                    model: None,
                    mode: None,
                    allow_shell: None,
                    trust_mode: None,
                    auto_approve: None,
                    attachments: Vec::new(),
                },
            )
            .await?;
        let turn_1 = wait_for_terminal_turn(&manager, &turn_1.id, Duration::from_secs(2)).await?;
        assert_eq!(turn_1.status, RuntimeTurnStatus::Completed);

        let turn_2 = manager
            .start_turn(
                &thread.id,
                StartTurnRequest {
                    prompt: "second".to_string(),
                    input_summary: None,
                    model: None,
                    mode: None,
                    allow_shell: None,
                    trust_mode: None,
                    auto_approve: None,
                    attachments: Vec::new(),
                },
            )
            .await?;
        let turn_2 = wait_for_terminal_turn(&manager, &turn_2.id, Duration::from_secs(2)).await?;
        assert_eq!(turn_2.status, RuntimeTurnStatus::Completed);

        let detail = manager.get_thread_detail(&thread.id).await?;
        assert_eq!(
            detail.thread.latest_turn_id.as_deref(),
            Some(turn_2.id.as_str())
        );
        assert_eq!(detail.turns.len(), 2);
        assert!(detail.items.iter().any(|item| {
            item.kind == TurnItemKind::UserMessage && item.detail.as_deref() == Some("first")
        }));
        assert!(detail.items.iter().any(|item| {
            item.kind == TurnItemKind::UserMessage && item.detail.as_deref() == Some("second")
        }));

        let events = manager.events_since(&thread.id, None)?;
        let started = events
            .iter()
            .filter(|ev| ev.event == "turn.started")
            .count();
        let completed = events
            .iter()
            .filter(|ev| ev.event == "turn.completed")
            .count();
        assert_eq!(started, 2);
        assert_eq!(completed, 2);
        Ok(())
    }

    /// An in-flight runtime turn is one `codesmith dashboard` row for as
    /// long as it runs — filed under the thread id (the id the saved session
    /// is filed under), titled from the transcript the engine reports — and
    /// it goes with the turn instead of expiring as a stale beat. The
    /// manager must carry the saved-session store: a host without one keeps
    /// no presence in the sessions directory the dashboard reads.
    // CODESMITH_HOME must stay scoped for the whole async run, so the env
    // lock (a std Mutex) is held across its awaits on purpose — the same
    // allowance as agent-runtime's rlm/session.rs tests.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn an_in_flight_turn_holds_a_dashboard_row_under_its_thread_id() -> Result<()> {
        let _lock = codesmith_agent_runtime::test_support::lock_test_env();
        let home = tempfile::TempDir::new()?;
        let _smith_home = codesmith_agent_runtime::test_support::EnvVarGuard::set(
            "CODESMITH_HOME",
            home.path().join(".codesmith"),
        );
        let manager = test_manager(test_runtime_dir())?.with_session_store(Arc::new(
            codesmith_session::store::FileSessionStore::new(home.path().join("sessions"))?,
        ));
        let thread = manager
            .create_thread(CreateThreadRequest {
                worker_model: None,
                model: None,
                workspace: None,
                mode: None,
                allow_shell: None,
                trust_mode: None,
                auto_approve: None,
                archived: false,
                system_prompt: None,
                task_id: None,
            })
            .await?;

        let harness = install_mock_engine(&manager, &thread.id).await;
        let mut rx_op = harness.rx_op;
        let tx_event = harness.tx_event;
        let (release_tx, release_rx) = oneshot::channel::<()>();
        let session_id = thread.id.clone();
        tokio::spawn(async move {
            while let Some(op) = rx_op.recv().await {
                if !matches!(op, Op::SendMessage { .. }) {
                    continue;
                }
                let _ = tx_event
                    .send(EngineEvent::TurnStarted {
                        turn_id: "engine_turn_1".to_string(),
                        synthesized: false,
                    })
                    .await;
                // `SessionChatHistory::push` reports the filed user message.
                let _ = tx_event
                    .send(EngineEvent::SessionUpdated {
                        session_id,
                        messages: Arc::new(vec![Message {
                            role: "user".to_string(),
                            content: vec![ContentBlock::Text {
                                text: "fix the dashboard".to_string(),
                                cache_control: None,
                            }],
                        }]),
                        system_prompt: None,
                        model: String::new(),
                        workspace: std::path::PathBuf::new(),
                    })
                    .await;
                // The turn stays in flight until the test has read its row.
                let _ = release_rx.await;
                let _ = tx_event
                    .send(EngineEvent::TurnComplete {
                        usage: Usage::default(),
                        status: TurnOutcomeStatus::Completed,
                        error: None,
                        end_reason: None,
                        tool_catalog: None,
                        base_url: None,
                        reported_model: None,
                        failed_attempts: Vec::new(),
                    })
                    .await;
                break;
            }
        });

        let turn = manager
            .start_turn(
                &thread.id,
                StartTurnRequest {
                    prompt: "fix the dashboard".to_string(),
                    input_summary: None,
                    model: None,
                    mode: None,
                    allow_shell: None,
                    trust_mode: None,
                    auto_approve: None,
                    attachments: Vec::new(),
                },
            )
            .await?;

        let row = home
            .path()
            .join(".codesmith")
            .join("sessions")
            .join("live")
            .join(format!("{}.json", thread.id));
        let deadline = Instant::now() + Duration::from_secs(5);
        let record = loop {
            let read = std::fs::read(&row).ok().and_then(|bytes| {
                serde_json::from_slice::<crate::dashboard::registry::LiveRecord>(&bytes).ok()
            });
            // Before the engine's `SessionUpdated` the row carries no title.
            if let Some(record) = read.filter(|record| record.title.is_some()) {
                break record;
            }
            assert!(
                Instant::now() < deadline,
                "the turn's dashboard row never appeared"
            );
            sleep(Duration::from_millis(20)).await;
        };
        assert_eq!(record.session_id.as_deref(), Some(thread.id.as_str()));
        assert_eq!(record.workspace, thread.workspace);
        assert_eq!(record.title.as_deref(), Some("fix the dashboard"));
        assert!(record.turn_started_at.is_some(), "the row is working");
        assert!(
            record.context.is_some(),
            "occupancy once there is a transcript"
        );

        let _ = release_tx.send(());
        let turn = wait_for_terminal_turn(&manager, &turn.id, Duration::from_secs(2)).await?;
        assert_eq!(turn.status, RuntimeTurnStatus::Completed);
        let deadline = Instant::now() + Duration::from_secs(5);
        while row.exists() {
            assert!(Instant::now() < deadline, "the row outlived its turn");
            sleep(Duration::from_millis(10)).await;
        }
        Ok(())
    }

    fn create_request(auto_approve: Option<bool>) -> CreateThreadRequest {
        CreateThreadRequest {
            worker_model: None,
            model: None,
            workspace: None,
            mode: None,
            allow_shell: None,
            trust_mode: None,
            auto_approve,
            archived: false,
            system_prompt: None,
            task_id: None,
        }
    }

    fn start_request(prompt: &str) -> StartTurnRequest {
        StartTurnRequest {
            prompt: prompt.to_string(),
            input_summary: None,
            model: None,
            mode: None,
            allow_shell: None,
            trust_mode: None,
            auto_approve: None,
            attachments: Vec::new(),
        }
    }

    fn turn_complete(status: TurnOutcomeStatus) -> EngineEvent {
        EngineEvent::TurnComplete {
            usage: Usage::default(),
            status,
            error: None,
            end_reason: None,
            tool_catalog: None,
            base_url: None,
            reported_model: None,
            failed_attempts: Vec::new(),
        }
    }

    /// A fork starts with an empty queue: prompts parked on the source
    /// belong to the source, and an inherited queue ran them a second time
    /// on the fork.
    #[tokio::test]
    async fn fork_thread_starts_with_an_empty_queue() -> Result<()> {
        let manager = test_manager(test_runtime_dir())?;
        let mut source = sample_thread("thr_fork_src");
        source.queue.push(QueuedItemRecord {
            schema_version: CURRENT_RUNTIME_SCHEMA_VERSION,
            id: "qitem_parked01".to_string(),
            text: "run me on the source only".to_string(),
            appendix: None,
            image_paths: Vec::new(),
            attachments_metadata: None,
            rpc_id: None,
            input_summary: "run me".to_string(),
            created_at: Utc::now(),
        });
        manager.store.save_thread(&source)?;

        let forked = manager.fork_thread(&source.id).await?;

        assert!(forked.queue.is_empty(), "{:?}", forked.queue);
        assert!(manager.get_thread(&forked.id).await?.queue.is_empty());
        assert_eq!(manager.get_thread(&source.id).await?.queue.len(), 1);
        Ok(())
    }

    /// Items are read through the ids the turn keeps. The whole-directory
    /// scan it replaces failed every listing once one unrelated file in
    /// `items/` was unreadable; a record from before `item_ids` still finds
    /// its items on disk.
    #[test]
    fn list_items_for_turn_reads_by_id_and_tolerates_unrelated_files() -> Result<()> {
        let store = RuntimeThreadStore::open(test_runtime_dir())?;
        let mut turn = sample_turn("thr_items", "turn_listed", RuntimeTurnStatus::Completed);
        let item = sample_item(
            "turn_listed",
            "item_listed",
            TurnItemLifecycleStatus::Completed,
        );
        turn.item_ids.push(item.id.clone());
        store.save_turn(&turn)?;
        store.save_item(&item)?;
        store.save_item(&sample_item(
            "turn_legacy",
            "item_legacy",
            TurnItemLifecycleStatus::Completed,
        ))?;
        store.save_turn(&sample_turn(
            "thr_items",
            "turn_legacy",
            RuntimeTurnStatus::Completed,
        ))?;
        let legacy = store.list_items_for_turn("turn_legacy")?;
        assert_eq!(legacy.len(), 1);
        assert_eq!(legacy[0].id, "item_legacy");

        std::fs::write(store.items_dir.join("garbage.json"), "not json")?;

        let listed = store.list_items_for_turn("turn_listed")?;
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, "item_listed");
        Ok(())
    }

    /// Usage follows the model each turn ran on — the request's resolved
    /// model — not the thread's current model.
    #[tokio::test]
    async fn aggregate_usage_prices_each_turn_by_its_own_model() -> Result<()> {
        let manager = test_manager(test_runtime_dir())?;
        let mut thread = sample_thread("thr_usage_model");
        thread.model = "auto".to_string();
        manager.store.save_thread(&thread)?;

        let mut routed = sample_turn(
            "thr_usage_model",
            "turn_routed",
            RuntimeTurnStatus::Completed,
        );
        routed.model = Some("deepseek-chat".to_string());
        routed.usage = Some(Usage {
            input_tokens: 1000,
            output_tokens: 1000,
            ..Usage::default()
        });
        let mut own = sample_turn(
            "thr_usage_model",
            "turn_thread_model",
            RuntimeTurnStatus::Completed,
        );
        own.usage = Some(Usage {
            input_tokens: 10,
            output_tokens: 5,
            ..Usage::default()
        });
        manager.store.save_turn(&routed)?;
        manager.store.save_turn(&own)?;

        let by_model = manager
            .aggregate_usage(None, None, UsageGroupBy::Model)
            .await?;
        let keys: Vec<&str> = by_model.buckets.iter().map(|b| b.key.as_str()).collect();
        assert_eq!(
            keys,
            vec!["auto", "deepseek-chat"],
            "one bucket per turn model"
        );
        assert!(
            by_model.buckets[1].cost_usd > 0.0,
            "the routed turn is priced"
        );
        assert_eq!(by_model.buckets[1].turns, 1);
        assert_eq!(
            by_model.buckets[0].cost_usd, 0.0,
            "`auto` itself has no price"
        );
        Ok(())
    }

    /// Interrupting a turn that waits on an approval ends the turn at once.
    /// The reader is parked on the decision channel, so the cancel reached
    /// only the engine — the thread then looked busy until a client answered,
    /// shutdown, or the 300 s timeout.
    #[tokio::test]
    async fn interrupt_releases_a_turn_parked_on_an_approval() -> Result<()> {
        let manager = test_manager(test_runtime_dir())?;
        let thread = manager.create_thread(create_request(None)).await?;
        let mut harness = install_mock_engine(&manager, &thread.id).await;
        let turn = manager
            .start_turn(&thread.id, start_request("needs a decision"))
            .await?;
        assert!(matches!(
            harness.rx_op.recv().await,
            Some(Op::SendMessage { .. })
        ));

        harness
            .tx_event
            .send(EngineEvent::TurnStarted {
                turn_id: "engine_turn_parked".to_string(),
                synthesized: false,
            })
            .await?;
        harness
            .tx_event
            .send(EngineEvent::ApprovalRequired {
                approval_key: "key_parked".to_string(),
                approval_grouping_key: "key_parked".to_string(),
                id: "tool_parked".to_string(),
                tool_name: "exec_shell".to_string(),
                description: "parked on the client".to_string(),
                input: serde_json::json!({}),
                intent_summary: None,
            })
            .await?;
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && manager.pending_approvals_count() == 0 {
            sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(manager.pending_approvals_count(), 1);

        // The engine's approval wait is cancellation-aware: the turn ends as
        // soon as the cancel lands.
        let cancel_token = harness.cancel_token.clone();
        let tx_event = harness.tx_event.clone();
        tokio::spawn(async move {
            cancel_token.cancelled().await;
            let _ = tx_event
                .send(turn_complete(TurnOutcomeStatus::Interrupted))
                .await;
        });

        manager.interrupt_turn(&thread.id, &turn.id).await?;

        let final_turn = wait_for_terminal_turn(&manager, &turn.id, Duration::from_secs(3)).await?;
        assert_eq!(final_turn.status, RuntimeTurnStatus::Interrupted);
        assert_eq!(
            harness.recv_approval_event().await,
            Some(MockApprovalEvent::Denied {
                id: "tool_parked".to_string()
            })
        );
        assert_eq!(manager.pending_approvals_count(), 0);
        // The record settles just before the claim is released; wait for it.
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline
            && manager
                .active_turn_flags(&thread.id, &turn.id)
                .await
                .is_some()
        {
            sleep(Duration::from_millis(20)).await;
        }

        // And the thread takes a new turn right away.
        let second = manager
            .start_turn(&thread.id, start_request("after the interrupt"))
            .await;
        assert!(
            second.is_ok(),
            "{}",
            second.err().map(|err| err.to_string()).unwrap_or_default()
        );
        Ok(())
    }

    /// A finalization that fails must still release the turn claim: with the
    /// engine turn over nothing else drives the claim, and the thread then
    /// refused every later prompt with "Thread already has an active turn".
    #[tokio::test]
    async fn a_failed_finalization_releases_the_turn_claim() -> Result<()> {
        let manager = test_manager(test_runtime_dir())?;
        let thread = manager.create_thread(create_request(None)).await?;
        let mut harness = install_mock_engine(&manager, &thread.id).await;
        let turn = manager
            .start_turn(&thread.id, start_request("break on finalize"))
            .await?;
        assert!(matches!(
            harness.rx_op.recv().await,
            Some(Op::SendMessage { .. })
        ));
        harness
            .tx_event
            .send(EngineEvent::TurnStarted {
                turn_id: "engine_turn_finalize".to_string(),
                synthesized: false,
            })
            .await?;
        harness
            .tx_event
            .send(EngineEvent::MessageStarted { index: 0 })
            .await?;
        wait_for_thread_event(&manager, &thread.id, Duration::from_secs(2), |event| {
            event.event == "item.started"
                && event.payload["item"]["kind"].as_str() == Some("agent_message")
        })
        .await?;

        // The message item is on disk now; the turn-end flush reads it back.
        let item_id = manager
            .store
            .list_items_for_turn(&turn.id)?
            .into_iter()
            .find(|item| item.kind == TurnItemKind::AgentMessage)
            .context("agent message item")?
            .id;
        std::fs::write(manager.store.item_path(&item_id)?, "not json")?;
        harness
            .tx_event
            .send(turn_complete(TurnOutcomeStatus::Completed))
            .await?;

        // The finalization fails reading the item back; the claim must go.
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline
            && manager
                .active_turn_flags(&thread.id, &turn.id)
                .await
                .is_some()
        {
            sleep(Duration::from_millis(20)).await;
        }
        assert!(
            manager
                .active_turn_flags(&thread.id, &turn.id)
                .await
                .is_none(),
            "the claim outlived its turn"
        );
        assert!(
            !manager
                .events_since(&thread.id, None)?
                .iter()
                .any(|event| event.event == "turn.completed")
        );

        let second = manager
            .start_turn(&thread.id, start_request("after the failed finalization"))
            .await;
        assert!(
            second.is_ok(),
            "{}",
            second.err().map(|err| err.to_string()).unwrap_or_default()
        );
        Ok(())
    }

    /// Two loads of one thread that overlap each build one engine each. The
    /// second used to replace the first silently: the first engine leaked
    /// with its reader, and a turn claimed on it ran with no journal.
    #[tokio::test]
    async fn concurrent_loads_of_one_thread_share_one_engine() -> Result<()> {
        let manager = test_manager(test_runtime_dir())?;
        let thread = manager.create_thread(create_request(None)).await?;

        let (first, second) = tokio::join!(
            manager.ensure_engine_loaded(&thread),
            manager.ensure_engine_loaded(&thread)
        );
        let first = first?;
        let second = second?;
        assert!(
            Arc::ptr_eq(&first.rx_event, &second.rx_event),
            "each caller built its own engine"
        );
        let active = manager.active.lock().await;
        assert_eq!(active.engines.len(), 1);
        Ok(())
    }

    /// `launch_turn` changes `latest_turn_id` on the record as it is on
    /// disk, never on the caller's earlier copy: a `PATCH` that lands while
    /// the launch waits must survive it.
    #[tokio::test]
    async fn launch_turn_updates_the_stored_thread_not_the_callers_copy() -> Result<()> {
        let manager = test_manager(test_runtime_dir())?;
        let thread = manager.create_thread(create_request(None)).await?;
        let thread_id = thread.id.clone();
        let engine = install_mock_engine(&manager, &thread_id).await;

        // The rename lands after the caller took its copy of the record.
        let mut renamed = manager.get_thread(&thread_id).await?;
        renamed.title = Some("renamed meanwhile".to_string());
        manager.store.save_thread(&renamed)?;

        manager
            .launch_turn(
                thread,
                engine.handle.clone(),
                TurnLaunch {
                    content: "hello".to_string(),
                    image_paths: Vec::new(),
                    attachments_metadata: None,
                    rpc_id: None,
                    input_summary: None,
                    model: None,
                    mode: None,
                    allow_shell: None,
                    trust_mode: None,
                    auto_approve: None,
                },
            )
            .await?;

        let stored = manager.get_thread(&thread_id).await?;
        assert_eq!(stored.title.as_deref(), Some("renamed meanwhile"));
        assert!(stored.latest_turn_id.is_some());
        Ok(())
    }

    /// An idle-wake turn takes the thread's flags from the record as it is
    /// now, not from the copy its reader was spawned with: a `PATCH` that
    /// turned `auto_approve` off governs it.
    #[tokio::test]
    async fn idle_wake_turn_honours_a_later_patch_of_auto_approve() -> Result<()> {
        let manager = test_manager(test_runtime_dir())?;
        let thread = manager.create_thread(create_request(Some(true))).await?;
        let mut harness = install_mock_engine(&manager, &thread.id).await;
        manager
            .update_thread(
                &thread.id,
                UpdateThreadRequest {
                    auto_approve: Some(false),
                    ..Default::default()
                },
            )
            .await?;

        harness
            .tx_event
            .send(EngineEvent::TurnStarted {
                turn_id: "turn_synth_flags".to_string(),
                synthesized: true,
            })
            .await?;
        harness
            .tx_event
            .send(EngineEvent::ApprovalRequired {
                approval_key: "key_synth".to_string(),
                approval_grouping_key: "key_synth".to_string(),
                id: "tool_synth".to_string(),
                tool_name: "exec_shell".to_string(),
                description: "needs a decision".to_string(),
                input: serde_json::json!({}),
                intent_summary: None,
            })
            .await?;

        // The load-time flag would have approved the call outright; the
        // patched one leaves the decision to the client.
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && manager.pending_approvals_count() == 0 {
            sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(
            manager.pending_approvals_count(),
            1,
            "the synthesized turn must wait for the client"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(200), harness.recv_approval_event())
                .await
                .is_err(),
            "the call was already decided"
        );

        assert!(manager.deliver_external_approval(
            "tool_synth",
            ExternalApprovalDecision::Deny { remember: false }
        ));
        harness
            .tx_event
            .send(turn_complete(TurnOutcomeStatus::Completed))
            .await?;
        wait_for_idle_wake_records(&manager, &thread.id, 1, Duration::from_secs(5)).await?;
        Ok(())
    }

    #[tokio::test]
    async fn interrupt_turn_marks_interrupted_after_cleanup() -> Result<()> {
        let manager = test_manager(test_runtime_dir())?;
        let thread = manager
            .create_thread(CreateThreadRequest {
                worker_model: None,
                model: None,
                workspace: None,
                mode: None,
                allow_shell: None,
                trust_mode: None,
                auto_approve: None,
                archived: false,
                system_prompt: None,
                task_id: None,
            })
            .await?;

        let harness = install_mock_engine(&manager, &thread.id).await;
        let mut rx_op = harness.rx_op;
        let tx_event = harness.tx_event;
        let cancel_token = harness.cancel_token;
        let cleanup_delay = Duration::from_millis(140);
        tokio::spawn(async move {
            if matches!(rx_op.recv().await, Some(Op::SendMessage { .. })) {
                let _ = tx_event
                    .send(EngineEvent::TurnStarted {
                        turn_id: "engine_turn_interrupt".to_string(),
                        synthesized: false,
                    })
                    .await;
                let _ = tx_event
                    .send(EngineEvent::MessageStarted { index: 0 })
                    .await;
                let _ = tx_event
                    .send(EngineEvent::MessageDelta {
                        index: 0,
                        content: "partial".to_string(),
                    })
                    .await;
                cancel_token.cancelled().await;
                sleep(cleanup_delay).await;
            }
        });

        let turn = manager
            .start_turn(
                &thread.id,
                StartTurnRequest {
                    prompt: "interrupt me".to_string(),
                    input_summary: None,
                    model: None,
                    mode: None,
                    allow_shell: None,
                    trust_mode: None,
                    auto_approve: None,
                    attachments: Vec::new(),
                },
            )
            .await?;

        sleep(Duration::from_millis(20)).await;
        let interrupted_at = Instant::now();
        let interrupt_result = manager.interrupt_turn(&thread.id, &turn.id).await?;
        assert_eq!(interrupt_result.status, RuntimeTurnStatus::InProgress);

        let final_turn = wait_for_terminal_turn(&manager, &turn.id, Duration::from_secs(3)).await?;
        assert_eq!(final_turn.status, RuntimeTurnStatus::Interrupted);
        assert!(
            interrupted_at.elapsed() >= cleanup_delay,
            "turn transitioned before cleanup finished"
        );

        let events = manager.events_since(&thread.id, None)?;
        let interrupt_seq = events
            .iter()
            .find(|ev| ev.event == "turn.interrupt_requested")
            .map(|ev| ev.seq)
            .context("missing turn.interrupt_requested event")?;
        let completed = events
            .iter()
            .find(|ev| ev.event == "turn.completed")
            .context("missing turn.completed event")?;
        assert!(completed.seq > interrupt_seq);
        assert_eq!(
            completed
                .payload
                .get("turn")
                .and_then(|turn| turn.get("status"))
                .and_then(Value::as_str),
            Some("interrupted")
        );
        Ok(())
    }

    #[tokio::test]
    async fn approval_required_with_stale_active_turn_is_denied() -> Result<()> {
        let manager = test_manager(test_runtime_dir())?;
        let thread = manager
            .create_thread(CreateThreadRequest {
                worker_model: None,
                model: None,
                workspace: None,
                mode: None,
                allow_shell: None,
                trust_mode: None,
                auto_approve: Some(true),
                archived: false,
                system_prompt: None,
                task_id: None,
            })
            .await?;

        let mut harness = install_mock_engine(&manager, &thread.id).await;
        let turn = manager
            .start_turn(
                &thread.id,
                StartTurnRequest {
                    prompt: "needs approval".to_string(),
                    input_summary: None,
                    model: None,
                    mode: None,
                    allow_shell: None,
                    trust_mode: None,
                    auto_approve: Some(true),
                    attachments: Vec::new(),
                },
            )
            .await?;

        assert!(matches!(
            harness.rx_op.recv().await,
            Some(Op::SendMessage { .. })
        ));
        // The engine runs the claimed turn; once the reader is monitoring it
        // (its lifecycle event is out), pull the claim from under it.
        harness
            .tx_event
            .send(EngineEvent::TurnStarted {
                turn_id: "engine_stale".to_string(),
                synthesized: false,
            })
            .await?;
        wait_for_thread_event(&manager, &thread.id, Duration::from_secs(2), |ev| {
            ev.event == "turn.lifecycle" && ev.turn_id.as_deref() == Some(turn.id.as_str())
        })
        .await?;
        {
            let mut active = manager.active.lock().await;
            let state = active
                .engines
                .get_mut(&thread.id)
                .context("missing active thread state")?;
            state.active_turn = None;
        }

        harness
            .tx_event
            .send(EngineEvent::ApprovalRequired {
                approval_key: "test_key".to_string(),
                approval_grouping_key: "test_key".to_string(),
                id: "tool_stale".to_string(),
                tool_name: "exec_command".to_string(),
                description: "stale approval".to_string(),
                input: serde_json::json!({}),
                intent_summary: None,
            })
            .await?;

        assert_eq!(
            harness.recv_approval_event().await,
            Some(MockApprovalEvent::Denied {
                id: "tool_stale".to_string(),
            })
        );

        harness
            .tx_event
            .send(EngineEvent::TurnComplete {
                usage: Usage {
                    input_tokens: 0,
                    output_tokens: 0,
                    ..Usage::default()
                },
                status: TurnOutcomeStatus::Completed,
                error: None,
                end_reason: None,
                tool_catalog: None,
                base_url: None,
                reported_model: None,
                failed_attempts: Vec::new(),
            })
            .await?;

        let terminal = wait_for_terminal_turn(&manager, &turn.id, Duration::from_secs(2)).await?;
        assert_eq!(terminal.status, RuntimeTurnStatus::Completed);
        Ok(())
    }

    #[tokio::test]
    async fn approval_required_under_auto_approve_runs_without_a_prompt() -> Result<()> {
        // The reader decides yolo approvals without the user, so the client
        // must never be shown a request: neither `approval.required` nor a
        // settling `approval.decided` may reach the stream. Pushing the
        // card first (and settling it) made the desktop flash a prompt for
        // every gated call a yolo turn runs — workspace calls included.
        let manager = test_manager(test_runtime_dir())?;
        let thread = manager
            .create_thread(CreateThreadRequest {
                worker_model: None,
                model: None,
                workspace: None,
                mode: None,
                allow_shell: None,
                trust_mode: None,
                auto_approve: Some(true),
                archived: false,
                system_prompt: None,
                task_id: None,
            })
            .await?;

        let mut harness = install_mock_engine(&manager, &thread.id).await;
        let turn = manager
            .start_turn(
                &thread.id,
                StartTurnRequest {
                    prompt: "yolo write".to_string(),
                    input_summary: None,
                    model: None,
                    mode: None,
                    allow_shell: None,
                    trust_mode: None,
                    auto_approve: Some(true),
                    attachments: Vec::new(),
                },
            )
            .await?;
        assert!(matches!(
            harness.rx_op.recv().await,
            Some(Op::SendMessage { .. })
        ));

        harness
            .tx_event
            .send(EngineEvent::ApprovalRequired {
                approval_key: "key_auto".to_string(),
                approval_grouping_key: "key_auto".to_string(),
                id: "tool_auto".to_string(),
                tool_name: "write_file".to_string(),
                description: "auto-approved write".to_string(),
                input: serde_json::json!({}),
                intent_summary: None,
            })
            .await?;

        assert_eq!(
            harness.recv_approval_event().await,
            Some(MockApprovalEvent::Approved {
                id: "tool_auto".to_string(),
            })
        );

        let events = manager.events_since(&thread.id, None)?;
        assert!(
            !events.iter().any(
                |event| event.event == "approval.required" || event.event == "approval.decided"
            ),
            "a yolo decision is made without the user: no approval card may be raised"
        );

        harness
            .tx_event
            .send(EngineEvent::TurnComplete {
                usage: Usage {
                    input_tokens: 0,
                    output_tokens: 0,
                    ..Usage::default()
                },
                status: TurnOutcomeStatus::Completed,
                error: None,
                end_reason: None,
                tool_catalog: None,
                base_url: None,
                reported_model: None,
                failed_attempts: Vec::new(),
            })
            .await?;
        let terminal = wait_for_terminal_turn(&manager, &turn.id, Duration::from_secs(2)).await?;
        assert_eq!(terminal.status, RuntimeTurnStatus::Completed);
        Ok(())
    }

    #[tokio::test]
    async fn loosening_posture_patch_governs_the_running_turn() -> Result<()> {
        // A switch to yolo mid-turn must stop the prompts for the turn that
        // is running: the reader decides from the in-memory turn flags, so
        // the PATCH flips them (tightening still waits for the next turn).
        let manager = test_manager(test_runtime_dir())?;
        let thread = manager
            .create_thread(CreateThreadRequest {
                worker_model: None,
                model: None,
                workspace: None,
                mode: None,
                allow_shell: None,
                trust_mode: None,
                auto_approve: None,
                archived: false,
                system_prompt: None,
                task_id: None,
            })
            .await?;

        let mut harness = install_mock_engine(&manager, &thread.id).await;
        let turn = manager
            .start_turn(
                &thread.id,
                StartTurnRequest {
                    prompt: "agent turn".to_string(),
                    input_summary: None,
                    model: None,
                    mode: None,
                    allow_shell: None,
                    trust_mode: None,
                    auto_approve: None,
                    attachments: Vec::new(),
                },
            )
            .await?;
        assert!(matches!(
            harness.rx_op.recv().await,
            Some(Op::SendMessage { .. })
        ));

        manager
            .update_thread(
                &thread.id,
                UpdateThreadRequest {
                    mode: Some("yolo".to_string()),
                    auto_approve: Some(true),
                    ..Default::default()
                },
            )
            .await?;

        {
            let active = manager.active.lock().await;
            let state = active
                .engines
                .get(&thread.id)
                .context("missing active thread state")?;
            let running = state.active_turn.as_ref().context("missing active turn")?;
            assert_eq!(running.turn_id, turn.id);
            assert!(
                running.auto_approve,
                "the loosening PATCH must flip the running turn's flag"
            );
        }

        // The next gated call of the same turn is auto-approved, not parked
        // on the external decision.
        harness
            .tx_event
            .send(EngineEvent::ApprovalRequired {
                approval_key: "key_patched".to_string(),
                approval_grouping_key: "key_patched".to_string(),
                id: "tool_after_patch".to_string(),
                tool_name: "write_file".to_string(),
                description: "write after the switch".to_string(),
                input: serde_json::json!({}),
                intent_summary: None,
            })
            .await?;
        assert_eq!(
            harness.recv_approval_event().await,
            Some(MockApprovalEvent::Approved {
                id: "tool_after_patch".to_string(),
            })
        );
        assert_eq!(manager.pending_approvals_count(), 0);

        harness
            .tx_event
            .send(EngineEvent::TurnComplete {
                usage: Usage {
                    input_tokens: 0,
                    output_tokens: 0,
                    ..Usage::default()
                },
                status: TurnOutcomeStatus::Completed,
                error: None,
                end_reason: None,
                tool_catalog: None,
                base_url: None,
                reported_model: None,
                failed_attempts: Vec::new(),
            })
            .await?;
        let terminal = wait_for_terminal_turn(&manager, &turn.id, Duration::from_secs(2)).await?;
        assert_eq!(terminal.status, RuntimeTurnStatus::Completed);
        Ok(())
    }

    #[tokio::test]
    async fn approval_required_awaits_external_decision_allow() -> Result<()> {
        let manager = test_manager(test_runtime_dir())?;
        let thread = manager
            .create_thread(CreateThreadRequest {
                worker_model: None,
                model: None,
                workspace: None,
                mode: None,
                allow_shell: None,
                trust_mode: None,
                auto_approve: None,
                archived: false,
                system_prompt: None,
                task_id: None,
            })
            .await?;

        let mut harness = install_mock_engine(&manager, &thread.id).await;
        let _turn = manager
            .start_turn(
                &thread.id,
                StartTurnRequest {
                    prompt: "needs approval".to_string(),
                    input_summary: None,
                    model: None,
                    mode: None,
                    allow_shell: None,
                    trust_mode: None,
                    auto_approve: None,
                    attachments: Vec::new(),
                },
            )
            .await?;
        assert!(matches!(
            harness.rx_op.recv().await,
            Some(Op::SendMessage { .. })
        ));

        harness
            .tx_event
            .send(EngineEvent::ApprovalRequired {
                approval_key: "key1".to_string(),
                approval_grouping_key: "key1".to_string(),
                id: "tool_external_allow".to_string(),
                tool_name: "exec_command".to_string(),
                description: "external allow".to_string(),
                input: serde_json::json!({}),
                intent_summary: Some("I will update the config file.".to_string()),
            })
            .await?;

        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && manager.pending_approvals_count() == 0 {
            sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(manager.pending_approvals_count(), 1);

        let events = manager.events_since(&thread.id, None)?;
        let approval_event = events
            .iter()
            .rev()
            .find(|event| event.event == "approval.required")
            .context("missing approval.required event")?;
        assert_eq!(
            approval_event
                .payload
                .get("intent_summary")
                .and_then(Value::as_str),
            Some("I will update the config file.")
        );

        assert!(manager.deliver_external_approval(
            "tool_external_allow",
            ExternalApprovalDecision::Allow { remember: false },
        ));
        assert_eq!(
            harness.recv_approval_event().await,
            Some(MockApprovalEvent::Approved {
                id: "tool_external_allow".to_string(),
            })
        );
        assert_eq!(manager.pending_approvals_count(), 0);

        harness
            .tx_event
            .send(EngineEvent::TurnComplete {
                usage: Usage::default(),
                status: TurnOutcomeStatus::Completed,
                error: None,
                end_reason: None,
                tool_catalog: None,
                base_url: None,
                reported_model: None,
                failed_attempts: Vec::new(),
            })
            .await?;
        Ok(())
    }

    /// Poll until the thread has `count` approvals parked on the client.
    async fn wait_pending_approvals(manager: &RuntimeThreadManager, count: usize) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && manager.pending_approvals_count() != count {
            sleep(Duration::from_millis(20)).await;
        }
        anyhow::ensure!(
            manager.pending_approvals_count() == count,
            "expected {count} pending approvals"
        );
        Ok(())
    }

    /// One gated `tool_name` call keyed `grouping_key`, as the engine raises
    /// it: the English tool description is the only copy the event carries.
    fn gated_call(id: &str, tool_name: &str, grouping_key: &str) -> EngineEvent {
        EngineEvent::ApprovalRequired {
            approval_key: format!("exact:{id}"),
            approval_grouping_key: grouping_key.to_string(),
            id: id.to_string(),
            tool_name: tool_name.to_string(),
            description: "the tool's English, model-facing description".to_string(),
            input: serde_json::json!({}),
            intent_summary: None,
        }
    }

    async fn start_test_turn(
        manager: &RuntimeThreadManager,
        thread_id: &str,
        prompt: &str,
    ) -> Result<TurnRecord> {
        manager
            .start_turn(
                thread_id,
                StartTurnRequest {
                    prompt: prompt.to_string(),
                    input_summary: None,
                    model: None,
                    mode: None,
                    allow_shell: None,
                    trust_mode: None,
                    auto_approve: None,
                    attachments: Vec::new(),
                },
            )
            .await
    }

    async fn complete_turn(harness: &mut crate::core::engine::MockEngineHandle) -> Result<()> {
        harness
            .tx_event
            .send(EngineEvent::TurnComplete {
                usage: Usage::default(),
                status: TurnOutcomeStatus::Completed,
                error: None,
                end_reason: None,
                tool_catalog: None,
                base_url: None,
                reported_model: None,
                failed_attempts: Vec::new(),
            })
            .await?;
        Ok(())
    }

    /// An output-limit cut reaches the record: the executor's `MaxTokens`
    /// stop lands on the turn as `end_reason: max_tokens` — persisted on the
    /// record and carried on `turn.completed` — so the desktop shows the cut
    /// as its `max-tokens` notice; an ordinary completion stores none.
    #[tokio::test]
    async fn an_output_limit_cut_is_recorded_as_the_turn_end_reason() -> Result<()> {
        let manager = test_manager(test_runtime_dir())?;
        let thread = manager
            .create_thread(CreateThreadRequest {
                worker_model: None,
                model: None,
                workspace: None,
                mode: None,
                allow_shell: None,
                trust_mode: None,
                auto_approve: None,
                archived: false,
                system_prompt: None,
                task_id: None,
            })
            .await?;
        let mut harness = install_mock_engine(&manager, &thread.id).await;
        let cut = start_test_turn(&manager, &thread.id, "cut off").await?;
        assert!(matches!(
            harness.rx_op.recv().await,
            Some(Op::SendMessage { .. })
        ));
        harness
            .tx_event
            .send(EngineEvent::TurnComplete {
                usage: Usage::default(),
                status: TurnOutcomeStatus::Completed,
                error: None,
                end_reason: Some(codesmith_agent::extension::TurnEndReason::MaxTokens),
                tool_catalog: None,
                base_url: None,
                reported_model: None,
                failed_attempts: Vec::new(),
            })
            .await?;
        let terminal = wait_for_terminal_turn(&manager, &cut.id, Duration::from_secs(2)).await?;
        assert_eq!(terminal.status, RuntimeTurnStatus::Completed);
        assert_eq!(terminal.end_reason, Some(TurnEndReason::MaxTokens));
        let events = manager.events_since(&thread.id, None)?;
        let completed = events
            .iter()
            .find(|event| event.event == "turn.completed")
            .expect("turn.completed");
        assert_eq!(
            completed.payload["turn"]["end_reason"],
            serde_json::json!("max_tokens"),
            "the completion event carries the cut for live clients"
        );

        // An ordinary completion right after stores none.
        let plain = start_test_turn(&manager, &thread.id, "clean").await?;
        assert!(matches!(
            harness.rx_op.recv().await,
            Some(Op::SendMessage { .. })
        ));
        complete_turn(&mut harness).await?;
        let terminal = wait_for_terminal_turn(&manager, &plain.id, Duration::from_secs(2)).await?;
        assert_eq!(terminal.end_reason, None);
        Ok(())
    }

    /// The approval request is the one piece of host-composed prose the user
    /// reads; it follows the language of the thread's first message, not the
    /// tool's English description.
    #[tokio::test]
    async fn first_turn_fixes_the_thread_language_and_approval_requests_follow_it() -> Result<()> {
        let manager = test_manager(test_runtime_dir())?;
        let thread = manager
            .create_thread(CreateThreadRequest {
                worker_model: None,
                model: None,
                workspace: None,
                mode: None,
                allow_shell: None,
                trust_mode: None,
                auto_approve: None,
                archived: false,
                system_prompt: None,
                task_id: None,
            })
            .await?;
        let mut harness = install_mock_engine(&manager, &thread.id).await;
        let turn = start_test_turn(&manager, &thread.id, "帮我跑一下 cargo test").await?;
        assert!(matches!(
            harness.rx_op.recv().await,
            Some(Op::SendMessage { .. })
        ));
        assert_eq!(
            manager.get_thread(&thread.id).await?.language.as_deref(),
            Some("zh")
        );

        harness
            .tx_event
            .send(gated_call("tool_zh", "rlm_eval", "tool:rlm_eval"))
            .await?;
        wait_pending_approvals(&manager, 1).await?;
        let events = manager.events_since(&thread.id, None)?;
        let request = events
            .iter()
            .rev()
            .find(|event| event.event == "approval.required")
            .context("missing approval.required")?;
        assert_eq!(
            request.payload["description"],
            serde_json::json!(crate::approval_copy::tool_request("zh", "rlm_eval"))
        );
        assert_eq!(request.payload["tool_name"], "rlm_eval");
        assert!(manager.deliver_external_approval(
            "tool_zh",
            ExternalApprovalDecision::Allow { remember: false },
        ));
        assert_eq!(
            harness.recv_approval_event().await,
            Some(MockApprovalEvent::Approved {
                id: "tool_zh".to_string()
            })
        );

        harness
            .tx_event
            .send(EngineEvent::PathAccessRequired {
                id: "tool_path".to_string(),
                tool_name: "read_file".to_string(),
                path: PathBuf::from("/etc/hosts"),
            })
            .await?;
        wait_pending_approvals(&manager, 1).await?;
        let events = manager.events_since(&thread.id, None)?;
        let request = events
            .iter()
            .rev()
            .find(|event| event.event == "approval.required")
            .context("missing path approval.required")?;
        assert_eq!(
            request.payload["description"],
            serde_json::json!(crate::approval_copy::path_request(
                "zh",
                "read_file",
                "/etc/hosts"
            ))
        );
        assert_eq!(request.payload["path"], "/etc/hosts");
        assert!(manager.deliver_external_approval(
            "tool_path",
            ExternalApprovalDecision::Allow { remember: false },
        ));
        assert_eq!(
            harness.recv_approval_event().await,
            Some(MockApprovalEvent::Approved {
                id: "tool_path".to_string()
            })
        );

        complete_turn(&mut harness).await?;
        wait_for_terminal_turn(&manager, &turn.id, Duration::from_secs(2)).await?;
        // The first message decides: a later English turn keeps the language.
        let turn = start_test_turn(&manager, &thread.id, "now run clippy").await?;
        assert!(matches!(
            harness.rx_op.recv().await,
            Some(Op::SendMessage { .. })
        ));
        assert_eq!(
            manager.get_thread(&thread.id).await?.language.as_deref(),
            Some("zh")
        );
        complete_turn(&mut harness).await?;
        wait_for_terminal_turn(&manager, &turn.id, Duration::from_secs(2)).await?;
        Ok(())
    }

    /// "Always allow" is the REPL's `[a]`: the call's family stops asking for
    /// the rest of the process, other families still do, and the plan gate
    /// never remembers.
    #[tokio::test]
    async fn always_allow_grants_the_call_family_for_the_process() -> Result<()> {
        let manager = test_manager(test_runtime_dir())?;
        let thread = manager
            .create_thread(CreateThreadRequest {
                worker_model: None,
                model: None,
                workspace: None,
                mode: None,
                allow_shell: None,
                trust_mode: None,
                auto_approve: None,
                archived: false,
                system_prompt: None,
                task_id: None,
            })
            .await?;
        let mut harness = install_mock_engine(&manager, &thread.id).await;
        let turn = start_test_turn(&manager, &thread.id, "build it").await?;
        assert!(matches!(
            harness.rx_op.recv().await,
            Some(Op::SendMessage { .. })
        ));

        harness
            .tx_event
            .send(gated_call("tool_build", "exec_shell", "shell:cargo build"))
            .await?;
        wait_pending_approvals(&manager, 1).await?;
        assert!(manager.deliver_external_approval(
            "tool_build",
            ExternalApprovalDecision::Allow { remember: true },
        ));
        assert_eq!(
            harness.recv_approval_event().await,
            Some(MockApprovalEvent::Approved {
                id: "tool_build".to_string()
            })
        );

        // A later call of the same family runs with no card: nothing parks.
        harness
            .tx_event
            .send(gated_call(
                "tool_build_release",
                "exec_shell",
                "shell:cargo build",
            ))
            .await?;
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), harness.recv_approval_event()).await?,
            Some(MockApprovalEvent::Approved {
                id: "tool_build_release".to_string()
            })
        );
        assert_eq!(manager.pending_approvals_count(), 0);

        // Another family, and every revision of the plan, still ask — even
        // when answered "always".
        for (id, tool, key) in [
            ("tool_push", "exec_shell", "shell:git push"),
            ("tool_plan_1", "exit_plan_mode", "tool:exit_plan_mode"),
            ("tool_plan_2", "exit_plan_mode", "tool:exit_plan_mode"),
        ] {
            harness.tx_event.send(gated_call(id, tool, key)).await?;
            wait_pending_approvals(&manager, 1).await?;
            assert!(
                manager.deliver_external_approval(
                    id,
                    ExternalApprovalDecision::Allow { remember: true },
                )
            );
            assert_eq!(
                harness.recv_approval_event().await,
                Some(MockApprovalEvent::Approved { id: id.to_string() })
            );
        }
        let events = manager.events_since(&thread.id, None)?;
        let raised: Vec<&str> = events
            .iter()
            .filter(|event| event.event == "approval.required")
            .filter_map(|event| event.payload["id"].as_str())
            .collect();
        assert_eq!(
            raised,
            ["tool_build", "tool_push", "tool_plan_1", "tool_plan_2"]
        );

        complete_turn(&mut harness).await?;
        wait_for_terminal_turn(&manager, &turn.id, Duration::from_secs(2)).await?;
        Ok(())
    }

    #[tokio::test]
    async fn approval_required_external_deny_is_denied() -> Result<()> {
        let manager = test_manager(test_runtime_dir())?;
        let thread = manager
            .create_thread(CreateThreadRequest {
                worker_model: None,
                model: None,
                workspace: None,
                mode: None,
                allow_shell: None,
                trust_mode: None,
                auto_approve: None,
                archived: false,
                system_prompt: None,
                task_id: None,
            })
            .await?;

        let mut harness = install_mock_engine(&manager, &thread.id).await;
        let _turn = manager
            .start_turn(
                &thread.id,
                StartTurnRequest {
                    prompt: "needs approval".to_string(),
                    input_summary: None,
                    model: None,
                    mode: None,
                    allow_shell: None,
                    trust_mode: None,
                    auto_approve: None,
                    attachments: Vec::new(),
                },
            )
            .await?;
        assert!(matches!(
            harness.rx_op.recv().await,
            Some(Op::SendMessage { .. })
        ));

        harness
            .tx_event
            .send(EngineEvent::ApprovalRequired {
                approval_key: "key2".to_string(),
                approval_grouping_key: "key2".to_string(),
                id: "tool_external_deny".to_string(),
                tool_name: "exec_command".to_string(),
                description: "external deny".to_string(),
                input: serde_json::json!({}),
                intent_summary: None,
            })
            .await?;

        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && manager.pending_approvals_count() == 0 {
            sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(manager.pending_approvals_count(), 1);

        assert!(manager.deliver_external_approval(
            "tool_external_deny",
            ExternalApprovalDecision::Deny { remember: false },
        ));
        assert_eq!(
            harness.recv_approval_event().await,
            Some(MockApprovalEvent::Denied {
                id: "tool_external_deny".to_string(),
            })
        );

        harness
            .tx_event
            .send(EngineEvent::TurnComplete {
                usage: Usage::default(),
                status: TurnOutcomeStatus::Completed,
                error: None,
                end_reason: None,
                tool_catalog: None,
                base_url: None,
                reported_model: None,
                failed_attempts: Vec::new(),
            })
            .await?;
        Ok(())
    }

    /// A file tool outside the workspace in the read-only preset asks the
    /// client through the approval channel instead of being denied on arrival:
    /// allow grants the path, a later deny still refuses it.
    #[tokio::test]
    async fn path_access_required_awaits_external_decision() -> Result<()> {
        let manager = test_manager(test_runtime_dir())?;
        let thread = manager
            .create_thread(CreateThreadRequest {
                mode: Some("plan".to_string()),
                ..create_request(None)
            })
            .await?;
        let mut harness = install_mock_engine(&manager, &thread.id).await;
        let _turn = manager
            .start_turn(
                &thread.id,
                start_request("read a file outside the workspace"),
            )
            .await?;
        assert!(matches!(
            harness.rx_op.recv().await,
            Some(Op::SendMessage { .. })
        ));

        let outside = std::env::temp_dir().join("datapoly_export_improve.md");
        harness
            .tx_event
            .send(EngineEvent::PathAccessRequired {
                id: "tool_path_allow".to_string(),
                tool_name: "read_file".to_string(),
                path: outside.clone(),
            })
            .await?;

        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && manager.pending_approvals_count() == 0 {
            sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(manager.pending_approvals_count(), 1);
        assert!(
            tokio::time::timeout(Duration::from_millis(100), harness.recv_approval_event())
                .await
                .is_err(),
            "the path request must wait for the client, not decide on arrival"
        );

        let events = manager.events_since(&thread.id, None)?;
        let request = events
            .iter()
            .rev()
            .find(|event| event.event == "approval.required")
            .context("missing approval.required event for the out-of-workspace path")?;
        assert_eq!(
            request.payload.get("tool_name").and_then(Value::as_str),
            Some("read_file")
        );
        assert_eq!(
            request.payload.get("path").and_then(Value::as_str),
            Some(outside.display().to_string().as_str())
        );
        assert!(
            request
                .payload
                .get("description")
                .and_then(Value::as_str)
                .is_some_and(|text| text.contains(&outside.display().to_string()))
        );

        assert!(manager.deliver_external_approval(
            "tool_path_allow",
            ExternalApprovalDecision::Allow { remember: false },
        ));
        assert_eq!(
            harness.recv_approval_event().await,
            Some(MockApprovalEvent::Approved {
                id: "tool_path_allow".to_string(),
            })
        );
        assert_eq!(manager.pending_approvals_count(), 0);

        harness
            .tx_event
            .send(EngineEvent::PathAccessRequired {
                id: "tool_path_deny".to_string(),
                tool_name: "read_file".to_string(),
                path: outside.clone(),
            })
            .await?;
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && manager.pending_approvals_count() == 0 {
            sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(manager.pending_approvals_count(), 1);
        assert!(manager.deliver_external_approval(
            "tool_path_deny",
            ExternalApprovalDecision::Deny { remember: false },
        ));
        assert_eq!(
            harness.recv_approval_event().await,
            Some(MockApprovalEvent::Denied {
                id: "tool_path_deny".to_string(),
            })
        );

        harness
            .tx_event
            .send(turn_complete(TurnOutcomeStatus::Completed))
            .await?;
        Ok(())
    }

    /// `remember: true` on a path-access answer persists the path in the
    /// workspace trust list (`/trust add`'s store) without flipping the whole
    /// thread to auto-approve.
    #[tokio::test]
    async fn path_access_remember_persists_workspace_trust() -> Result<()> {
        let _home = ScratchHome::mount();
        let manager = test_manager(test_runtime_dir())?;
        let workspace =
            std::env::temp_dir().join(format!("codesmith-path-workspace-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&workspace)?;
        let thread = manager
            .create_thread(CreateThreadRequest {
                workspace: Some(workspace.clone()),
                mode: Some("plan".to_string()),
                ..create_request(None)
            })
            .await?;
        let mut harness = install_mock_engine(&manager, &thread.id).await;
        let _turn = manager
            .start_turn(&thread.id, start_request("read outside the workspace"))
            .await?;
        assert!(matches!(
            harness.rx_op.recv().await,
            Some(Op::SendMessage { .. })
        ));

        let outside = std::env::temp_dir().join(format!("codesmith-outside-{}.md", Uuid::new_v4()));
        std::fs::write(&outside, "notes")?;
        harness
            .tx_event
            .send(EngineEvent::PathAccessRequired {
                id: "tool_path_remember".to_string(),
                tool_name: "read_file".to_string(),
                path: outside.clone(),
            })
            .await?;
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && manager.pending_approvals_count() == 0 {
            sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(manager.pending_approvals_count(), 1);
        assert!(manager.deliver_external_approval(
            "tool_path_remember",
            ExternalApprovalDecision::Allow { remember: true },
        ));
        assert_eq!(
            harness.recv_approval_event().await,
            Some(MockApprovalEvent::Approved {
                id: "tool_path_remember".to_string(),
            })
        );
        assert!(
            crate::workspace_trust::WorkspaceTrust::load_for(&workspace).permits(&outside),
            "remember must persist the path in the workspace trust list"
        );
        assert!(
            !manager.store.load_thread(&thread.id)?.auto_approve,
            "a remembered path must not flip the whole thread to auto-approve"
        );

        harness
            .tx_event
            .send(turn_complete(TurnOutcomeStatus::Completed))
            .await?;
        Ok(())
    }

    /// With the thread's `auto_approve` on (threads that are not
    /// `trust_mode`), a path request is granted without parking, and its
    /// decision is journaled so clients retire any approval card.
    #[tokio::test]
    async fn path_access_auto_approve_grants_without_waiting() -> Result<()> {
        let manager = test_manager(test_runtime_dir())?;
        let thread = manager.create_thread(create_request(Some(true))).await?;
        let mut harness = install_mock_engine(&manager, &thread.id).await;
        let _turn = manager
            .start_turn(&thread.id, start_request("read outside the workspace"))
            .await?;
        assert!(matches!(
            harness.rx_op.recv().await,
            Some(Op::SendMessage { .. })
        ));

        harness
            .tx_event
            .send(EngineEvent::PathAccessRequired {
                id: "tool_path_auto".to_string(),
                tool_name: "read_file".to_string(),
                path: std::env::temp_dir().join("auto-allowed.md"),
            })
            .await?;
        assert_eq!(
            harness.recv_approval_event().await,
            Some(MockApprovalEvent::Approved {
                id: "tool_path_auto".to_string(),
            })
        );
        assert_eq!(manager.pending_approvals_count(), 0);

        let events = manager.events_since(&thread.id, None)?;
        assert!(
            !events.iter().any(
                |event| event.event == "approval.required" || event.event == "approval.decided"
            ),
            "a yolo path grant is made without the user: no approval card may be raised"
        );

        harness
            .tx_event
            .send(turn_complete(TurnOutcomeStatus::Completed))
            .await?;
        Ok(())
    }

    #[tokio::test]
    async fn thinking_delta_emits_agent_reasoning_item() -> Result<()> {
        let manager = test_manager(test_runtime_dir())?;
        let thread = manager
            .create_thread(CreateThreadRequest {
                worker_model: None,
                model: None,
                workspace: None,
                mode: None,
                allow_shell: None,
                trust_mode: None,
                auto_approve: Some(true),
                archived: false,
                system_prompt: None,
                task_id: None,
            })
            .await?;
        let mut harness = install_mock_engine(&manager, &thread.id).await;
        let mut event_rx = manager.subscribe_events();
        let _turn = manager
            .start_turn(
                &thread.id,
                StartTurnRequest {
                    prompt: "show your thinking".to_string(),
                    input_summary: None,
                    model: None,
                    mode: None,
                    allow_shell: None,
                    trust_mode: None,
                    auto_approve: Some(true),
                    attachments: Vec::new(),
                },
            )
            .await?;
        assert!(matches!(
            harness.rx_op.recv().await,
            Some(Op::SendMessage { .. })
        ));

        harness
            .tx_event
            .send(EngineEvent::ThinkingStarted { index: 0 })
            .await?;
        harness
            .tx_event
            .send(EngineEvent::ThinkingDelta {
                index: 0,
                content: "Let me reason about this.".to_string(),
            })
            .await?;
        harness
            .tx_event
            .send(EngineEvent::ThinkingComplete { index: 0 })
            .await?;
        harness
            .tx_event
            .send(EngineEvent::TurnComplete {
                usage: Usage::default(),
                status: TurnOutcomeStatus::Completed,
                error: None,
                end_reason: None,
                tool_catalog: None,
                base_url: None,
                reported_model: None,
                failed_attempts: Vec::new(),
            })
            .await?;

        // One generous deadline for both events. A receive that times out
        // only means "not yet" — the reader journals each event (an fsync
        // apiece), which is slow on a loaded disk. Only a closed or lagged
        // channel ends the wait early; a per-receive budget used to end it
        // on the first stall and fail a correct run.
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut delta_seen = false;
        let mut completed_seen = false;
        while Instant::now() < deadline && (!delta_seen || !completed_seen) {
            match tokio::time::timeout(Duration::from_millis(200), event_rx.recv()).await {
                Ok(Ok(record)) => {
                    if record.event == "item.delta"
                        && record.payload.get("kind").and_then(|v| v.as_str())
                            == Some("agent_reasoning")
                    {
                        delta_seen = true;
                        assert_eq!(
                            record.payload.get("delta").and_then(|v| v.as_str()),
                            Some("Let me reason about this.")
                        );
                    }
                    if record.event == "item.completed"
                        && record
                            .payload
                            .get("item")
                            .and_then(|v| v.get("kind"))
                            .and_then(|v| v.as_str())
                            == Some("agent_reasoning")
                    {
                        completed_seen = true;
                    }
                }
                // Not yet: the deadline above bounds the wait.
                Err(_elapsed) => continue,
                Ok(Err(_closed_or_lagged)) => break,
            }
        }
        assert!(delta_seen, "expected item.delta with kind=agent_reasoning");
        assert!(
            completed_seen,
            "expected item.completed for the reasoning item"
        );
        Ok(())
    }

    #[tokio::test]
    async fn deliver_external_approval_for_unknown_id_returns_false() {
        let manager = test_manager(test_runtime_dir()).expect("manager");
        assert!(!manager.deliver_external_approval(
            "no_such_approval",
            ExternalApprovalDecision::Allow { remember: false },
        ));
        assert_eq!(manager.pending_approvals_count(), 0);
    }

    #[tokio::test]
    async fn approval_required_remember_scopes_to_the_call_family_not_the_thread() -> Result<()> {
        let manager = test_manager(test_runtime_dir())?;
        let thread = manager
            .create_thread(CreateThreadRequest {
                worker_model: None,
                model: None,
                workspace: None,
                mode: None,
                allow_shell: None,
                trust_mode: None,
                auto_approve: None,
                archived: false,
                system_prompt: None,
                task_id: None,
            })
            .await?;
        assert!(!manager.store.load_thread(&thread.id)?.auto_approve);

        let mut harness = install_mock_engine(&manager, &thread.id).await;
        let turn = manager
            .start_turn(
                &thread.id,
                StartTurnRequest {
                    prompt: "needs approval".to_string(),
                    input_summary: None,
                    model: None,
                    mode: None,
                    allow_shell: None,
                    trust_mode: None,
                    auto_approve: None,
                    attachments: Vec::new(),
                },
            )
            .await?;
        assert!(matches!(
            harness.rx_op.recv().await,
            Some(Op::SendMessage { .. })
        ));

        harness
            .tx_event
            .send(EngineEvent::ApprovalRequired {
                approval_key: "key3".to_string(),
                approval_grouping_key: "key3".to_string(),
                id: "tool_remember".to_string(),
                tool_name: "exec_command".to_string(),
                description: "remember=true".to_string(),
                input: serde_json::json!({}),
                intent_summary: None,
            })
            .await?;

        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && manager.pending_approvals_count() == 0 {
            sleep(Duration::from_millis(20)).await;
        }
        assert!(manager.deliver_external_approval(
            "tool_remember",
            ExternalApprovalDecision::Allow { remember: true },
        ));
        let _ = harness.recv_approval_event().await;

        // The grant covers the call's family (the REPL's `[a]`), never the
        // whole thread: one "always allow" must not turn every later gated
        // call in the thread yolo.
        assert!(
            !manager.store.load_thread(&thread.id)?.auto_approve,
            "remember=true must not flip thread auto_approve"
        );
        assert_eq!(
            manager.active_turn_flags(&thread.id, &turn.id).await,
            Some((false, false)),
            "remember=true leaves the active turn's flags alone"
        );
        assert!(manager.always_allowed_for(&thread.id, "key3"));
        assert!(!manager.always_allowed_for(&thread.id, "tool:other"));

        harness
            .tx_event
            .send(EngineEvent::TurnComplete {
                usage: Usage::default(),
                status: TurnOutcomeStatus::Completed,
                error: None,
                end_reason: None,
                tool_catalog: None,
                base_url: None,
                reported_model: None,
                failed_attempts: Vec::new(),
            })
            .await?;
        Ok(())
    }

    #[tokio::test]
    async fn elevation_required_with_stale_active_turn_is_denied() -> Result<()> {
        let manager = test_manager(test_runtime_dir())?;
        let thread = manager
            .create_thread(CreateThreadRequest {
                worker_model: None,
                model: None,
                workspace: None,
                mode: None,
                allow_shell: None,
                trust_mode: Some(true),
                auto_approve: Some(true),
                archived: false,
                system_prompt: None,
                task_id: None,
            })
            .await?;

        let mut harness = install_mock_engine(&manager, &thread.id).await;
        let turn = manager
            .start_turn(
                &thread.id,
                StartTurnRequest {
                    prompt: "needs elevation".to_string(),
                    input_summary: None,
                    model: None,
                    mode: None,
                    allow_shell: None,
                    trust_mode: Some(true),
                    auto_approve: Some(true),
                    attachments: Vec::new(),
                },
            )
            .await?;

        assert!(matches!(
            harness.rx_op.recv().await,
            Some(Op::SendMessage { .. })
        ));
        // The engine runs the claimed turn; once the reader is monitoring it
        // (its lifecycle event is out), pull the claim from under it.
        harness
            .tx_event
            .send(EngineEvent::TurnStarted {
                turn_id: "engine_stale".to_string(),
                synthesized: false,
            })
            .await?;
        wait_for_thread_event(&manager, &thread.id, Duration::from_secs(2), |ev| {
            ev.event == "turn.lifecycle" && ev.turn_id.as_deref() == Some(turn.id.as_str())
        })
        .await?;
        {
            let mut active = manager.active.lock().await;
            let state = active
                .engines
                .get_mut(&thread.id)
                .context("missing active thread state")?;
            state.active_turn = None;
        }

        harness
            .tx_event
            .send(EngineEvent::ElevationRequired {
                tool_id: "tool_stale_elevated".to_string(),
                tool_name: "exec_command".to_string(),
                command: None,
                denial_reason: "sandbox denied".to_string(),
                blocked_network: false,
                blocked_write: false,
            })
            .await?;

        assert_eq!(
            harness.recv_approval_event().await,
            Some(MockApprovalEvent::Denied {
                id: "tool_stale_elevated".to_string(),
            })
        );

        harness
            .tx_event
            .send(EngineEvent::TurnComplete {
                usage: Usage {
                    input_tokens: 0,
                    output_tokens: 0,
                    ..Usage::default()
                },
                status: TurnOutcomeStatus::Completed,
                error: None,
                end_reason: None,
                tool_catalog: None,
                base_url: None,
                reported_model: None,
                failed_attempts: Vec::new(),
            })
            .await?;

        let terminal = wait_for_terminal_turn(&manager, &turn.id, Duration::from_secs(2)).await?;
        assert_eq!(terminal.status, RuntimeTurnStatus::Completed);
        Ok(())
    }

    #[tokio::test]
    async fn steer_turn_on_active_turn_records_item_and_event() -> Result<()> {
        let manager = test_manager(test_runtime_dir())?;
        let thread = manager
            .create_thread(CreateThreadRequest {
                worker_model: None,
                model: None,
                workspace: None,
                mode: None,
                allow_shell: None,
                trust_mode: None,
                auto_approve: None,
                archived: false,
                system_prompt: None,
                task_id: None,
            })
            .await?;

        let harness = install_mock_engine(&manager, &thread.id).await;
        let mut rx_op = harness.rx_op;
        let mut rx_steer = harness.rx_steer;
        let tx_event = harness.tx_event;
        let (steer_seen_tx, steer_seen_rx) = oneshot::channel::<SteerInput>();
        tokio::spawn(async move {
            if matches!(rx_op.recv().await, Some(Op::SendMessage { .. })) {
                let _ = tx_event
                    .send(EngineEvent::TurnStarted {
                        turn_id: "engine_turn_steer".to_string(),
                        synthesized: false,
                    })
                    .await;
                if let Some(steer) = rx_steer.recv().await {
                    let _ = steer_seen_tx.send(steer);
                }
                let _ = tx_event
                    .send(EngineEvent::MessageStarted { index: 0 })
                    .await;
                let _ = tx_event
                    .send(EngineEvent::MessageDelta {
                        index: 0,
                        content: "steered response".to_string(),
                    })
                    .await;
                let _ = tx_event
                    .send(EngineEvent::MessageComplete { index: 0 })
                    .await;
                let _ = tx_event
                    .send(EngineEvent::TurnComplete {
                        usage: Usage {
                            input_tokens: 8,
                            output_tokens: 9,
                            ..Usage::default()
                        },
                        status: TurnOutcomeStatus::Completed,
                        error: None,
                        end_reason: None,
                        tool_catalog: None,
                        base_url: None,
                        reported_model: None,
                        failed_attempts: Vec::new(),
                    })
                    .await;
            }
        });

        let turn = manager
            .start_turn(
                &thread.id,
                StartTurnRequest {
                    prompt: "initial".to_string(),
                    input_summary: None,
                    model: None,
                    mode: None,
                    allow_shell: None,
                    trust_mode: None,
                    auto_approve: None,
                    attachments: Vec::new(),
                },
            )
            .await?;

        let steer_text = "add bullet list".to_string();
        let steered_turn = manager
            .steer_turn(
                &thread.id,
                &turn.id,
                SteerTurnRequest {
                    prompt: steer_text.clone(),
                    attachments: Vec::new(),
                    rpc_id: Some("rpc_steer".to_string()),
                },
            )
            .await?;
        assert_eq!(steered_turn.steer_count, 1);
        let observed_steer = steer_seen_rx
            .await
            .context("driver did not receive steer")?;
        assert_eq!(observed_steer.text, steer_text);
        assert!(observed_steer.image_paths.is_empty(), "{observed_steer:?}");

        let final_turn = wait_for_terminal_turn(&manager, &turn.id, Duration::from_secs(2)).await?;
        assert_eq!(final_turn.status, RuntimeTurnStatus::Completed);
        assert_eq!(final_turn.steer_count, 1);

        let events = manager.events_since(&thread.id, None)?;
        assert!(events.iter().any(|ev| ev.event == "turn.steered"));
        assert!(events.iter().any(|ev| {
            ev.event == "item.completed"
                && ev
                    .payload
                    .get("item")
                    .and_then(|item| item.get("detail"))
                    .and_then(Value::as_str)
                    == Some("add bullet list")
        }));
        // The steer's user item announces itself (clients settle it live)
        // and carries the client's correlation id.
        assert!(events.iter().any(|ev| {
            ev.event == "item.started"
                && ev.payload.pointer("/item/kind").and_then(Value::as_str) == Some("user_message")
                && ev
                    .payload
                    .pointer("/item/metadata/rpc_id")
                    .and_then(Value::as_str)
                    == Some("rpc_steer")
        }));
        Ok(())
    }

    #[tokio::test]
    async fn steer_turn_with_attachments_delivers_images_and_records_metadata() -> Result<()> {
        let _home = ScratchHome::mount();
        let manager = test_manager(test_runtime_dir())?;
        let thread = attachment_thread(&manager).await?;
        let harness = install_mock_engine(&manager, &thread.id).await;
        let mut rx_steer = harness.rx_steer;
        let turn = manager
            .start_turn(&thread.id, plain_start_turn("running"))
            .await?;

        let steered = manager
            .steer_turn(
                &thread.id,
                &turn.id,
                SteerTurnRequest {
                    prompt: "look at this".to_string(),
                    attachments: vec![png_attachment("shot.png")],
                    rpc_id: None,
                },
            )
            .await?;
        assert_eq!(steered.steer_count, 1);
        match rx_steer.recv().await {
            Some(payload) => {
                assert_eq!(payload.text, "look at this", "{payload:?}");
                assert_eq!(payload.image_paths.len(), 1, "the image rides the steer");
                assert!(
                    payload.image_paths[0]
                        .to_string_lossy()
                        .contains("attachments"),
                    "the engine gets the store path: {payload:?}"
                );
            }
            other => panic!("expected a steer on the engine channel, got {other:?}"),
        }

        // An image-only steer is accepted: the intake substitutes the
        // `[image]` placeholder text, mirroring a turn's opening message.
        manager
            .steer_turn(
                &thread.id,
                &turn.id,
                SteerTurnRequest {
                    prompt: String::new(),
                    attachments: vec![png_attachment("only.png")],
                    rpc_id: None,
                },
            )
            .await?;
        match rx_steer.recv().await {
            Some(payload) => {
                assert_eq!(payload.text, "[image]", "{payload:?}");
                assert_eq!(payload.image_paths.len(), 1);
            }
            other => panic!("expected the second steer, got {other:?}"),
        }

        // Both steer user items carry their attachment descriptors, so a
        // client renders the settled messages like any attachment-carrying
        // user item.
        let detail = manager.get_thread_detail(&thread.id).await?;
        let steered_items = detail
            .items
            .iter()
            .filter(|item| item.turn_id == turn.id && item.detail.as_deref() != Some("running"))
            .collect::<Vec<_>>();
        assert_eq!(steered_items.len(), 2, "{:?}", detail.items);
        for item in &steered_items {
            assert!(
                item.metadata
                    .as_ref()
                    .and_then(|m| m.get("attachments"))
                    .is_some(),
                "steer item misses attachment descriptors: {item:?}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn compaction_lifecycle_emits_item_events_with_compaction_counts() -> Result<()> {
        let manager = test_manager(test_runtime_dir())?;
        let thread = manager
            .create_thread(CreateThreadRequest {
                worker_model: None,
                model: None,
                workspace: None,
                mode: None,
                allow_shell: None,
                trust_mode: None,
                auto_approve: None,
                archived: false,
                system_prompt: None,
                task_id: None,
            })
            .await?;

        let harness = install_mock_engine(&manager, &thread.id).await;
        let mut rx_op = harness.rx_op;
        let tx_event = harness.tx_event;
        tokio::spawn(async move {
            let mut op_count = 0usize;
            while let Some(op) = rx_op.recv().await {
                match op {
                    Op::SendMessage { .. } => {
                        op_count = op_count.saturating_add(1);
                        let _ = tx_event
                            .send(EngineEvent::TurnStarted {
                                turn_id: "engine_turn_auto".to_string(),
                                synthesized: false,
                            })
                            .await;
                        let _ = tx_event
                            .send(EngineEvent::CompactionStarted {
                                id: "auto_compact_1".to_string(),
                                auto: true,
                                message: "auto compact begin".to_string(),
                            })
                            .await;
                        let _ = tx_event
                            .send(EngineEvent::CompactionCompleted {
                                id: "auto_compact_1".to_string(),
                                auto: true,
                                message: "auto compact done".to_string(),
                                messages_before: Some(7),
                                messages_after: Some(3),
                            })
                            .await;
                        let _ = tx_event
                            .send(EngineEvent::TurnComplete {
                                usage: Usage {
                                    input_tokens: 3,
                                    output_tokens: 3,
                                    ..Usage::default()
                                },
                                status: TurnOutcomeStatus::Completed,
                                error: None,
                                end_reason: None,
                                tool_catalog: None,
                                base_url: None,
                                reported_model: None,
                                failed_attempts: Vec::new(),
                            })
                            .await;
                    }
                    Op::CompactContext => {
                        op_count = op_count.saturating_add(1);
                        let _ = tx_event
                            .send(EngineEvent::CompactionStarted {
                                id: "manual_compact_1".to_string(),
                                auto: false,
                                message: "manual compact begin".to_string(),
                            })
                            .await;
                        let _ = tx_event
                            .send(EngineEvent::CompactionCompleted {
                                id: "manual_compact_1".to_string(),
                                auto: false,
                                message: "manual compact done".to_string(),
                                messages_before: Some(5),
                                messages_after: Some(2),
                            })
                            .await;
                        let _ = tx_event
                            .send(EngineEvent::TurnComplete {
                                usage: Usage {
                                    input_tokens: 1,
                                    output_tokens: 1,
                                    ..Usage::default()
                                },
                                status: TurnOutcomeStatus::Completed,
                                error: None,
                                end_reason: None,
                                tool_catalog: None,
                                base_url: None,
                                reported_model: None,
                                failed_attempts: Vec::new(),
                            })
                            .await;
                    }
                    _ => {}
                }
                if op_count >= 2 {
                    break;
                }
            }
        });

        let auto_turn = manager
            .start_turn(
                &thread.id,
                StartTurnRequest {
                    prompt: "trigger auto".to_string(),
                    input_summary: None,
                    model: None,
                    mode: None,
                    allow_shell: None,
                    trust_mode: None,
                    auto_approve: None,
                    attachments: Vec::new(),
                },
            )
            .await?;
        let auto_turn =
            wait_for_terminal_turn(&manager, &auto_turn.id, Duration::from_secs(2)).await?;
        assert_eq!(auto_turn.status, RuntimeTurnStatus::Completed);

        let manual_turn = manager
            .compact_thread(
                &thread.id,
                CompactThreadRequest {
                    reason: Some("manual request".to_string()),
                },
            )
            .await?;
        let manual_turn =
            wait_for_terminal_turn(&manager, &manual_turn.id, Duration::from_secs(2)).await?;
        assert_eq!(manual_turn.status, RuntimeTurnStatus::Completed);

        let events = manager.events_since(&thread.id, None)?;
        assert!(events.iter().any(|ev| {
            ev.event == "item.started"
                && ev
                    .payload
                    .get("item")
                    .and_then(|item| item.get("kind"))
                    .and_then(Value::as_str)
                    == Some("context_compaction")
                && ev.payload.get("auto").and_then(Value::as_bool) == Some(true)
        }));
        assert!(events.iter().any(|ev| {
            ev.event == "item.completed"
                && ev
                    .payload
                    .get("item")
                    .and_then(|item| item.get("kind"))
                    .and_then(Value::as_str)
                    == Some("context_compaction")
                && ev.payload.get("auto").and_then(Value::as_bool) == Some(true)
                && ev.payload.get("messages_before").and_then(Value::as_u64) == Some(7)
                && ev.payload.get("messages_after").and_then(Value::as_u64) == Some(3)
        }));
        assert!(events.iter().any(|ev| {
            ev.event == "item.completed"
                && ev
                    .payload
                    .get("item")
                    .and_then(|item| item.get("kind"))
                    .and_then(Value::as_str)
                    == Some("context_compaction")
                && ev.payload.get("auto").and_then(Value::as_bool) == Some(false)
                && ev.payload.get("messages_before").and_then(Value::as_u64) == Some(5)
                && ev.payload.get("messages_after").and_then(Value::as_u64) == Some(2)
        }));
        Ok(())
    }

    #[test]
    fn summarize_text_truncates() {
        let out = summarize_text("abcdefghijklmnopqrstuvwxyz", 10);
        assert_eq!(out, "abcdefg...");
    }

    #[test]
    fn approval_decision_requires_auto_approve_and_trust_for_full_access() {
        assert_eq!(
            RuntimeThreadManager::approval_decision(false, false, false),
            RuntimeApprovalDecision::DenyTool
        );
        assert_eq!(
            RuntimeThreadManager::approval_decision(true, false, false),
            RuntimeApprovalDecision::ApproveTool
        );
        assert_eq!(
            RuntimeThreadManager::approval_decision(true, false, true),
            RuntimeApprovalDecision::DenyTool
        );
        assert_eq!(
            RuntimeThreadManager::approval_decision(true, true, true),
            RuntimeApprovalDecision::RetryWithFullAccess
        );
    }

    #[test]
    fn opening_manager_recovers_stale_queued_and_in_progress_work() -> Result<()> {
        let data_dir = test_runtime_dir();
        let manager = test_manager(data_dir.clone())?;
        let started_at = Utc::now() - chrono::Duration::seconds(5);
        let created_at = started_at - chrono::Duration::seconds(1);

        let thread = ThreadRecord {
            schema_version: CURRENT_RUNTIME_SCHEMA_VERSION,
            id: "thr_restart".to_string(),
            created_at,
            updated_at: created_at,
            model: DEFAULT_TEXT_MODEL.to_string(),
            workspace: PathBuf::from("."),
            mode: "agent".to_string(),
            allow_shell: false,
            trust_mode: false,
            auto_approve: false,
            latest_turn_id: Some("turn_in_progress".to_string()),
            latest_response_bookmark: None,
            archived: false,
            system_prompt: None,
            task_id: None,
            title: None,
            language: None,
            coherence_state: CoherenceState::default(),
            queue: Vec::new(),
            origin: None,
            parent_id: None,
            agent_type: None,
            spawn_depth: None,
            subagent_mode: None,
            subagent_status: None,
            subagent_descriptor_seq: None,
            worker_model: None,
        };
        manager.store.save_thread(&thread)?;

        let completed_item = TurnItemRecord {
            schema_version: CURRENT_RUNTIME_SCHEMA_VERSION,
            id: "item_completed".to_string(),
            turn_id: "turn_in_progress".to_string(),
            kind: TurnItemKind::Status,
            status: TurnItemLifecycleStatus::Completed,
            summary: "done".to_string(),
            detail: None,
            metadata: None,
            artifact_refs: Vec::new(),
            started_at: Some(started_at),
            ended_at: Some(started_at + chrono::Duration::seconds(1)),
        };
        let in_progress_item = TurnItemRecord {
            schema_version: CURRENT_RUNTIME_SCHEMA_VERSION,
            id: "item_in_progress".to_string(),
            turn_id: "turn_in_progress".to_string(),
            kind: TurnItemKind::ToolCall,
            status: TurnItemLifecycleStatus::InProgress,
            summary: "running".to_string(),
            detail: None,
            metadata: None,
            artifact_refs: Vec::new(),
            started_at: Some(started_at),
            ended_at: None,
        };
        let queued_item = TurnItemRecord {
            schema_version: CURRENT_RUNTIME_SCHEMA_VERSION,
            id: "item_queued".to_string(),
            turn_id: "turn_queued".to_string(),
            kind: TurnItemKind::ToolCall,
            status: TurnItemLifecycleStatus::Queued,
            summary: "queued".to_string(),
            detail: None,
            metadata: None,
            artifact_refs: Vec::new(),
            started_at: None,
            ended_at: None,
        };
        manager.store.save_item(&completed_item)?;
        manager.store.save_item(&in_progress_item)?;
        manager.store.save_item(&queued_item)?;

        manager.store.save_turn(&TurnRecord {
            schema_version: CURRENT_RUNTIME_SCHEMA_VERSION,
            id: "turn_in_progress".to_string(),
            thread_id: thread.id.clone(),
            status: RuntimeTurnStatus::InProgress,
            input_summary: "hello".to_string(),
            created_at,
            started_at: Some(started_at),
            ended_at: None,
            duration_ms: None,
            usage: None,
            error: None,
            end_reason: None,
            item_ids: vec![completed_item.id.clone(), in_progress_item.id.clone()],
            steer_count: 0,
            tool_catalog: None,
            base_url: None,
            model: None,
        })?;
        manager.store.save_turn(&TurnRecord {
            schema_version: CURRENT_RUNTIME_SCHEMA_VERSION,
            id: "turn_queued".to_string(),
            thread_id: thread.id.clone(),
            status: RuntimeTurnStatus::Queued,
            input_summary: "later".to_string(),
            created_at,
            started_at: None,
            ended_at: None,
            duration_ms: None,
            usage: None,
            error: None,
            end_reason: None,
            item_ids: vec![queued_item.id.clone()],
            steer_count: 0,
            tool_catalog: None,
            base_url: None,
            model: None,
        })?;
        drop(manager);

        let recovered = test_manager(data_dir)?;

        let recovered_thread = recovered.store.load_thread(&thread.id)?;
        assert!(recovered_thread.updated_at >= thread.updated_at);

        let recovered_in_progress_turn = recovered.store.load_turn("turn_in_progress")?;
        assert_eq!(
            recovered_in_progress_turn.status,
            RuntimeTurnStatus::Interrupted
        );
        assert_eq!(
            recovered_in_progress_turn.error.as_deref(),
            Some(RUNTIME_RESTART_REASON)
        );
        assert!(recovered_in_progress_turn.ended_at.is_some());
        assert!(
            recovered_in_progress_turn
                .duration_ms
                .is_some_and(|duration| duration >= 5_000)
        );

        let recovered_queued_turn = recovered.store.load_turn("turn_queued")?;
        assert_eq!(recovered_queued_turn.status, RuntimeTurnStatus::Interrupted);
        assert_eq!(
            recovered_queued_turn.error.as_deref(),
            Some(RUNTIME_RESTART_REASON)
        );
        assert!(recovered_queued_turn.ended_at.is_some());
        assert_eq!(recovered_queued_turn.duration_ms, None);

        assert_eq!(
            recovered.store.load_item(&completed_item.id)?.status,
            TurnItemLifecycleStatus::Completed
        );
        let recovered_in_progress_item = recovered.store.load_item(&in_progress_item.id)?;
        assert_eq!(
            recovered_in_progress_item.status,
            TurnItemLifecycleStatus::Interrupted
        );
        assert!(recovered_in_progress_item.ended_at.is_some());

        let recovered_queued_item = recovered.store.load_item(&queued_item.id)?;
        assert_eq!(
            recovered_queued_item.status,
            TurnItemLifecycleStatus::Interrupted
        );
        assert!(recovered_queued_item.ended_at.is_some());

        Ok(())
    }

    #[test]
    fn parse_mode_defaults_to_agent() {
        assert_eq!(parse_mode("unknown"), AppMode::Agent);
        assert_eq!(parse_mode("plan"), AppMode::Plan);
    }

    fn rebind_event(event: &str, agent_id: &str, seq: u64) -> RuntimeEventRecord {
        RuntimeEventRecord {
            schema_version: CURRENT_RUNTIME_SCHEMA_VERSION,
            seq,
            timestamp: Utc::now(),
            thread_id: "thr_test".to_string(),
            turn_id: Some("turn_test".to_string()),
            item_id: None,
            event: event.to_string(),
            payload: json!({ "agent_id": agent_id }),
        }
    }

    #[test]
    fn collect_agent_rebind_hints_resumes_a_mid_fanout_session() {
        // Mirror what runtime_threads persists during a real fanout: three
        // workers spawned, two finished, one still running when the session
        // was killed. The REPL re-attach must rebuild placeholders for the
        // running worker AND the two completed workers (the fanout card
        // tracks all of them so the dot-grid stays accurate post-resume).
        let events = vec![
            rebind_event("agent.spawned", "agent_a", 1),
            rebind_event("agent.spawned", "agent_b", 2),
            rebind_event("agent.spawned", "agent_c", 3),
            rebind_event("agent.progress", "agent_a", 4),
            rebind_event("agent.completed", "agent_a", 5),
            rebind_event("agent.progress", "agent_b", 6),
            rebind_event("agent.completed", "agent_b", 7),
            rebind_event("agent.progress", "agent_c", 8),
        ];
        let hints = collect_agent_rebind_hints(&events);
        assert_eq!(hints.len(), 3, "every fanout worker must be rebound");
        let by_id: std::collections::BTreeMap<&str, AgentRebindStatus> = hints
            .iter()
            .map(|h| (h.agent_id.as_str(), h.status))
            .collect();
        assert_eq!(by_id.get("agent_a"), Some(&AgentRebindStatus::Completed));
        assert_eq!(by_id.get("agent_b"), Some(&AgentRebindStatus::Completed));
        assert_eq!(
            by_id.get("agent_c"),
            Some(&AgentRebindStatus::InProgress),
            "in-flight worker must rebind in InProgress, not downgrade"
        );
    }

    #[test]
    fn collect_agent_rebind_hints_ignores_unrelated_events() {
        // Status / tool events should not produce phantom hints — only the
        // agent.* family carries the contract we re-bind from.
        let events = vec![
            RuntimeEventRecord {
                schema_version: CURRENT_RUNTIME_SCHEMA_VERSION,
                seq: 1,
                timestamp: Utc::now(),
                thread_id: "thr".to_string(),
                turn_id: None,
                item_id: None,
                event: "tool.completed".to_string(),
                payload: json!({"name": "read_file"}),
            },
            rebind_event("agent.spawned", "agent_x", 2),
            RuntimeEventRecord {
                schema_version: CURRENT_RUNTIME_SCHEMA_VERSION,
                seq: 3,
                timestamp: Utc::now(),
                thread_id: "thr".to_string(),
                turn_id: None,
                item_id: None,
                event: "compaction.completed".to_string(),
                payload: json!({"messages_after": 12}),
            },
        ];
        let hints = collect_agent_rebind_hints(&events);
        assert_eq!(hints.len(), 1);
        assert_eq!(hints[0].agent_id, "agent_x");
    }

    #[test]
    fn collect_agent_rebind_hints_does_not_downgrade_completed_to_in_progress() {
        // Out-of-order replay: a stale `agent.progress` arriving after the
        // completed event must NOT clobber the terminal status. This matters
        // when an event log is concatenated from interrupted segments.
        let events = vec![
            rebind_event("agent.spawned", "agent_y", 1),
            rebind_event("agent.completed", "agent_y", 2),
            rebind_event("agent.progress", "agent_y", 3),
        ];
        let hints = collect_agent_rebind_hints(&events);
        assert_eq!(hints.len(), 1);
        assert_eq!(hints[0].status, AgentRebindStatus::Completed);
    }

    /// Helper for the `fork_at_user_message` tests: write a sequence of
    /// (user, assistant) turns under the given thread id. Each turn gets
    /// one UserMessage item carrying `user_text` in `detail` plus one
    /// AgentMessage item. Turn `created_at` is monotonically increasing
    /// so the chronological sort in `list_turns_for_thread` is stable.
    fn seed_turns_with_user_messages(
        manager: &RuntimeThreadManager,
        thread_id: &str,
        user_texts: &[&str],
    ) -> Result<Vec<String>> {
        let mut turn_ids = Vec::new();
        let base = Utc::now();
        for (offset, text) in user_texts.iter().enumerate() {
            let created_at = base + chrono::Duration::milliseconds(offset as i64);
            let turn_id = format!("turn_test_{offset}");
            let user_item_id = format!("item_user_{offset}");
            let asst_item_id = format!("item_asst_{offset}");
            manager.store.save_item(&TurnItemRecord {
                schema_version: CURRENT_RUNTIME_SCHEMA_VERSION,
                id: user_item_id.clone(),
                turn_id: turn_id.clone(),
                kind: TurnItemKind::UserMessage,
                status: TurnItemLifecycleStatus::Completed,
                summary: (*text).to_string(),
                detail: Some((*text).to_string()),
                metadata: None,
                artifact_refs: Vec::new(),
                started_at: Some(created_at),
                ended_at: Some(created_at),
            })?;
            manager.store.save_item(&TurnItemRecord {
                schema_version: CURRENT_RUNTIME_SCHEMA_VERSION,
                id: asst_item_id.clone(),
                turn_id: turn_id.clone(),
                kind: TurnItemKind::AgentMessage,
                status: TurnItemLifecycleStatus::Completed,
                summary: format!("reply {offset}"),
                detail: Some(format!("reply {offset}")),
                metadata: None,
                artifact_refs: Vec::new(),
                started_at: Some(created_at),
                ended_at: Some(created_at),
            })?;
            manager.store.save_turn(&TurnRecord {
                schema_version: CURRENT_RUNTIME_SCHEMA_VERSION,
                id: turn_id.clone(),
                thread_id: thread_id.to_string(),
                status: RuntimeTurnStatus::Completed,
                input_summary: (*text).to_string(),
                created_at,
                started_at: Some(created_at),
                ended_at: Some(created_at),
                duration_ms: Some(0),
                usage: None,
                error: None,
                end_reason: None,
                item_ids: vec![user_item_id, asst_item_id],
                steer_count: 0,
                tool_catalog: None,
                base_url: None,
                model: None,
            })?;
            turn_ids.push(turn_id);
        }
        Ok(turn_ids)
    }

    #[tokio::test]
    async fn fork_at_user_message_drops_tail_and_returns_user_text() -> Result<()> {
        // Seed three completed user/assistant turns. Backtracking with
        // depth=0 should drop only the most recent turn ("third") and
        // hand back its original text so the caller can refill the
        // composer.
        let manager = test_manager(test_runtime_dir())?;
        let thread = manager
            .create_thread(CreateThreadRequest {
                worker_model: None,
                model: None,
                workspace: None,
                mode: None,
                allow_shell: None,
                trust_mode: None,
                auto_approve: None,
                archived: false,
                system_prompt: None,
                task_id: None,
            })
            .await?;
        seed_turns_with_user_messages(&manager, &thread.id, &["first", "second", "third"])?;

        let (forked, original_text) = manager.fork_at_user_message(&thread.id, 0).await?;
        assert_eq!(original_text.as_deref(), Some("third"));
        assert_ne!(forked.id, thread.id);

        let forked_turns = manager.store.list_turns_for_thread(&forked.id)?;
        assert_eq!(
            forked_turns.len(),
            2,
            "depth=0 should drop the most recent turn"
        );
        let summaries: Vec<&str> = forked_turns
            .iter()
            .map(|t| t.input_summary.as_str())
            .collect();
        assert_eq!(summaries, vec!["first", "second"]);
        Ok(())
    }

    #[tokio::test]
    async fn fork_at_user_message_depth_one_drops_two_turns() -> Result<()> {
        let manager = test_manager(test_runtime_dir())?;
        let thread = manager
            .create_thread(CreateThreadRequest {
                worker_model: None,
                model: None,
                workspace: None,
                mode: None,
                allow_shell: None,
                trust_mode: None,
                auto_approve: None,
                archived: false,
                system_prompt: None,
                task_id: None,
            })
            .await?;
        seed_turns_with_user_messages(&manager, &thread.id, &["a", "b", "c", "d"])?;

        let (forked, original_text) = manager.fork_at_user_message(&thread.id, 1).await?;
        assert_eq!(original_text.as_deref(), Some("c"));
        let forked_turns = manager.store.list_turns_for_thread(&forked.id)?;
        let summaries: Vec<&str> = forked_turns
            .iter()
            .map(|t| t.input_summary.as_str())
            .collect();
        assert_eq!(summaries, vec!["a", "b"]);
        Ok(())
    }

    #[tokio::test]
    async fn fork_at_user_message_out_of_range_errors() -> Result<()> {
        let manager = test_manager(test_runtime_dir())?;
        let thread = manager
            .create_thread(CreateThreadRequest {
                worker_model: None,
                model: None,
                workspace: None,
                mode: None,
                allow_shell: None,
                trust_mode: None,
                auto_approve: None,
                archived: false,
                system_prompt: None,
                task_id: None,
            })
            .await?;
        seed_turns_with_user_messages(&manager, &thread.id, &["only"])?;

        let err = manager.fork_at_user_message(&thread.id, 5).await.err();
        assert!(err.is_some(), "depth past the end should bail out");
        Ok(())
    }

    #[tokio::test]
    async fn fork_at_user_message_does_not_mutate_source() -> Result<()> {
        // The source thread must be untouched: turns still present, items
        // still present, latest_turn_id still pointing at the original
        // tail. Backtrack creates a sibling, never edits in place.
        let manager = test_manager(test_runtime_dir())?;
        let thread = manager
            .create_thread(CreateThreadRequest {
                worker_model: None,
                model: None,
                workspace: None,
                mode: None,
                allow_shell: None,
                trust_mode: None,
                auto_approve: None,
                archived: false,
                system_prompt: None,
                task_id: None,
            })
            .await?;
        let turn_ids = seed_turns_with_user_messages(&manager, &thread.id, &["x", "y", "z"])?;

        let _ = manager.fork_at_user_message(&thread.id, 0).await?;

        let source_turns = manager.store.list_turns_for_thread(&thread.id)?;
        assert_eq!(
            source_turns.len(),
            3,
            "source thread must still hold every turn after fork"
        );
        for tid in &turn_ids {
            assert!(
                manager.store.load_turn(tid).is_ok(),
                "turn {tid} must remain on disk"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn goal_actions_mutate_the_live_goal_state() {
        let dir = test_runtime_dir();
        let manager = test_manager(dir.clone()).expect("manager");
        let thread = sample_thread("thr_goal");
        manager.store.save_thread(&thread).expect("save thread");
        install_mock_engine(&manager, "thr_goal").await;
        {
            let active = manager.active.lock().await;
            let state = active
                .engines
                .get("thr_goal")
                .expect("engine")
                .goal_state
                .clone();
            state
                .lock()
                .expect("goal")
                .create("ship it".into(), Some(100));
        }
        let (loaded, goal) = manager.goal_peek("thr_goal").await.expect("peek");
        assert!(loaded);
        assert_eq!(goal.expect("goal")["objective"], "ship it");

        let paused = manager
            .apply_goal_action("thr_goal", GoalAction::Pause)
            .await
            .expect("pause")
            .expect("goal");
        assert_eq!(paused["status"], "paused");
        assert_eq!(paused["blocker"], "paused from the desktop");

        let resumed = manager
            .apply_goal_action("thr_goal", GoalAction::Resume)
            .await
            .expect("resume")
            .expect("goal");
        assert_eq!(resumed["status"], "active");

        let edited = manager
            .apply_goal_action(
                "thr_goal",
                GoalAction::Edit {
                    objective: "ship it well".into(),
                    token_budget: Some(250),
                },
            )
            .await
            .expect("edit")
            .expect("goal");
        assert_eq!(edited["objective"], "ship it well");
        assert_eq!(
            edited["token_budget"], 250,
            "a host edit adopts the supplied budget"
        );

        // An objective-only edit keeps that budget rather than erasing it.
        let renamed = manager
            .apply_goal_action(
                "thr_goal",
                GoalAction::Edit {
                    objective: "ship it well".into(),
                    token_budget: None,
                },
            )
            .await
            .expect("edit")
            .expect("goal");
        assert_eq!(renamed["token_budget"], 250);
        assert_eq!(renamed["status"], "active");

        assert!(
            manager
                .apply_goal_action("thr_goal", GoalAction::Clear)
                .await
                .expect("clear")
                .is_none()
        );
        assert_eq!(
            manager.goal_peek("thr_goal").await.expect("peek"),
            (true, None)
        );

        // Pausing with no goal is a business error, not a silent no-op.
        assert!(
            manager
                .apply_goal_action("thr_goal", GoalAction::Pause)
                .await
                .is_err()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn goal_seed_restores_active_and_completed_but_not_stopped_goals() {
        let mut active = sample_item("turn_1", "item_goal", TurnItemLifecycleStatus::Completed);
        active.summary = "create_goal".into();
        active.detail = Some(
            json!({ "objective": "ship", "status": "active", "token_budget": 10 }).to_string(),
        );
        assert_eq!(
            goal_seed_from_items(&[active]),
            Some(("ship".to_string(), Some(10), false))
        );

        let mut complete = sample_item("turn_1", "item_done", TurnItemLifecycleStatus::Completed);
        complete.summary = "update_goal".into();
        complete.detail = Some(
            json!({ "objective": "ship", "status": "complete", "evidence": "done" }).to_string(),
        );
        assert_eq!(
            goal_seed_from_items(&[complete]),
            Some(("ship".to_string(), None, true))
        );

        for status in ["paused", "blocked"] {
            let mut stopped =
                sample_item("turn_1", "item_stop", TurnItemLifecycleStatus::Completed);
            stopped.summary = "update_goal".into();
            stopped.detail = Some(json!({ "objective": "ship", "status": status }).to_string());
            assert!(
                goal_seed_from_items(&[stopped]).is_none(),
                "a {status} goal must not be restarted by a reload"
            );
        }
    }

    /// A crash fragment at the event tail is dropped, and the next append lands
    /// on a clean line (the child transcript stays replayable).
    #[tokio::test]
    async fn torn_event_tail_is_dropped_before_the_next_append() {
        let dir = test_runtime_dir();
        let store = Arc::new(RuntimeThreadStore::open(dir.clone()).expect("store"));
        store
            .append_event("thr_child", None, None, "subagent.descriptor", json!({}))
            .await
            .expect("first event");
        let path = dir.join("events").join("thr_child.jsonl");
        {
            use std::io::Write;
            let mut file = std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .expect("open events");
            file.write_all(b"{\"seq\":2,\"event\":\"torn")
                .expect("write torn tail");
        }
        let events = store
            .events_since("thr_child", None)
            .expect("tolerant read");
        assert_eq!(events.len(), 1);
        store
            .append_event("thr_child", None, None, "turn.started", json!({}))
            .await
            .expect("append after torn tail");
        let events = store.events_since("thr_child", None).expect("clean read");
        assert_eq!(events.len(), 2);
        assert_eq!(events[1].event, "turn.started");
    }

    // === Child-session journal ===========================================

    use codesmith_agent_runtime::child_journal::{
        ChildSessionEvent, ChildSessionJournalFactory, ChildSessionMode, ChildSessionStatus,
    };

    async fn open_child_journal(
        manager: &RuntimeThreadManager,
        child_id: &str,
        parent_id: &str,
        mode: ChildSessionMode,
    ) -> Arc<dyn codesmith_agent_runtime::child_journal::ChildSessionJournal> {
        let factory = subagent_journal::RuntimeChildJournalFactory::new(Arc::clone(&manager.store));
        factory
            .open(subagent_journal::descriptor_for_test(
                child_id,
                parent_id,
                mode,
                "map the auth middleware",
            ))
            .expect("child journal")
    }

    /// Two calls of the same tool in one parallel batch: the executor ends
    /// them in reverse start order. FIFO pairing swapped every such pair's
    /// arguments and results in the persisted transcript.
    #[tokio::test]
    async fn child_journal_pairs_parallel_same_name_results_with_their_calls() {
        let data_dir = test_runtime_dir();
        let manager = test_manager(data_dir).expect("manager");
        manager
            .store
            .save_thread(&sample_thread("thr_parent"))
            .expect("parent thread");
        let journal = open_child_journal(
            &manager,
            "agent_pair",
            "thr_parent",
            ChildSessionMode::OneShot,
        )
        .await;
        journal.record(ChildSessionEvent::Started).await;
        journal
            .record(ChildSessionEvent::UserMessage {
                text: "read both".to_string(),
            })
            .await;
        for (id, path) in [("call_a", "a.rs"), ("call_b", "b.rs")] {
            journal
                .record(ChildSessionEvent::ToolStarted {
                    id: id.to_string(),
                    name: "read_file".to_string(),
                    input: json!({ "path": path }),
                })
                .await;
        }
        // Engine order: the last started call ends first.
        for content in ["RESULT_B", "RESULT_A"] {
            journal
                .record(ChildSessionEvent::ToolFinished {
                    name: "read_file".to_string(),
                    ok: true,
                    content: content.to_string(),
                })
                .await;
        }

        let detail = manager
            .get_thread_detail("agent_pair")
            .await
            .expect("child detail");
        let detail_for = |path: &str| {
            detail
                .items
                .iter()
                .find(|item| {
                    item.metadata
                        .as_ref()
                        .and_then(|metadata| metadata.pointer("/arguments/path"))
                        .and_then(Value::as_str)
                        == Some(path)
                })
                .and_then(|item| item.detail.clone())
        };
        assert_eq!(detail_for("a.rs").as_deref(), Some("RESULT_A"));
        assert_eq!(detail_for("b.rs").as_deref(), Some("RESULT_B"));
    }

    /// "Model-visible means logged": a child's turn record carries the base
    /// URL of the client its requests went through. A child may run on
    /// another provider than its parent (`[subagents.llm.<key>]`), so the
    /// model id alone does not say who answered.
    #[tokio::test]
    async fn child_turn_record_carries_the_provider_envelope() {
        let data_dir = test_runtime_dir();
        let manager = test_manager(data_dir).expect("manager");
        manager
            .store
            .save_thread(&sample_thread("thr_parent"))
            .expect("parent thread");
        let factory = subagent_journal::RuntimeChildJournalFactory::new(Arc::clone(&manager.store));
        let mut descriptor = subagent_journal::descriptor_for_test(
            "agent_envelope",
            "thr_parent",
            ChildSessionMode::OneShot,
            "map the auth middleware",
        );
        descriptor.base_url = Some("https://api.moonshot.ai/v1".to_string());
        let journal = factory.open(descriptor).expect("child journal");
        journal.record(ChildSessionEvent::Started).await;

        let turn_id = manager
            .store
            .load_thread("agent_envelope")
            .expect("child thread")
            .latest_turn_id
            .expect("the child's turn");
        let record = manager.store.load_turn(&turn_id).expect("turn record");
        assert_eq!(
            record.base_url.as_deref(),
            Some("https://api.moonshot.ai/v1")
        );
    }

    /// A child session is a durable thread/turn/item record: its transcript
    /// replays through the same store the desktop bridge reads, the parent
    /// catalog finds it by lineage, and the parent transcript stays empty.
    #[tokio::test]
    async fn child_journal_persists_transcript_catalog_and_lineage() {
        let data_dir = test_runtime_dir();
        let manager = test_manager(data_dir).expect("manager");
        manager
            .store
            .save_thread(&sample_thread("thr_parent"))
            .expect("parent thread");

        let journal = open_child_journal(
            &manager,
            "agent_child1",
            "thr_parent",
            ChildSessionMode::Continuable,
        )
        .await;
        journal.record(ChildSessionEvent::Started).await;
        journal
            .record(ChildSessionEvent::UserMessage {
                text: "also check the docs".to_string(),
            })
            .await;
        journal
            .record(ChildSessionEvent::AssistantMessage {
                content: vec![
                    ContentBlock::Text {
                        text: "I found the middleware".to_string(),
                        cache_control: None,
                    },
                    ContentBlock::ToolUse {
                        id: "call_1".to_string(),
                        name: "read_file".to_string(),
                        input: json!({ "path": "src/auth.rs" }),
                        caller: None,
                    },
                ],
            })
            .await;
        journal
            .record(ChildSessionEvent::ToolStarted {
                id: "call_1".to_string(),
                name: "read_file".to_string(),
                input: json!({ "path": "src/auth.rs" }),
            })
            .await;
        journal
            .record(ChildSessionEvent::ApprovalRequested {
                id: "sub:agent_child1:0".to_string(),
                tool_name: "read_file".to_string(),
                path: PathBuf::from("/outside/notes.md"),
            })
            .await;
        journal
            .record(ChildSessionEvent::ApprovalDecided {
                id: "sub:agent_child1:0".to_string(),
                allowed: true,
            })
            .await;
        journal
            .record(ChildSessionEvent::ToolFinished {
                name: "read_file".to_string(),
                ok: true,
                content: "fn auth() {}".to_string(),
            })
            .await;
        journal
            .record(ChildSessionEvent::Usage(Usage {
                input_tokens: 11,
                output_tokens: 7,
                ..Usage::default()
            }))
            .await;
        journal
            .record(ChildSessionEvent::Finished {
                status: ChildSessionStatus::Completed,
                final_text: Some("I found the middleware".to_string()),
                usage: Usage {
                    input_tokens: 11,
                    output_tokens: 7,
                    ..Usage::default()
                },
            })
            .await;

        let detail = manager
            .get_thread_detail("agent_child1")
            .await
            .expect("child detail");
        assert_eq!(detail.thread.origin.as_deref(), Some("subagent"));
        assert_eq!(detail.thread.parent_id.as_deref(), Some("thr_parent"));
        assert_eq!(detail.thread.subagent_mode.as_deref(), Some("continuable"));
        assert_eq!(detail.thread.subagent_status.as_deref(), Some("completed"));
        assert_eq!(detail.thread.title.as_deref(), Some("test child"));
        assert_eq!(detail.turns.len(), 1);
        assert_eq!(detail.turns[0].status, RuntimeTurnStatus::Completed);
        assert!(detail.turns[0].usage.is_some());
        let kinds: Vec<TurnItemKind> = detail.items.iter().map(|item| item.kind).collect();
        assert!(kinds.contains(&TurnItemKind::UserMessage));
        assert!(kinds.contains(&TurnItemKind::AgentMessage));
        assert!(kinds.contains(&TurnItemKind::ToolCall));
        let tool = detail
            .items
            .iter()
            .find(|item| item.kind == TurnItemKind::ToolCall)
            .expect("tool item");
        assert_eq!(tool.status, TurnItemLifecycleStatus::Completed);
        assert_eq!(tool.detail.as_deref(), Some("fn auth() {}"));
        assert_eq!(
            tool.metadata
                .as_ref()
                .and_then(|metadata| metadata.pointer("/arguments/path"))
                .and_then(Value::as_str),
            Some("src/auth.rs")
        );

        // The parent's own transcript stays empty: only the child record
        // carries the conversation.
        let parent = manager
            .get_thread_detail("thr_parent")
            .await
            .expect("parent detail");
        assert!(parent.turns.is_empty());
        assert!(parent.items.is_empty());
        let listed = manager
            .list_threads(ThreadListFilter::ActiveOnly, None)
            .await
            .expect("thread list");
        assert_eq!(
            listed
                .iter()
                .map(|thread| thread.id.as_str())
                .collect::<Vec<_>>(),
            vec!["thr_parent"],
            "child sessions are reached through the catalog, not session/list"
        );

        let catalog = manager
            .subagent_catalog("thr_parent")
            .await
            .expect("catalog");
        assert_eq!(catalog.len(), 1);
        assert_eq!(catalog[0].id, "agent_child1");
        assert_eq!(catalog[0].mode, "continuable");
        assert_eq!(catalog[0].status, "completed");
        assert_eq!(catalog[0].usage.as_ref().map(|u| u.input_tokens), Some(11));

        // A grandchild belongs to its own parent's catalog, not the root's.
        let grandchild = open_child_journal(
            &manager,
            "agent_grand1",
            "agent_child1",
            ChildSessionMode::OneShot,
        )
        .await;
        grandchild.record(ChildSessionEvent::Started).await;
        grandchild
            .record(ChildSessionEvent::Finished {
                status: ChildSessionStatus::Completed,
                final_text: None,
                usage: Usage::default(),
            })
            .await;
        assert_eq!(
            manager
                .subagent_catalog("agent_child1")
                .await
                .expect("child catalog")
                .len(),
            1
        );
        assert_eq!(
            manager
                .subagent_catalog("thr_parent")
                .await
                .expect("root catalog")
                .len(),
            1
        );

        let events = manager
            .events_since("agent_child1", None)
            .expect("child events");
        let names: Vec<&str> = events.iter().map(|event| event.event.as_str()).collect();
        assert!(names.contains(&"subagent.descriptor"));
        assert!(names.contains(&"turn.started"));
        assert!(names.contains(&"item.started"));
        assert!(names.contains(&"item.completed"));
        assert!(names.contains(&"subagent.approval_requested"));
        assert!(names.contains(&"subagent.approval_decided"));
        assert!(names.contains(&"subagent.finished"));
        assert!(
            events.iter().any(|event| event.item_id.is_some()),
            "item events carry their item id for the follow mapper"
        );
        assert!(
            events.iter().all(|event| event.thread_id == "agent_child1"),
            "child events never land on the parent's stream"
        );
    }

    /// A child running when the process stops is read back mid-turn (items
    /// present, status running) and reopened as `interrupted` with its
    /// transcript intact — replacement semantics, never a resume.
    #[tokio::test]
    async fn restart_marks_a_running_child_interrupted_and_keeps_its_transcript() {
        let data_dir = test_runtime_dir();
        {
            let manager = test_manager(data_dir.clone()).expect("manager");
            manager
                .store
                .save_thread(&sample_thread("thr_parent"))
                .expect("parent thread");
            let journal = open_child_journal(
                &manager,
                "agent_running",
                "thr_parent",
                ChildSessionMode::Continuable,
            )
            .await;
            journal.record(ChildSessionEvent::Started).await;
            journal
                .record(ChildSessionEvent::AssistantMessage {
                    content: vec![ContentBlock::Text {
                        text: "halfway there".to_string(),
                        cache_control: None,
                    }],
                })
                .await;

            // Mid-turn reconnect: the durable record already serves the
            // running turn and its items.
            let detail = manager
                .get_thread_detail("agent_running")
                .await
                .expect("mid-turn detail");
            assert_eq!(detail.turns.len(), 1);
            assert_eq!(detail.turns[0].status, RuntimeTurnStatus::InProgress);
            assert!(
                detail
                    .items
                    .iter()
                    .any(|item| item.detail.as_deref() == Some("halfway there")),
                "the last settled assistant text is already readable"
            );
            let catalog = manager
                .subagent_catalog("thr_parent")
                .await
                .expect("running catalog");
            assert_eq!(catalog[0].status, "running");
            assert!(catalog[0].active.is_some());
        }

        // A fresh process opens the same store: recovery marks the open turn
        // and the child's status interrupted, keeping every item.
        let reopened = test_manager(data_dir).expect("reopened manager");
        let detail = reopened
            .get_thread_detail("agent_running")
            .await
            .expect("recovered detail");
        assert_eq!(detail.turns[0].status, RuntimeTurnStatus::Interrupted);
        assert_eq!(
            detail.thread.subagent_status.as_deref(),
            Some("interrupted")
        );
        assert!(
            detail
                .items
                .iter()
                .any(|item| item.detail.as_deref() == Some("halfway there")),
            "the transcript survives the restart"
        );
        let catalog = reopened
            .subagent_catalog("thr_parent")
            .await
            .expect("recovered catalog");
        assert_eq!(catalog[0].status, "interrupted");
        assert!(catalog[0].active.is_none());
    }

    /// One-shot children are read-only at the runtime boundary; a terminal
    /// child refuses continuation, and cancel stays an accepted no-op.
    #[tokio::test]
    async fn one_shot_and_terminal_children_refuse_continuation() {
        let data_dir = test_runtime_dir();
        let manager = test_manager(data_dir).expect("manager");
        manager
            .store
            .save_thread(&sample_thread("thr_parent"))
            .expect("parent thread");
        let one_shot = open_child_journal(
            &manager,
            "agent_one",
            "thr_parent",
            ChildSessionMode::OneShot,
        )
        .await;
        one_shot.record(ChildSessionEvent::Started).await;
        one_shot
            .record(ChildSessionEvent::Finished {
                status: ChildSessionStatus::Completed,
                final_text: Some("done".to_string()),
                usage: Usage::default(),
            })
            .await;

        let err = manager
            .send_subagent_input("agent_one", "keep going".to_string())
            .await
            .expect_err("one-shot child is read-only");
        assert!(err.to_string().contains("one-shot"), "{err}");
        manager
            .cancel_subagent("agent_one")
            .await
            .expect("terminal cancel is a no-op");
        let running_one_shot = open_child_journal(
            &manager,
            "agent_live_one",
            "thr_parent",
            ChildSessionMode::OneShot,
        )
        .await;
        running_one_shot.record(ChildSessionEvent::Started).await;
        let err = manager
            .cancel_subagent("agent_live_one")
            .await
            .expect_err("a running one-shot child is read-only");
        assert!(err.to_string().contains("one-shot"), "{err}");

        let continuable = open_child_journal(
            &manager,
            "agent_done",
            "thr_parent",
            ChildSessionMode::Continuable,
        )
        .await;
        continuable.record(ChildSessionEvent::Started).await;
        continuable
            .record(ChildSessionEvent::Finished {
                status: ChildSessionStatus::Completed,
                final_text: Some("done".to_string()),
                usage: Usage::default(),
            })
            .await;
        let err = manager
            .send_subagent_input("agent_done", "more".to_string())
            .await
            .expect_err("a terminal child is not resumable");
        assert!(err.to_string().contains("not running"), "{err}");

        // A running child with no loaded owner (evicted/restarted parent)
        // is closed by the cancel route rather than stranded.
        let running = open_child_journal(
            &manager,
            "agent_orphan",
            "thr_parent",
            ChildSessionMode::Continuable,
        )
        .await;
        running.record(ChildSessionEvent::Started).await;
        manager
            .cancel_subagent("agent_orphan")
            .await
            .expect("orphan cancel");
        let detail = manager
            .get_thread_detail("agent_orphan")
            .await
            .expect("orphan detail");
        assert_eq!(
            detail.thread.subagent_status.as_deref(),
            Some("interrupted")
        );
        assert_eq!(detail.turns[0].status, RuntimeTurnStatus::Interrupted);
    }

    // ---- coverage slice: pure helpers, store happy paths, and manager
    // surfaces reachable without a real engine (mock-engine or none). ----

    #[test]
    fn default_schema_version_accessor_tracks_the_constant() {
        assert_eq!(
            default_runtime_schema_version(),
            CURRENT_RUNTIME_SCHEMA_VERSION
        );
    }

    #[test]
    fn queued_item_turn_content_composes_text_appendix_or_placeholder() {
        let base = || QueuedItemRecord {
            schema_version: CURRENT_RUNTIME_SCHEMA_VERSION,
            id: "qitem_abcd1234".to_string(),
            text: String::new(),
            appendix: None,
            image_paths: Vec::new(),
            attachments_metadata: None,
            rpc_id: None,
            input_summary: "s".to_string(),
            created_at: Utc::now(),
        };
        let text_only = QueuedItemRecord {
            text: "hello".to_string(),
            ..base()
        };
        assert_eq!(text_only.turn_content(), "hello");
        let with_appendix = QueuedItemRecord {
            text: "hello".to_string(),
            appendix: Some("[file: a.png]".to_string()),
            ..base()
        };
        assert_eq!(with_appendix.turn_content(), "hello\n\n[file: a.png]");
        let appendix_only = QueuedItemRecord {
            appendix: Some("[file: a.png]".to_string()),
            ..base()
        };
        assert_eq!(appendix_only.turn_content(), "[file: a.png]");
        let empty_appendix = QueuedItemRecord {
            appendix: Some(String::new()),
            ..base()
        };
        assert_eq!(empty_appendix.turn_content(), "[image]");
        assert_eq!(base().turn_content(), "[image]");
    }

    #[test]
    fn provider_label_for_model_buckets_known_prefixes() {
        let cases = [
            ("deepseek-ai/deepseek-v4", "nvidia-nim"),
            ("deepseek-chat", "deepseek"),
            ("openai/gpt-5", "openrouter"),
            ("anthropic/claude-x", "openrouter"),
            ("qwen-max", "unknown"),
        ];
        for (model, label) in cases {
            assert_eq!(provider_label_for_model(model), label, "model {model}");
        }
    }

    #[test]
    fn store_round_trips_and_lists_threads_turns_items() -> Result<()> {
        let store = RuntimeThreadStore::open(test_runtime_dir())?;

        let thread_a = sample_thread("thr_alpha");
        let mut thread_b = sample_thread("thr_beta");
        thread_b.updated_at = Utc::now() + chrono::Duration::seconds(5);
        store.save_thread(&thread_a)?;
        store.save_thread(&thread_b)?;
        assert_eq!(store.load_thread("thr_alpha")?.id, "thr_alpha");

        let mut turn_a1 = sample_turn("thr_alpha", "turn_a1", RuntimeTurnStatus::Completed);
        turn_a1.created_at = Utc::now() - chrono::Duration::seconds(10);
        let turn_a2 = sample_turn("thr_alpha", "turn_a2", RuntimeTurnStatus::InProgress);
        let turn_b1 = sample_turn("thr_beta", "turn_b1", RuntimeTurnStatus::Completed);
        store.save_turn(&turn_a1)?;
        store.save_turn(&turn_a2)?;
        store.save_turn(&turn_b1)?;
        assert_eq!(store.load_turn("turn_a2")?.thread_id, "thr_alpha");

        let item_a1 = sample_item("turn_a1", "item_a1", TurnItemLifecycleStatus::Completed);
        let item_a2 = sample_item("turn_a2", "item_a2", TurnItemLifecycleStatus::Completed);
        let item_b1 = sample_item("turn_b1", "item_b1", TurnItemLifecycleStatus::Completed);
        store.save_item(&item_a1)?;
        store.save_item(&item_a2)?;
        store.save_item(&item_b1)?;
        assert_eq!(store.load_item("item_a1")?.turn_id, "turn_a1");

        // Listing: newest thread first, oldest turn first, items per turn.
        let threads = store.list_threads()?;
        assert_eq!(threads.len(), 2);
        assert_eq!(threads[0].id, "thr_beta", "sorted by updated_at desc");

        let alpha_turns = store.list_turns_for_thread("thr_alpha")?;
        assert_eq!(alpha_turns.len(), 2);
        assert_eq!(alpha_turns[0].id, "turn_a1", "oldest first");

        let grouped = store.turns_by_thread()?;
        assert_eq!(grouped.len(), 2);
        assert_eq!(grouped["thr_beta"].len(), 1);

        let a1_items = store.list_items_for_turn("turn_a1")?;
        assert_eq!(a1_items.len(), 1);
        assert_eq!(a1_items[0].id, "item_a1");
        Ok(())
    }

    fn goal_tool_item(
        turn_id: &str,
        item_id: &str,
        status: TurnItemLifecycleStatus,
        summary: &str,
    ) -> TurnItemRecord {
        let mut item = sample_item(turn_id, item_id, status);
        item.summary = summary.to_string();
        item.detail = Some(json!({ "objective": "ship", "status": "active" }).to_string());
        item
    }

    #[test]
    fn store_goal_items_keeps_completed_goal_items_of_the_thread() -> Result<()> {
        let store = RuntimeThreadStore::open(test_runtime_dir())?;
        store.save_thread(&sample_thread("thr_goals"))?;
        store.save_turn(&sample_turn(
            "thr_goals",
            "turn_g1",
            RuntimeTurnStatus::Completed,
        ))?;
        // A turn owned by another thread: its goal items must not leak in.
        store.save_thread(&sample_thread("thr_other"))?;
        store.save_turn(&sample_turn(
            "thr_other",
            "turn_g9",
            RuntimeTurnStatus::Completed,
        ))?;

        store.save_item(&goal_tool_item(
            "turn_g1",
            "item_g1",
            TurnItemLifecycleStatus::Completed,
            "create_goal: ship it",
        ))?;
        store.save_item(&goal_tool_item(
            "turn_g1",
            "item_g2",
            TurnItemLifecycleStatus::Completed,
            "update_goal: still shipping",
        ))?;
        store.save_item(&goal_tool_item(
            "turn_g1",
            "item_g3",
            TurnItemLifecycleStatus::InProgress,
            "create_goal: in flight",
        ))?;
        store.save_item(&goal_tool_item(
            "turn_g1",
            "item_g4",
            TurnItemLifecycleStatus::Completed,
            "exec_shell: unrelated",
        ))?;
        store.save_item(&goal_tool_item(
            "turn_g9",
            "item_g5",
            TurnItemLifecycleStatus::Completed,
            "create_goal: other thread",
        ))?;

        let goals = store.goal_items_for_thread("thr_goals")?;
        assert_eq!(
            goals
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            vec!["item_g1", "item_g2"],
            "only this thread's completed create/update_goal items, oldest first"
        );

        // A thread with no turns short-circuits without scanning items.
        store.save_thread(&sample_thread("thr_goalless"))?;
        assert!(store.goal_items_for_thread("thr_goalless")?.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn store_events_append_replay_and_seq_filtering() -> Result<()> {
        let store = Arc::new(RuntimeThreadStore::open(test_runtime_dir())?);
        store.save_thread(&sample_thread("thr_events"))?;

        let first = store
            .append_event(
                "thr_events",
                Some("turn_e1"),
                Some("item_e1"),
                "turn.started",
                json!({ "n": 1 }),
            )
            .await?;
        assert_eq!(first.seq, 1);
        store
            .append_event(
                "thr_events",
                None,
                None,
                "thread.resumed",
                json!({ "n": 2 }),
            )
            .await?;
        store
            .append_event(
                "thr_events",
                None,
                None,
                "turn.completed",
                json!({ "n": 3 }),
            )
            .await?;
        assert_eq!(store.current_seq(), 3);

        let all = store.events_since("thr_events", None)?;
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].event, "turn.started");
        assert_eq!(all[0].turn_id.as_deref(), Some("turn_e1"));
        assert_eq!(all[0].item_id.as_deref(), Some("item_e1"));

        let tail = store.events_since("thr_events", Some(1))?;
        assert_eq!(tail.len(), 2);
        assert_eq!(tail[0].event, "thread.resumed");

        let missing = store.events_since("thr_never", None)?;
        assert!(missing.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn appending_after_a_torn_tail_repairs_the_stream() -> Result<()> {
        let store = Arc::new(RuntimeThreadStore::open(test_runtime_dir())?);
        store.save_thread(&sample_thread("thr_torn"))?;
        store
            .append_event("thr_torn", None, None, "first", json!({}))
            .await?;

        // Simulate a crash mid-write: bytes without the closing newline.
        let path = store.events_path("thr_torn")?;
        let mut torn = fs::read_to_string(&path)?;
        torn.push_str("{\"seq\":2,\"event\":\"half-writ");
        fs::write(&path, torn)?;

        store
            .append_event("thr_torn", None, None, "second", json!({}))
            .await?;
        let events = store.events_since("thr_torn", None)?;
        assert_eq!(
            events.len(),
            2,
            "the torn fragment is dropped, complete lines stay"
        );
        assert_eq!(events[1].event, "second");
        Ok(())
    }

    #[test]
    fn drop_torn_event_tail_cuts_only_the_unterminated_line() -> Result<()> {
        let dir = test_runtime_dir();
        fs::create_dir_all(&dir)?;
        let path = dir.join("events.jsonl");

        // A missing file surfaces loudly.
        assert!(drop_torn_event_tail(&path).is_err());

        fs::write(&path, "")?;
        drop_torn_event_tail(&path)?;
        assert_eq!(fs::read_to_string(&path)?, "");

        fs::write(&path, "{\"a\":1}\n{\"b\":2}\n")?;
        drop_torn_event_tail(&path)?;
        assert_eq!(fs::read_to_string(&path)?, "{\"a\":1}\n{\"b\":2}\n");

        fs::write(&path, "{\"a\":1}\n{\"b\":2")?;
        drop_torn_event_tail(&path)?;
        assert_eq!(fs::read_to_string(&path)?, "{\"a\":1}\n");

        fs::write(&path, "no newline at all")?;
        drop_torn_event_tail(&path)?;
        assert_eq!(fs::read_to_string(&path)?, "");
        Ok(())
    }

    #[tokio::test]
    async fn aggregate_usage_buckets_and_filters_by_time_range() -> Result<()> {
        let manager = test_manager(test_runtime_dir())?;
        let mut alpha = sample_thread("thr_usage_a");
        alpha.model = "deepseek-chat".to_string();
        let mut beta = sample_thread("thr_usage_b");
        beta.model = "openai/gpt-5".to_string();
        manager.store.save_thread(&alpha)?;
        manager.store.save_thread(&beta)?;

        let mut old = sample_turn("thr_usage_a", "turn_u1", RuntimeTurnStatus::Completed);
        old.created_at = Utc::now() - chrono::Duration::days(3);
        old.usage = Some(Usage {
            input_tokens: 10,
            output_tokens: 5,
            ..Usage::default()
        });
        let mut recent_a = sample_turn("thr_usage_a", "turn_u2", RuntimeTurnStatus::Completed);
        recent_a.usage = Some(Usage {
            input_tokens: 100,
            output_tokens: 50,
            prompt_cache_hit_tokens: Some(20),
            ..Usage::default()
        });
        let mut recent_b = sample_turn("thr_usage_b", "turn_u3", RuntimeTurnStatus::Completed);
        recent_b.usage = Some(Usage {
            input_tokens: 7,
            output_tokens: 3,
            ..Usage::default()
        });
        // A turn without usage contributes nothing.
        manager.store.save_turn(&sample_turn(
            "thr_usage_a",
            "turn_u0",
            RuntimeTurnStatus::Completed,
        ))?;
        manager.store.save_turn(&old)?;
        manager.store.save_turn(&recent_a)?;
        manager.store.save_turn(&recent_b)?;

        let all = manager
            .aggregate_usage(None, None, UsageGroupBy::Provider)
            .await?;
        assert_eq!(all.totals.turns, 3);
        assert_eq!(all.totals.input_tokens, 117);
        assert_eq!(all.totals.cached_tokens, 20);
        let keys: Vec<&str> = all.buckets.iter().map(|b| b.key.as_str()).collect();
        assert_eq!(
            keys,
            vec!["deepseek", "openrouter"],
            "buckets sorted by key"
        );
        assert_eq!(all.buckets[0].turns, 2, "alpha's two usage turns");
        assert_eq!(all.buckets[1].input_tokens, 7);

        let window = manager
            .aggregate_usage(
                Some(Utc::now() - chrono::Duration::days(1)),
                None,
                UsageGroupBy::Day,
            )
            .await?;
        assert_eq!(window.totals.turns, 2, "the three-day-old turn is outside");
        assert_eq!(window.group_by, "day");

        let by_thread = manager
            .aggregate_usage(None, None, UsageGroupBy::Thread)
            .await?;
        assert_eq!(by_thread.buckets.len(), 2);
        let by_model = manager
            .aggregate_usage(None, None, UsageGroupBy::Model)
            .await?;
        assert_eq!(by_model.group_by, "model");
        assert_eq!(by_model.buckets.len(), 2);
        Ok(())
    }

    #[tokio::test]
    async fn subagent_catalog_summarizes_direct_children_in_creation_order() -> Result<()> {
        let manager = test_manager(test_runtime_dir())?;
        manager
            .store
            .save_thread(&sample_thread("thr_catalog_parent"))?;

        assert!(
            manager
                .subagent_catalog("thr_catalog_parent")
                .await?
                .is_empty(),
            "no children yet"
        );

        let mut child_a = sample_thread("thr_child_a");
        child_a.origin = Some("subagent".to_string());
        child_a.parent_id = Some("thr_catalog_parent".to_string());
        let mut child_b = sample_thread("thr_child_b");
        child_b.origin = Some("subagent".to_string());
        child_b.parent_id = Some("thr_catalog_parent".to_string());
        child_b.title = Some("Reviewer".to_string());
        child_b.agent_type = Some("review".to_string());
        child_b.spawn_depth = Some(2);
        child_b.subagent_mode = Some("one-shot".to_string());
        child_b.subagent_status = Some("completed".to_string());
        // An unrelated subagent child of another parent must not appear.
        let mut stranger = sample_thread("thr_stranger");
        stranger.origin = Some("subagent".to_string());
        stranger.parent_id = Some("thr_other_parent".to_string());
        manager.store.save_thread(&child_a)?;
        manager.store.save_thread(&child_b)?;
        manager.store.save_thread(&stranger)?;

        let mut running = sample_turn("thr_child_a", "turn_c1", RuntimeTurnStatus::InProgress);
        running.usage = Some(Usage {
            input_tokens: 11,
            output_tokens: 4,
            ..Usage::default()
        });
        let mut done = sample_turn("thr_child_b", "turn_c2", RuntimeTurnStatus::Completed);
        done.usage = Some(Usage {
            input_tokens: 6,
            output_tokens: 2,
            ..Usage::default()
        });
        manager.store.save_turn(&running)?;
        manager.store.save_turn(&done)?;

        let catalog = manager.subagent_catalog("thr_catalog_parent").await?;
        assert_eq!(catalog.len(), 2);
        assert_eq!(catalog[0].id, "thr_child_a", "creation order");
        assert_eq!(catalog[0].name, "thr_child_a", "no title falls back to id");
        assert_eq!(catalog[0].agent_type, "general");
        assert_eq!(catalog[0].depth, 1);
        assert!(
            catalog[0].active.is_some(),
            "in-progress turn reports activity"
        );
        assert!(!catalog[0].last_turn_completed);
        assert_eq!(
            catalog[0].usage.as_ref().map(|usage| usage.input_tokens),
            Some(11)
        );
        assert_eq!(catalog[1].name, "Reviewer");
        assert_eq!(catalog[1].depth, 2);
        assert_eq!(catalog[1].mode, "one-shot");
        assert_eq!(catalog[1].status, "completed");
        assert_eq!(
            catalog[1].usage.as_ref().map(|usage| usage.input_tokens),
            Some(6)
        );
        assert!(catalog[1].last_turn_completed);
        assert!(catalog[1].active.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn shutdown_flag_and_pending_approval_lifecycle() {
        let manager = test_manager(test_runtime_dir()).unwrap();
        assert!(!manager.is_shutdown());

        let rx = manager.register_pending_approval_for_test("appr_1");
        assert_eq!(manager.pending_approvals_count(), 1);
        assert!(!manager.deliver_external_approval(
            "appr_missing",
            ExternalApprovalDecision::Allow { remember: false }
        ));
        assert!(manager.deliver_external_approval(
            "appr_1",
            ExternalApprovalDecision::Deny { remember: true }
        ));
        assert_eq!(
            manager.pending_approvals_count(),
            0,
            "a delivered decision retires the entry"
        );
        assert_eq!(
            rx.await,
            Ok(ExternalApprovalDecision::Deny { remember: true })
        );

        // cancel_pending_approval drops the waiter without a decision.
        let _rx2 = manager.register_pending_approval_for_test("appr_2");
        manager.cancel_pending_approval("appr_2");
        assert_eq!(manager.pending_approvals_count(), 0);

        // Shutdown flips the flag and clears parked approvals.
        let _rx3 = manager.register_pending_approval_for_test("appr_3");
        manager.shutdown();
        assert!(manager.is_shutdown());
        assert_eq!(manager.pending_approvals_count(), 0);
    }

    #[tokio::test]
    async fn cancel_user_input_routes_through_the_loaded_engine() -> Result<()> {
        let _home = ScratchHome::mount();
        let manager = test_manager(test_runtime_dir())?;
        let thread = attachment_thread(&manager).await?;
        let _harness = install_mock_engine(&manager, &thread.id).await;

        // Unknown thread refuses before touching any engine.
        let err = manager
            .cancel_user_input("thr_missing", "in_1")
            .await
            .expect_err("unknown thread");
        assert!(err.to_string().contains("not found"), "{err}");

        // The mock engine's user-input mailbox is closed, so the cancel is
        // reported as dropped — the call still routed through the engine.
        let err = manager
            .cancel_user_input(&thread.id, "in_1")
            .await
            .expect_err("closed mailbox");
        assert!(
            err.to_string().contains("user-input mailbox closed"),
            "{err}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn workflow_run_recorder_journals_lifecycle_events() -> Result<()> {
        use codesmith_agent_runtime::workflow::WorkflowRunEvent;

        let manager = test_manager(test_runtime_dir())?;
        let thread = sample_thread("thr_wf");
        manager.store.save_thread(&thread)?;
        let recorder =
            RuntimeThreadManager::workflow_run_recorder(manager.store.clone(), thread.id.clone());

        recorder.record(WorkflowRunEvent::RunStart {
            run_id: "run1".to_string(),
            name: "cov".to_string(),
        });
        recorder.record(WorkflowRunEvent::AgentStart {
            run_id: "run1".to_string(),
            seq: 1,
            label: "l".to_string(),
            phase: Some("plan".to_string()),
            child_id: "c1".to_string(),
        });
        recorder.record(WorkflowRunEvent::AgentStart {
            run_id: "run1".to_string(),
            seq: 2,
            label: "l2".to_string(),
            phase: None,
            child_id: "c2".to_string(),
        });
        recorder.record(WorkflowRunEvent::AgentEnd {
            run_id: "run1".to_string(),
            seq: 1,
            outcome: "completed",
        });
        recorder.record(WorkflowRunEvent::RunEnd {
            run_id: "run1".to_string(),
            stop_reason: "done",
        });

        // The consumer task appends asynchronously; poll for the tail.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let events = manager.events_since(&thread.id, None)?;
            if events
                .iter()
                .any(|event| event.event == "workflow.run_ended")
            {
                assert_eq!(events.len(), 5, "every lifecycle step journaled");
                let started = &events[1];
                assert_eq!(started.payload["phase"], "plan", "phase rides the payload");
                assert!(
                    events[2].payload.get("phase").is_none(),
                    "absent phase is omitted, not null"
                );
                return Ok(());
            }
            if Instant::now() >= deadline {
                bail!("workflow events never landed in the store");
            }
            sleep(Duration::from_millis(20)).await;
        }
    }

    #[tokio::test]
    async fn resume_queued_on_watch_drains_a_restored_queue() -> Result<()> {
        let _home = ScratchHome::mount();
        let manager = test_manager(test_runtime_dir())?;
        let thread = attachment_thread(&manager).await?;

        // A restored queue (post-restart) parked on the thread record.
        let mut stored = manager.get_thread(&thread.id).await?;
        stored.queue.push(QueuedItemRecord {
            schema_version: CURRENT_RUNTIME_SCHEMA_VERSION,
            id: "qitem_restored".to_string(),
            text: "queued while away".to_string(),
            appendix: None,
            image_paths: Vec::new(),
            attachments_metadata: None,
            rpc_id: None,
            input_summary: "queued while away".to_string(),
            created_at: Utc::now(),
        });
        manager.store.save_thread(&stored)?;

        // An empty-queue thread is a no-op.
        let other = attachment_thread(&manager).await?;
        manager.resume_queued_on_watch(&other.id).await?;

        let harness = install_mock_engine(&manager, &thread.id).await;
        let mut rx_op = harness.rx_op;
        manager.resume_queued_on_watch(&thread.id).await?;

        match rx_op.recv().await {
            Some(Op::SendMessage { content, .. }) => assert_eq!(content, "queued while away"),
            other => panic!("expected the queued item to start a turn, got {other:?}"),
        }
        let turn_id = {
            let active = manager.active.lock().await;
            active
                .engines
                .get(&thread.id)
                .and_then(|state| state.active_turn.as_ref().map(|turn| turn.turn_id.clone()))
                .expect("queue drain claimed the turn")
        };

        // Id-guarded release: a stale id leaves the claim, the matching one clears it.
        manager.release_claim(&thread.id, "turn_stale").await;
        {
            let active = manager.active.lock().await;
            assert!(
                active.engines[&thread.id].active_turn.is_some(),
                "stale id leaves the claim"
            );
        }
        manager.release_claim(&thread.id, &turn_id).await;
        {
            let active = manager.active.lock().await;
            assert!(
                active.engines[&thread.id].active_turn.is_none(),
                "matching id releases"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn steer_turn_refuses_unloaded_threads_and_idle_turns() -> Result<()> {
        let _home = ScratchHome::mount();
        let manager = test_manager(test_runtime_dir())?;
        let thread = attachment_thread(&manager).await?;

        let err = manager
            .steer_turn(
                "thr_missing",
                "turn_x",
                SteerTurnRequest {
                    prompt: "redirect".to_string(),
                    attachments: Vec::new(),
                    rpc_id: None,
                },
            )
            .await
            .expect_err("no engine");
        assert!(err.to_string().contains("not loaded"), "{err}");

        let _harness = install_mock_engine(&manager, &thread.id).await;
        let err = manager
            .steer_turn(
                &thread.id,
                "turn_x",
                SteerTurnRequest {
                    prompt: "redirect".to_string(),
                    attachments: Vec::new(),
                    rpc_id: None,
                },
            )
            .await
            .expect_err("no active turn");
        assert!(err.to_string().contains("No active turn"), "{err}");

        let err = manager
            .steer_turn(
                &thread.id,
                "turn_x",
                SteerTurnRequest {
                    prompt: "   ".to_string(),
                    attachments: Vec::new(),
                    rpc_id: None,
                },
            )
            .await
            .expect_err("empty prompt");
        assert!(err.to_string().contains("prompt is required"), "{err}");
        Ok(())
    }

    #[tokio::test]
    async fn goal_peek_and_goal_actions_drive_the_shared_state() -> Result<()> {
        let _home = ScratchHome::mount();
        let manager = test_manager(test_runtime_dir())?;
        let thread = attachment_thread(&manager).await?;
        let _harness = install_mock_engine(&manager, &thread.id).await;

        // Not loaded: viewing must not spawn an engine.
        let parked = attachment_thread(&manager).await?;
        assert_eq!(manager.goal_peek(&parked.id).await?, (false, None));

        let (loaded, view) = manager.goal_peek(&thread.id).await?;
        assert!(loaded);
        assert_eq!(view, None, "a fresh engine has no goal");

        let err = manager
            .apply_goal_action(&thread.id, GoalAction::Pause)
            .await
            .expect_err("nothing to pause");
        assert!(err.to_string().contains("no active goal"), "{err}");

        let view = manager
            .apply_goal_action(
                &thread.id,
                GoalAction::Edit {
                    objective: "ship coverage".to_string(),
                    token_budget: Some(4096),
                },
            )
            .await?
            .expect("edited goal renders a view");
        assert_eq!(view["objective"], "ship coverage");
        assert_eq!(view["token_budget"], 4096);

        manager
            .apply_goal_action(&thread.id, GoalAction::Pause)
            .await?;
        manager
            .apply_goal_action(&thread.id, GoalAction::Resume)
            .await?;
        let cleared = manager
            .apply_goal_action(&thread.id, GoalAction::Clear)
            .await?;
        assert!(cleared.is_none(), "cleared goal has no view");
        assert_eq!(manager.goal_peek(&thread.id).await?, (true, None));

        let err = manager
            .apply_goal_action(
                &thread.id,
                GoalAction::Edit {
                    objective: "   ".to_string(),
                    token_budget: None,
                },
            )
            .await
            .expect_err("blank objective");
        assert!(err.to_string().contains("cannot be empty"), "{err}");
        Ok(())
    }

    #[tokio::test]
    async fn subagent_apis_collects_loaded_engines() -> Result<()> {
        let _home = ScratchHome::mount();
        let manager = test_manager(test_runtime_dir())?;
        let thread = attachment_thread(&manager).await?;
        assert!(manager.subagent_apis().await.is_empty());
        let _harness = install_mock_engine(&manager, &thread.id).await;
        assert_eq!(manager.subagent_apis().await.len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn resume_with_agent_rebind_returns_hints_from_the_event_log() -> Result<()> {
        let _home = ScratchHome::mount();
        let manager = test_manager(test_runtime_dir())?;
        let thread = attachment_thread(&manager).await?;
        manager
            .store
            .append_event(
                &thread.id,
                None,
                None,
                "agent.spawned",
                json!({ "agent_id": "ag1" }),
            )
            .await?;
        manager
            .store
            .append_event(
                &thread.id,
                None,
                None,
                "agent.progress",
                json!({ "agent_id": "ag1" }),
            )
            .await?;
        manager
            .store
            .append_event(
                &thread.id,
                None,
                None,
                "agent.completed",
                json!({ "agent_id": "ag2" }),
            )
            .await?;
        let _harness = install_mock_engine(&manager, &thread.id).await;

        let (resumed, hints) = manager.resume_thread_with_agent_rebind(&thread.id).await?;
        assert_eq!(resumed.id, thread.id);
        assert_eq!(hints.len(), 2, "one hint per distinct agent_id");
        assert_eq!(
            hints
                .iter()
                .map(|hint| hint.agent_id.as_str())
                .collect::<Vec<_>>(),
            vec!["ag1", "ag2"]
        );
        Ok(())
    }
}
