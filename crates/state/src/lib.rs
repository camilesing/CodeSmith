//! Persistent state management for conversation threads, messages, and jobs.
//!
//! The [`StateStore`] is the primary entry point, backed by a SQLite
//! database. It provides CRUD operations for:
//!
//! - **Threads** — conversation metadata and archival.
//! - **Messages** — append-only message storage with tree-structured branching.
//! - **Checkpoints** — named state snapshots for restoring conversation progress.
//! - **Jobs** — background task tracking with status and progress.
//! - **Dynamic tools** — per-thread tool registrations.
//! - **Available models** — the per-provider model catalog the desktop Models
//!   page edits and the preset center's model picker lists (v3).
//! - **Session catalog** — one row per saved session file (v4): the
//!   `SessionMetadata` a listing surface reads, cached as the snapshot last
//!   wrote it. Derived like the workspace index — the files stay
//!   authoritative, `codesmith update-inner` rebuilds it ahead of time, and a
//!   listing whose files have changed rebuilds it on the spot
//!   (`cli/src/session_catalog.rs`).
//! - **Workspace models** — one row per workspace directory (v0.14.0, the
//!   first step named by product version — see [`SCHEMA_VERSION`]): the
//!   per-workspace main/worker model preference the desktop's workspace
//!   Preferences dialog and the CLI's `/space-main-model` write, keyed by
//!   canonical path; the runtime reads it when a thread takes its models
//!   and the REPL at startup.
//!
//! # Table roles
//!
//! One database, three kinds of table — the difference is what deleting the
//! rows costs:
//!
//! - **Derived** — a cache over files that stay authoritative: nothing is
//!   lost by dropping the rows, and a listing rebuilds them when it finds
//!   them absent or stale. `workspace_index` + `workspace_recent_session`
//!   (the desktop hot-list index, rebuilt by the runtime API's next
//!   `/v1/threads/summary`) and `session_catalog` (the saved-session listing
//!   cache, rebuilt by the next `sessions list` / `/sessions` / ACP
//!   `session/list`, or ahead of time by `codesmith update-inner`).
//! - **Authored, not to be lost** — a user or the runtime wrote them and no
//!   file regenerates them: `available_models` (the desktop Models page's
//!   catalog, which `main_model` resolution reads), `workspace_models` (the
//!   per-workspace model preferences) and `jobs` (the app-server's resumable
//!   background jobs). Losing the database loses
//!   them; a backup of `~/.codesmith` keeps them.
//! - **The app-server's own records** — `threads`, `messages`,
//!   `thread_dynamic_tools` and `checkpoints` (the latter three cascade with
//!   their thread): written by `codesmith-core`'s `ThreadManager`, which only
//!   `codesmith app-server` drives — thread metadata, the history items a
//!   client passes on spawn/resume/fork, user prompts; `handle_prompt` calls
//!   no model, so no assistant output is ever stored. No transcript path
//!   reads them (the REPL resumes from `SavedSession` files and the journal;
//!   runtime-API threads write session snapshots). They are not derived from
//!   anything either — the app-server keeps no other copy, so nothing can
//!   rebuild them; whether that surface should persist through the
//!   `SessionStore` seam instead is recorded in `docs/ISSUES.md`
//!   ("Persistence pain points").
//!
//! Recording-layer role (one of four layers; each owning module states its
//! role): this store is a **query index** for the app-server and background
//! surfaces (thread listing, message-history queries). It is not the REPL's
//! resume source (that path loads a `SavedSession` file and rebuilds
//! projections from the transcript), and it is not the authoritative record
//! of any conversation (that is the transcript/event stream in its owning
//! modules). What it holds that is not derived is small and not a
//! transcript: the model catalog and the job records above.
//!
//! Retired 2026-10 (zero consumers repo-wide, verified by grep before
//! removal): the `threads.rollout_path` write — every production writer
//! passed `None` — and the `session_index.jsonl` sidecar, appended on every
//! upsert but never read. The SQLite column stays in the schema for on-disk
//! stability (old databases keep it; nothing reads or writes it).
//!
//! Known limitation of the available-models catalog: the store persists
//! rows and nothing more — it does not check that a `provider` names a route
//! the runtime can serve (that is the API layer's judgement, which knows the
//! provider registry and config.toml), and "the first row is the provider's
//! default model" is a convention the readers honour, not a constraint the
//! table can express.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use anyhow::{Context, Result};
use chrono::Utc;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Lifecycle status of a conversation thread.
///
/// Serialized as lowercase snake_case strings (e.g. `"running"`, `"archived"`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ThreadStatus {
    /// Thread is actively being worked on.
    Running,
    /// Thread exists but has no active work in progress.
    Idle,
    /// Thread has finished its task successfully.
    Completed,
    /// Thread encountered an unrecoverable error.
    Failed,
    /// Thread has been temporarily paused by the user.
    Paused,
    /// Thread has been archived and is hidden from default listings.
    Archived,
}

/// Indicates how a session was initiated.
///
/// Serialized as lowercase snake_case strings.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SessionSource {
    /// Started by a user interacting with the CLI.
    Interactive,
    /// Resumed from a previously persisted session.
    Resume,
    /// Created by forking an existing conversation at a specific message.
    Fork,
    /// Initiated programmatically via the API.
    Api,
    /// Source is unknown or unspecified.
    Unknown,
}

/// Metadata for a persisted conversation thread.
///
/// Each thread represents a single conversation session and stores its
/// configuration, git context, and current status.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ThreadMetadata {
    /// Unique identifier for this thread.
    pub id: String,
    /// Short preview or summary of the thread content.
    pub preview: String,
    /// Whether this thread is ephemeral (not persisted long-term).
    pub ephemeral: bool,
    /// Identifier of the model provider used for this thread (e.g. `"openai"`).
    pub model_provider: String,
    /// Unix timestamp (seconds) when the thread was created.
    pub created_at: i64,
    /// Unix timestamp (seconds) of the most recent update to the thread.
    pub updated_at: i64,
    /// Current lifecycle status of the thread.
    pub status: ThreadStatus,
    /// Optional filesystem path associated with the thread working context.
    pub path: Option<PathBuf>,
    /// Working directory that was active when the thread was created.
    pub cwd: PathBuf,
    /// Version of the CLI that created this thread.
    pub cli_version: String,
    /// How this session was initiated.
    pub source: SessionSource,
    /// User-assigned display name for the thread.
    pub name: Option<String>,
    /// Serialized sandbox policy applied to this thread, if any.
    pub sandbox_policy: Option<String>,
    /// Approval mode configured for tool calls in this thread.
    pub approval_mode: Option<String>,
    /// Whether the thread has been archived.
    pub archived: bool,
    /// Unix timestamp (seconds) when the thread was archived, or `None` if not archived.
    pub archived_at: Option<i64>,
    /// Git commit SHA of the working tree when the thread was created.
    pub git_sha: Option<String>,
    /// Git branch checked out when the thread was created.
    pub git_branch: Option<String>,
    /// URL of the git remote origin, if available.
    pub git_origin_url: Option<String>,
    /// Memory mode configured for this thread (e.g. `"local"`, `"remote"`).
    pub memory_mode: Option<String>,
    /// ID of the current leaf message in the conversation tree.
    pub current_leaf_id: Option<i64>,
}

/// A dynamically registered tool associated with a thread.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DynamicToolRecord {
    /// Ordinal position of this tool in the thread tool list.
    pub position: i64,
    /// Unique name identifying the tool.
    pub name: String,
    /// Human-readable description of what the tool does.
    pub description: Option<String>,
    /// JSON Schema describing the tool input parameters.
    pub input_schema: Value,
}

/// A single message entry in a conversation thread.
///
/// Messages form a tree structure via [`parent_entry_id`](Self::parent_entry_id),
/// enabling conversation branching and forking.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MessageRecord {
    /// Auto-incremented unique identifier for this message.
    pub id: i64,
    /// ID of the thread this message belongs to.
    pub thread_id: String,
    /// Role of the message sender (e.g. `"user"`, `"assistant"`, `"system"`).
    pub role: String,
    /// Text content of the message.
    pub content: String,
    /// Optional structured item payload (tool calls, tool results, etc.).
    pub item: Option<Value>,
    /// Unix timestamp (seconds) when the message was created.
    pub created_at: i64,
    /// ID of the parent message, forming a tree structure. `None` for root messages.
    pub parent_entry_id: Option<i64>,
}

/// A named checkpoint capturing the state of a thread at a point in time.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckpointRecord {
    /// ID of the thread this checkpoint belongs to.
    pub thread_id: String,
    /// Unique identifier for this checkpoint within its thread.
    pub checkpoint_id: String,
    /// Serialized state snapshot stored as a JSON value.
    pub state: Value,
    /// Unix timestamp (seconds) when the checkpoint was created or last updated.
    pub created_at: i64,
}

/// Status of a background job.
///
/// Serialized as lowercase snake_case strings.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum JobStateStatus {
    /// Job is waiting to be executed.
    Queued,
    /// Job is currently executing.
    Running,
    /// Job is temporarily paused and may resume later.
    Paused,
    /// Job has finished successfully.
    Completed,
    /// Job has failed with an error.
    Failed,
    /// Job was cancelled before completion.
    Cancelled,
}

/// Persisted state of a background job.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobStateRecord {
    /// Unique identifier for the job.
    pub id: String,
    /// Human-readable name describing the job.
    pub name: String,
    /// Current lifecycle status of the job.
    pub status: JobStateStatus,
    /// Completion progress as a percentage (0--100), if available.
    pub progress: Option<u8>,
    /// Optional detail message providing additional status information.
    pub detail: Option<String>,
    /// Unix timestamp (seconds) when the job was created.
    pub created_at: i64,
    /// Unix timestamp (seconds) of the most recent status update.
    pub updated_at: i64,
}

/// One model a provider route serves, as the desktop Models page catalogs
/// it. `(provider, model_id)` is the identity; `position` orders the rows
/// within a provider, and the first row is the route's default model by
/// convention (the runtime's `main_model` resolution and the preset center
/// both read it that way).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AvailableModel {
    /// Route id: a builtin provider slug or a `[[providers.custom]]` id.
    pub provider: String,
    /// Model id as the route's endpoint names it (sent verbatim).
    pub model_id: String,
    /// Presentation name for pickers; the request payload keeps `model_id`.
    pub display_name: Option<String>,
    /// Tokens the endpoint accepts, when configured; feeds capacity
    /// preflight the way a `[providers.<route>] context_window` does.
    pub context_window: Option<i64>,
    /// Whether the model accepts image input.
    pub vision: bool,
    /// List order within the provider, `0` first.
    pub position: i64,
    /// Unix timestamp (seconds) of the write that last touched the row.
    pub updated_at: i64,
}

/// The schema's version: the product version that introduced its latest
/// change, in SQLite's own version-number encoding (`X*1_000_000 + Y*1_000 +
/// Z`, the formula behind `SQLITE_VERSION_NUMBER`) — `0.14.0` reads as
/// `14_000`. `PRAGMA user_version` has to be an integer; this keeps it
/// readable as a release, and the next schema change moves it to the release
/// that ships it (`14_001` for 0.14.1, `15_000` for 0.15.0), never merely
/// "+1". The steps before it keep their plain counters (1–4).
pub const SCHEMA_VERSION: u32 = schema_version_number(0, 14, 0);

/// SQLite's version-number formula: `X*1_000_000 + Y*1_000 + Z`.
#[must_use]
pub const fn schema_version_number(major: u32, minor: u32, patch: u32) -> u32 {
    major * 1_000_000 + minor * 1_000 + patch
}

/// One workspace directory's model preference, as the desktop's workspace
/// Preferences dialog and the CLI's `/space-main-model` /
/// `/space-assistant-model` author it. `workspace` is the directory's
/// canonical absolute path (the key); each model is `None` when the
/// workspace follows the global config for it. A row with both `None` is
/// never stored — it is removed instead.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspaceModel {
    /// Canonical absolute path of the workspace directory.
    pub workspace: String,
    /// The model the workspace's sessions run on; `None` follows `main_model`.
    pub main_model: Option<String>,
    /// The model its executing sub-agents run on; `None` follows
    /// `[subagents] worker_model`.
    pub worker_model: Option<String>,
    /// Unix timestamp (seconds) of the write that last touched the row.
    pub updated_at: i64,
}

/// Filters for listing conversation threads.
#[derive(Debug, Clone)]
pub struct ThreadListFilters {
    /// Whether to include archived threads in the results.
    pub include_archived: bool,
    /// Maximum number of threads to return. Defaults to 50.
    pub limit: Option<usize>,
}

impl Default for ThreadListFilters {
    fn default() -> Self {
        Self {
            include_archived: false,
            limit: Some(50),
        }
    }
}

/// Persistent storage for conversation threads, messages, checkpoints, and jobs.
///
/// Backed by a SQLite database. The database schema is automatically
/// initialized and migrated on [`open`](Self::open).
///
/// One long-lived connection behind a mutex, like `codesmith-index`'s
/// `IndexStore`: under WAL the last connection to close checkpoints and
/// deletes the `-wal` file, so a store that opened a connection per call
/// paid an open → fsync → close on every write. `Clone` shares that one
/// connection (`Arc`). Every method is blocking SQLite I/O: a caller on the
/// Tokio runtime runs it under `spawn_blocking`.
///
/// Known limitation — poison policy: a panic in one caller while it holds
/// the lock poisons the mutex, and every later call answers an error for
/// the life of the store — deliberately not the `IndexStore`'s panic. The
/// listing surfaces behind this store degrade to their file scans on an
/// error, which a panic inside `spawn_blocking` would turn into a failed
/// listing; the `Transaction` a panicking caller held is rolled back as it
/// unwinds, so nothing half-applied reaches the disk.
#[derive(Debug, Clone)]
pub struct StateStore {
    db_path: PathBuf,
    conn: Arc<Mutex<Connection>>,
}

impl StateStore {
    /// Open (or create) a state store at the given database path.
    ///
    /// If `path` is `None`, the default location (`~/.codesmith/state.db`,
    /// overridable via `CODESMITH_HOME`) is used.
    /// The database schema is created automatically if it does not exist.
    /// A database this creates is owner-only (0600 on Unix) — so are the
    /// `-wal` / `-shm` sidecars SQLite creates beside it, which take the
    /// main file's mode; one an earlier build left at the umask's default
    /// is tightened by `codesmith update-inner`.
    pub fn open(path: Option<PathBuf>) -> Result<Self> {
        let db_path = path.unwrap_or_else(default_state_db_path);
        if let Some(parent) = db_path.parent() {
            fs::create_dir_all(parent).with_context(|| {
                format!("failed to create state directory {}", parent.display())
            })?;
        }
        codesmith_config::create_owner_only_file(&db_path)
            .with_context(|| format!("failed to create state db {}", db_path.display()))?;
        let conn = Self::open_connection(&db_path)?;
        let store = Self {
            db_path,
            conn: Arc::new(Mutex::new(conn)),
        };
        store.init_schema()?;
        Ok(store)
    }

    /// Returns the filesystem path of the underlying SQLite database.
    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    /// The schema version the database carries (`PRAGMA user_version`),
    /// after [`open`](Self::open) applied every pending step.
    pub fn user_version(&self) -> Result<u32> {
        let conn = self.conn()?;
        conn.query_row("PRAGMA user_version;", [], |row| row.get(0))
            .context("failed to read schema user_version")
    }

    /// The store's connection, locked for one call. Holding the guard
    /// across a nested store call would deadlock (the mutex is not
    /// reentrant), so a method takes it once and works through it.
    fn conn(&self) -> Result<MutexGuard<'_, Connection>> {
        self.conn.lock().map_err(|_| {
            anyhow::anyhow!("state store mutex poisoned; an earlier caller panicked mid-call")
        })
    }

    fn open_connection(db_path: &Path) -> Result<Connection> {
        let conn = Connection::open(db_path)
            .with_context(|| format!("failed to open state db {}", db_path.display()))?;
        // Pin the connection pragmas explicitly rather than relying on
        // libsqlite3-sys build defaults. The bundled SQLite compiles with
        // SQLITE_DEFAULT_FOREIGN_KEYS=1 and rusqlite defaults busy_timeout
        // to 5s — but those are dependency implementation details: a switch
        // to a system SQLite would silently flip FK enforcement OFF and
        // make the schema's ON DELETE CASCADE clauses inert (deleting a
        // thread would orphan its messages/checkpoints forever). WAL
        // additionally lets other processes read while this one writes
        // (the store is Clone-shared; the clones share this connection).
        conn.pragma_update(None, "foreign_keys", "1")
            .context("failed to enable foreign_keys")?;
        conn.pragma_update(None, "journal_mode", "WAL")
            .context("failed to enable WAL journal mode")?;
        conn.busy_timeout(std::time::Duration::from_secs(5))
            .context("failed to set busy_timeout")?;
        Ok(conn)
    }

    fn init_schema(&self) -> Result<()> {
        let mut conn = self.conn()?;
        let user_version: u32 = conn.query_row("PRAGMA user_version;", [], |row| row.get(0))?;
        if user_version == 0 {
            // IMMEDIATE so a concurrent first-open cannot both run the
            // migration; the CREATE statements are idempotent, and the
            // ALTER-based column additions are conditional so a database
            // that already carries the columns (schema present,
            // user_version still 0) initializes instead of failing on
            // "duplicate column name".
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .context("failed to begin schema init transaction")?;
            tx.execute_batch(
                r#"
                CREATE TABLE IF NOT EXISTS threads (
                    id TEXT PRIMARY KEY,
                    -- Retired 2026-10: never written (NULL), never read.
                    -- Kept so v1 databases keep one stable shape.
                    rollout_path TEXT,
                    preview TEXT NOT NULL,
                    ephemeral INTEGER NOT NULL,
                    model_provider TEXT NOT NULL,
                    created_at INTEGER NOT NULL,
                    updated_at INTEGER NOT NULL,
                    status TEXT NOT NULL,
                    path TEXT,
                    cwd TEXT NOT NULL,
                    cli_version TEXT NOT NULL,
                    source TEXT NOT NULL,
                    title TEXT,
                    sandbox_policy TEXT,
                    approval_mode TEXT,
                    archived INTEGER NOT NULL DEFAULT 0,
                    archived_at INTEGER,
                    git_sha TEXT,
                    git_branch TEXT,
                    git_origin_url TEXT,
                    memory_mode TEXT
                );
                CREATE INDEX IF NOT EXISTS idx_threads_updated_at ON threads(updated_at DESC);
                CREATE INDEX IF NOT EXISTS idx_threads_archived_at ON threads(archived_at DESC);
                CREATE INDEX IF NOT EXISTS idx_threads_archived_updated ON threads(archived, updated_at DESC);

                CREATE TABLE IF NOT EXISTS thread_dynamic_tools (
                    thread_id TEXT NOT NULL,
                    position INTEGER NOT NULL,
                    name TEXT NOT NULL,
                    description TEXT,
                    input_schema TEXT NOT NULL,
                    PRIMARY KEY (thread_id, position),
                    FOREIGN KEY(thread_id) REFERENCES threads(id) ON DELETE CASCADE
                );

                CREATE TABLE IF NOT EXISTS messages (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    thread_id TEXT NOT NULL,
                    role TEXT NOT NULL,
                    content TEXT NOT NULL,
                    item_json TEXT,
                    created_at INTEGER NOT NULL,
                    FOREIGN KEY(thread_id) REFERENCES threads(id) ON DELETE CASCADE
                );
                CREATE INDEX IF NOT EXISTS idx_messages_thread_created_at ON messages(thread_id, created_at ASC);

                CREATE TABLE IF NOT EXISTS checkpoints (
                    thread_id TEXT NOT NULL,
                    checkpoint_id TEXT NOT NULL,
                    state_json TEXT NOT NULL,
                    created_at INTEGER NOT NULL,
                    PRIMARY KEY(thread_id, checkpoint_id),
                    FOREIGN KEY(thread_id) REFERENCES threads(id) ON DELETE CASCADE
                );
                CREATE INDEX IF NOT EXISTS idx_checkpoints_thread_created_at ON checkpoints(thread_id, created_at DESC);

                CREATE TABLE IF NOT EXISTS jobs (
                    id TEXT PRIMARY KEY,
                    name TEXT NOT NULL,
                    status TEXT NOT NULL,
                    progress INTEGER,
                    detail TEXT,
                    created_at INTEGER NOT NULL,
                    updated_at INTEGER NOT NULL
                );
                CREATE INDEX IF NOT EXISTS idx_jobs_updated_at ON jobs(updated_at DESC);
                "#,
            )
            .context("failed to initialize base thread schema")?;

            // Add parent_entry_id column, and set to last message before current message
            if !Self::column_exists(&tx, "messages", "parent_entry_id")? {
                tx.execute_batch(
                    r#"
                    ALTER TABLE messages ADD COLUMN parent_entry_id INTEGER NULL;
                    UPDATE messages
                        SET parent_entry_id = (
                            SELECT m2.id
                            FROM messages m2
                            WHERE m2.id < messages.id AND m2.thread_id = messages.thread_id
                            ORDER BY m2.id DESC
                            LIMIT 1
                        );
                    CREATE INDEX IF NOT EXISTS idx_messages_parent_entry_id ON messages(parent_entry_id);
                    "#,
                )
                .context("failed to add messages.parent_entry_id")?;
            }

            // Add current_leaf_id column, and set to last message in thread
            if !Self::column_exists(&tx, "threads", "current_leaf_id")? {
                tx.execute_batch(
                    r#"
                    ALTER TABLE threads ADD COLUMN current_leaf_id INTEGER NULL;
                    UPDATE threads
                        SET current_leaf_id = (
                            SELECT m.id
                            FROM messages m
                            WHERE m.thread_id = threads.id
                            ORDER BY m.id DESC
                            LIMIT 1
                        );
                    "#,
                )
                .context("failed to add threads.current_leaf_id")?;
            }

            tx.pragma_update(None, "user_version", 1)
                .context("failed to set schema user_version")?;
            tx.commit()
                .context("failed to commit schema init transaction")?;
        }
        // v2: the desktop's hot-list index (see `WorkspaceIndex`). Derived
        // and re-queryable — the session/runtime files stay authoritative.
        if user_version < 2 {
            conn.execute_batch(
                r#"
                CREATE TABLE IF NOT EXISTS workspace_index (
                    workspace TEXT PRIMARY KEY,
                    session_count INTEGER NOT NULL DEFAULT 0,
                    last_session_updated_at INTEGER NOT NULL DEFAULT 0,
                    indexed_at INTEGER NOT NULL
                );
                CREATE TABLE IF NOT EXISTS workspace_recent_session (
                    workspace TEXT NOT NULL,
                    position INTEGER NOT NULL,
                    session_id TEXT NOT NULL,
                    title TEXT NOT NULL,
                    preview TEXT NOT NULL,
                    model TEXT NOT NULL,
                    mode TEXT NOT NULL,
                    archived INTEGER NOT NULL DEFAULT 0,
                    updated_at INTEGER NOT NULL,
                    latest_turn_id TEXT,
                    latest_turn_status TEXT,
                    PRIMARY KEY (workspace, position),
                    FOREIGN KEY(workspace) REFERENCES workspace_index(workspace) ON DELETE CASCADE
                );
                CREATE INDEX IF NOT EXISTS idx_workspace_recent_session_id
                    ON workspace_recent_session(session_id);
                "#,
            )
            .context("failed to initialize workspace index schema")?;
            conn.pragma_update(None, "user_version", 2)
                .context("failed to set schema user_version to 2")?;
        }
        // v3: the available-models catalog (see `AvailableModel`). Authored
        // data — the desktop Models page writes it and the preset center
        // lists it — unlike v2's derived index, so the catalog endpoints
        // report a database they cannot open instead of degrading past it.
        if user_version < 3 {
            conn.execute_batch(
                r#"
                CREATE TABLE IF NOT EXISTS available_models (
                    provider TEXT NOT NULL,
                    model_id TEXT NOT NULL,
                    display_name TEXT,
                    context_window INTEGER,
                    vision INTEGER NOT NULL DEFAULT 0,
                    position INTEGER NOT NULL DEFAULT 0,
                    updated_at INTEGER NOT NULL,
                    PRIMARY KEY (provider, model_id)
                );
                "#,
            )
            .context("failed to initialize available models schema")?;
            conn.pragma_update(None, "user_version", 3)
                .context("failed to set schema user_version to 3")?;
        }
        // v4: the session catalog (see `SessionCatalogEntry`). Derived and
        // re-queryable like v2's workspace index — the saved-session files
        // stay authoritative — but one row per session, with the snapshot's
        // (mtime, size) as its generation.
        if user_version < 4 {
            conn.execute_batch(
                r#"
                CREATE TABLE IF NOT EXISTS session_catalog (
                    session_id TEXT PRIMARY KEY,
                    workspace TEXT NOT NULL,
                    archived INTEGER NOT NULL DEFAULT 0,
                    created_at INTEGER NOT NULL,
                    updated_at INTEGER NOT NULL,
                    title TEXT NOT NULL,
                    model TEXT NOT NULL,
                    message_count INTEGER NOT NULL DEFAULT 0,
                    snapshot_mtime_ms INTEGER NOT NULL,
                    snapshot_size INTEGER NOT NULL,
                    metadata_json TEXT NOT NULL,
                    indexed_at INTEGER NOT NULL
                );
                CREATE INDEX IF NOT EXISTS idx_session_catalog_workspace
                    ON session_catalog(workspace, updated_at DESC);
                "#,
            )
            .context("failed to initialize session catalog schema")?;
            conn.pragma_update(None, "user_version", 4)
                .context("failed to set schema user_version to 4")?;
        }
        // v0.14.0: the per-workspace model preferences (see `WorkspaceModel`).
        // Authored like v3's catalog — the desktop's Preferences dialog and
        // the CLI's `/space-main-model` write it, the runtime reads it when a
        // thread takes its models — so it does not degrade past a store that
        // cannot be opened. From this step on, the version is the release
        // that shipped the change (`SCHEMA_VERSION`).
        if user_version < SCHEMA_VERSION {
            conn.execute_batch(
                r#"
                CREATE TABLE IF NOT EXISTS workspace_models (
                    workspace TEXT PRIMARY KEY,
                    main_model TEXT,
                    worker_model TEXT,
                    updated_at INTEGER NOT NULL
                );
                "#,
            )
            .context("failed to initialize workspace models schema")?;
            conn.pragma_update(None, "user_version", SCHEMA_VERSION)
                .context("failed to set schema user_version to 0.14.0")?;
        }
        Ok(())
    }

    /// Whether `table` already has `column` (drives the conditional ALTERs
    /// in [`init_schema`](Self::init_schema)).
    fn column_exists(conn: &Connection, table: &str, column: &str) -> Result<bool> {
        let mut stmt = conn
            .prepare(&format!("PRAGMA table_info({table})"))
            .with_context(|| format!("failed to inspect columns of {table}"))?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next().context("failed to iterate table_info rows")? {
            let name: String = row.get(1).context("failed to read column name")?;
            if name == column {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Insert or update thread metadata.
    ///
    /// This does **not** update `current_leaf_id`; use [`append_message`](Self::append_message)
    /// or [`set_current_leaf_id`](Self::set_current_leaf_id) for that.
    pub fn upsert_thread(&self, thread: &ThreadMetadata) -> Result<()> {
        let conn = self.conn()?;
        conn.execute(
            r#"
            INSERT INTO threads (
                id, preview, ephemeral, model_provider, created_at, updated_at, status, path, cwd,
                cli_version, source, title, sandbox_policy, approval_mode, archived, archived_at,
                git_sha, git_branch, git_origin_url, memory_mode
            ) VALUES (
                ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9,
                ?10, ?11, ?12, ?13, ?14, ?15, ?16,
                ?17, ?18, ?19, ?20
            )
            ON CONFLICT(id) DO UPDATE SET
                preview=excluded.preview,
                ephemeral=excluded.ephemeral,
                model_provider=excluded.model_provider,
                created_at=excluded.created_at,
                updated_at=excluded.updated_at,
                status=excluded.status,
                path=excluded.path,
                cwd=excluded.cwd,
                cli_version=excluded.cli_version,
                source=excluded.source,
                title=excluded.title,
                sandbox_policy=excluded.sandbox_policy,
                approval_mode=excluded.approval_mode,
                archived=excluded.archived,
                archived_at=excluded.archived_at,
                git_sha=excluded.git_sha,
                git_branch=excluded.git_branch,
                git_origin_url=excluded.git_origin_url,
                memory_mode=excluded.memory_mode
            "#,
            params![
                thread.id,
                thread.preview,
                bool_to_i64(thread.ephemeral),
                thread.model_provider,
                thread.created_at,
                thread.updated_at,
                thread_status_to_str(&thread.status),
                path_to_opt_string(thread.path.as_deref()),
                thread
                    .cwd
                    .to_str()
                    .context("thread cwd is not valid UTF-8")?,
                thread.cli_version,
                session_source_to_str(&thread.source),
                thread.name,
                thread.sandbox_policy,
                thread.approval_mode,
                bool_to_i64(thread.archived),
                thread.archived_at,
                thread.git_sha,
                thread.git_branch,
                thread.git_origin_url,
                thread.memory_mode,
            ],
        )
        .context("failed to upsert thread metadata")?;
        Ok(())
    }

    /// Retrieve a single thread by its ID.
    ///
    /// Returns `None` if no thread with the given ID exists.
    pub fn get_thread(&self, id: &str) -> Result<Option<ThreadMetadata>> {
        let conn = self.conn()?;
        conn.query_row(
            r#"
            SELECT id, preview, ephemeral, model_provider, created_at, updated_at, status, path, cwd,
                   cli_version, source, title, sandbox_policy, approval_mode, archived, archived_at,
                   git_sha, git_branch, git_origin_url, memory_mode, current_leaf_id
            FROM threads
            WHERE id = ?1
            "#,
            params![id],
            row_to_thread,
        )
        .optional()
        .context("failed to read thread")
    }

    /// List threads ordered by most recently updated.
    ///
    /// Use [`ThreadListFilters`] to control whether archived threads are included
    /// and the maximum number of results returned.
    pub fn list_threads(&self, filters: ThreadListFilters) -> Result<Vec<ThreadMetadata>> {
        let conn = self.conn()?;
        let sql = if filters.include_archived {
            "SELECT id, preview, ephemeral, model_provider, created_at, updated_at, status, path, cwd, cli_version, source, title, sandbox_policy, approval_mode, archived, archived_at, git_sha, git_branch, git_origin_url, memory_mode, current_leaf_id FROM threads ORDER BY updated_at DESC LIMIT ?1"
        } else {
            "SELECT id, preview, ephemeral, model_provider, created_at, updated_at, status, path, cwd, cli_version, source, title, sandbox_policy, approval_mode, archived, archived_at, git_sha, git_branch, git_origin_url, memory_mode, current_leaf_id FROM threads WHERE archived = 0 ORDER BY updated_at DESC LIMIT ?1"
        };

        let mut stmt = conn.prepare(sql).context("failed to prepare list query")?;
        let limit = i64::try_from(filters.limit.unwrap_or(50)).unwrap_or(50);
        let mut rows = stmt
            .query(params![limit])
            .context("failed to query threads")?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().context("failed to iterate thread rows")? {
            out.push(row_to_thread(row)?);
        }
        Ok(out)
    }

    /// Archive a thread, setting its status to [`ThreadStatus::Archived`] and
    /// recording the current timestamp. Fails when the id matches no thread
    /// (a silent no-op hides typos and already-deleted ids from callers).
    pub fn mark_archived(&self, id: &str) -> Result<()> {
        let conn = self.conn()?;
        let changed = conn
            .execute(
                "UPDATE threads SET archived = 1, archived_at = ?2, status = ?3 WHERE id = ?1",
                params![
                    id,
                    Utc::now().timestamp(),
                    thread_status_to_str(&ThreadStatus::Archived)
                ],
            )
            .context("failed to archive thread")?;
        if changed == 0 {
            anyhow::bail!("no thread with id {id} to archive");
        }
        Ok(())
    }

    /// Unarchive a thread, removing the archived flag, clearing `archived_at`,
    /// and restoring a non-archived status (`idle`; the pre-archive status is
    /// not retained). Fails when the id matches no thread.
    pub fn mark_unarchived(&self, id: &str) -> Result<()> {
        let conn = self.conn()?;
        let changed = conn
            .execute(
                "UPDATE threads SET archived = 0, archived_at = NULL, status = ?2 WHERE id = ?1",
                params![id, thread_status_to_str(&ThreadStatus::Idle)],
            )
            .context("failed to unarchive thread")?;
        if changed == 0 {
            anyhow::bail!("no thread with id {id} to unarchive");
        }
        Ok(())
    }

    /// Permanently delete a thread and all of its associated data
    /// (messages, checkpoints, dynamic tools) via cascading foreign keys.
    pub fn delete_thread(&self, id: &str) -> Result<()> {
        let conn = self.conn()?;
        conn.execute("DELETE FROM threads WHERE id = ?1", params![id])
            .context("failed to delete thread")?;
        Ok(())
    }

    /// Set the memory mode for a thread.
    ///
    /// Pass `None` to clear the memory mode. Fails when the id matches no
    /// thread.
    pub fn set_thread_memory_mode(&self, id: &str, mode: Option<&str>) -> Result<()> {
        let conn = self.conn()?;
        let changed = conn
            .execute(
                "UPDATE threads SET memory_mode = ?2 WHERE id = ?1",
                params![id, mode],
            )
            .context("failed to update thread memory mode")?;
        if changed == 0 {
            anyhow::bail!("no thread with id {id} to set memory mode on");
        }
        Ok(())
    }

    /// Get the memory mode configured for a thread.
    ///
    /// Returns `None` if the thread does not exist or has no memory mode set.
    pub fn get_thread_memory_mode(&self, id: &str) -> Result<Option<String>> {
        let conn = self.conn()?;
        conn.query_row(
            "SELECT memory_mode FROM threads WHERE id = ?1",
            params![id],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()
        .context("failed to read thread memory mode")
        .map(Option::flatten)
    }

    /// List all leaf messages in a thread.
    ///
    /// A leaf message is one that has no other message referencing it as a parent.
    /// In a branching conversation tree, there may be multiple leaf messages.
    pub fn list_leaf_messages(&self, thread_id: &str) -> Result<Vec<MessageRecord>> {
        let conn = self.conn()?;
        let mut stmt = conn
            .prepare(
                r#"
                SELECT m1.id, m1.thread_id, m1.role, m1.content, m1.item_json, m1.created_at, m1.parent_entry_id
                FROM messages m1
                LEFT JOIN messages m2 ON m1.id = m2.parent_entry_id
                WHERE m1.thread_id = ?1 AND m2.id IS NULL
                ORDER BY m1.created_at ASC, m1.id ASC
                "#,
            )
            .context("failed to prepare message listing query")?;
        let mut rows = stmt
            .query(params![thread_id])
            .with_context(|| format!("failed to list leaf messages for thread {thread_id}"))?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().context("failed to iterate message rows")? {
            let item_json: Option<String> = row.get(4).context("failed to read item json")?;
            let item = item_json
                .as_deref()
                .map(serde_json::from_str)
                .transpose()
                .with_context(|| {
                    format!("failed to parse message item json in thread {thread_id}")
                })?;
            out.push(MessageRecord {
                id: row.get(0).context("failed to read message id")?,
                thread_id: row.get(1).context("failed to read message thread id")?,
                role: row.get(2).context("failed to read message role")?,
                content: row.get(3).context("failed to read message content")?,
                item,
                created_at: row.get(5).context("failed to read message timestamp")?,
                parent_entry_id: row.get(6).context("failed to read parent entry id")?,
            });
        }
        Ok(out)
    }

    /// Update the current leaf message pointer for a thread.
    ///
    /// This controls which branch of the conversation tree is considered active
    /// when listing messages via [`list_messages`](Self::list_messages).
    ///
    /// `current_leaf_id` is an `i64`: `threads.current_leaf_id` is an INTEGER
    /// column and `messages.id` is INTEGER PRIMARY KEY, so binding a numeric
    /// string here would never match.
    pub fn set_current_leaf_id(&self, thread_id: &str, current_leaf_id: i64) -> Result<()> {
        let conn = self.conn()?;
        // The EXISTS guard pins the leaf to a message of this thread: without
        // it (and with no FK on messages.parent_entry_id) a wrong id is stored
        // silently and list_messages then walks — and leaks — another
        // thread's message tree.
        let changed = conn
            .execute(
                "UPDATE threads SET current_leaf_id = ?1
                 WHERE id = ?2
                   AND EXISTS (SELECT 1 FROM messages m WHERE m.id = ?1 AND m.thread_id = ?2)",
                params![current_leaf_id, thread_id],
            )
            .context("failed to update thread current leaf id")?;
        if changed == 0 {
            anyhow::bail!(
                "message {current_leaf_id} does not belong to thread {thread_id} \
                 (or thread not found)"
            );
        }
        Ok(())
    }

    /// Replace the dynamic tools for a thread.
    ///
    /// All existing dynamic tools for the thread are deleted and replaced with the
    /// provided list. The operation is performed within a transaction.
    pub fn persist_dynamic_tools(
        &self,
        thread_id: &str,
        tools: &[DynamicToolRecord],
    ) -> Result<()> {
        let mut conn = self.conn()?;
        let tx = conn
            .transaction()
            .context("failed to begin dynamic tools transaction")?;
        tx.execute(
            "DELETE FROM thread_dynamic_tools WHERE thread_id = ?1",
            params![thread_id],
        )
        .context("failed to clear dynamic tools")?;
        for tool in tools {
            tx.execute(
                "INSERT INTO thread_dynamic_tools(thread_id, position, name, description, input_schema) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    thread_id,
                    tool.position,
                    tool.name,
                    tool.description,
                    tool.input_schema.to_string()
                ],
            )
            .with_context(|| format!("failed to persist dynamic tool {}", tool.name))?;
        }
        tx.commit().context("failed to commit dynamic tools")?;
        Ok(())
    }

    /// Retrieve all dynamic tools registered for a thread, ordered by position.
    pub fn get_dynamic_tools(&self, thread_id: &str) -> Result<Vec<DynamicToolRecord>> {
        let conn = self.conn()?;
        let mut stmt = conn
            .prepare(
                "SELECT position, name, description, input_schema FROM thread_dynamic_tools WHERE thread_id = ?1 ORDER BY position ASC",
            )
            .context("failed to prepare get dynamic tools query")?;
        let mut rows = stmt
            .query(params![thread_id])
            .context("failed to query dynamic tools")?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().context("failed to iterate dynamic tools")? {
            let input_schema_raw: String =
                row.get(3).context("failed to read tool input schema")?;
            let input_schema: Value =
                serde_json::from_str(&input_schema_raw).with_context(|| {
                    format!("failed to parse input schema for dynamic tool in thread {thread_id}")
                })?;
            out.push(DynamicToolRecord {
                position: row.get(0).context("failed to read tool position")?,
                name: row.get(1).context("failed to read tool name")?,
                description: row.get(2).context("failed to read tool description")?,
                input_schema,
            });
        }
        Ok(out)
    }

    /// Append a new message to a thread.
    ///
    /// The message is linked to the thread's current leaf as its parent, and the
    /// thread's `current_leaf_id` is updated to the new message. Returns the ID
    /// of the newly created message.
    pub fn append_message(
        &self,
        thread_id: &str,
        role: &str,
        content: &str,
        item: Option<Value>,
    ) -> Result<i64> {
        let mut conn = self.conn()?;
        let created_at = Utc::now().timestamp();
        let item_json = item
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .context("failed to serialize message item payload")?;

        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .context("failed to begin append message transaction")?;

        let current_leaf_id: Option<i64> = tx
            .query_row(
                "SELECT current_leaf_id FROM threads WHERE id = ?1",
                params![thread_id],
                |row| row.get(0),
            )
            .with_context(|| {
                format!("failed to query thread current leaf id for thread {thread_id}")
            })?;

        let next_leaf_id: i64 = tx.query_row(
            r#"
                INSERT INTO messages(thread_id, role, content, item_json, created_at, parent_entry_id)
                SELECT ?1, ?2, ?3, ?4, ?5, ?6
                RETURNING id
            "#, params![thread_id, role, content, item_json, created_at, current_leaf_id], |row| row.get(0)
        ).with_context(|| format!("failed to append message for thread {thread_id}"))?;

        tx.execute(
            r#"
            UPDATE threads
            SET current_leaf_id = ?1
            WHERE id = ?2;
            "#,
            params![next_leaf_id, thread_id],
        )
        .with_context(|| {
            format!("failed to update thread current leaf id for thread {thread_id}")
        })?;

        tx.commit()
            .context("failed to commit append message transaction")?;

        Ok(next_leaf_id)
    }

    /// List messages in the current conversation branch, walking backwards from
    /// the thread's `current_leaf_id`.
    ///
    /// Messages are returned in chronological order (oldest first). The `limit`
    /// parameter caps how many ancestor messages are traversed; it defaults to
    /// 500 and is clamped to a minimum of 1 — the leaf message itself is always
    /// included in the result.
    pub fn list_messages(
        &self,
        thread_id: &str,
        limit: Option<usize>,
    ) -> Result<Vec<MessageRecord>> {
        let conn = self.conn()?;
        let limit = i64::try_from(limit.unwrap_or(500).max(1)).unwrap_or(500);
        let mut stmt = conn
            .prepare(
                r#"
                WITH RECURSIVE
                    leaf_id AS (
                        SELECT current_leaf_id FROM threads WHERE id = ?1
                    ),
                    ancestors AS (
                        SELECT id, thread_id, role, content, item_json, created_at, parent_entry_id, 0 AS depth
                        FROM messages
                        WHERE id = (SELECT current_leaf_id FROM leaf_id)

                        UNION ALL

                        SELECT m.id, m.thread_id, m.role, m.content, m.item_json, m.created_at, m.parent_entry_id, a.depth + 1
                        FROM messages m
                        JOIN ancestors a ON m.id = a.parent_entry_id
                        WHERE a.depth < ?2 AND m.thread_id = ?1
                    )
                    SELECT id, thread_id, role, content, item_json, created_at, parent_entry_id FROM ancestors
                    ORDER BY depth DESC
                "#
            )
            .context("failed to prepare message listing query")?;
        let mut rows = stmt
            .query(params![thread_id, limit - 1])
            .with_context(|| format!("failed to list messages for thread {thread_id}"))?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().context("failed to iterate message rows")? {
            let item_json: Option<String> = row.get(4).context("failed to read item json")?;
            let item = item_json
                .as_deref()
                .map(serde_json::from_str)
                .transpose()
                .with_context(|| {
                    format!("failed to parse message item json in thread {thread_id}")
                })?;
            out.push(MessageRecord {
                id: row.get(0).context("failed to read message id")?,
                thread_id: row.get(1).context("failed to read message thread id")?,
                role: row.get(2).context("failed to read message role")?,
                content: row.get(3).context("failed to read message content")?,
                item,
                created_at: row.get(5).context("failed to read message timestamp")?,
                parent_entry_id: row.get(6).context("failed to read parent entry id")?,
            });
        }
        Ok(out)
    }

    /// Fork the conversation at a specific message.
    ///
    /// Creates a new message whose parent is `message_id` and updates the thread's
    /// `current_leaf_id` to the new message. Returns the ID of the new message.
    /// This enables branching conversations from any point in the history.
    ///
    /// `message_id` is an `i64` matching `messages.id` (INTEGER PRIMARY KEY).
    pub fn fork_at_message(
        &self,
        message_id: i64,
        role: &str,
        content: &str,
        item: Option<Value>,
    ) -> Result<i64> {
        let mut conn = self.conn()?;
        let created_at = Utc::now().timestamp();
        let item_json = item
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .context("failed to serialize message item payload")?;

        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .context("failed to begin fork message transaction")?;

        let thread_id: String = tx
            .query_row(
                "SELECT thread_id FROM messages WHERE id = ?1",
                params![message_id],
                |row| row.get(0),
            )
            .with_context(|| format!("failed to query thread id for message {message_id}"))?;

        let next_leaf_id: i64 = tx.query_row(
            r#"
                INSERT INTO messages(thread_id, role, content, item_json, created_at, parent_entry_id)
                SELECT ?1, ?2, ?3, ?4, ?5, ?6
                RETURNING id
            "#, params![thread_id, role, content, item_json, created_at, message_id], |row| row.get(0)
        ).with_context(|| format!("failed to fork at message for thread {:?}", thread_id))?;

        tx.execute(
            r#"
            UPDATE threads
            SET current_leaf_id = ?1
            WHERE id = ?2;
            "#,
            params![next_leaf_id, thread_id],
        )
        .with_context(|| {
            format!(
                "failed to update thread current leaf id for thread {:?}",
                thread_id
            )
        })?;

        tx.commit()
            .context("failed to commit fork message transaction")?;

        Ok(next_leaf_id)
    }

    /// Delete all messages belonging to a thread and reset its `current_leaf_id`.
    ///
    /// Returns the number of messages deleted.
    pub fn clear_messages(&self, thread_id: &str) -> Result<usize> {
        let mut conn = self.conn()?;
        let tx = conn
            .transaction()
            .context("failed to begin clear messages transaction")?;

        tx.execute(
            r#"
            UPDATE threads
            SET current_leaf_id = NULL
            WHERE id = ?1;
            "#,
            params![thread_id],
        )
        .with_context(|| format!("failed to clear messages for thread {thread_id}"))?;
        let result = tx
            .execute(
                r#"
                DELETE FROM messages WHERE thread_id = ?1
                "#,
                params![thread_id],
            )
            .with_context(|| format!("failed to clear messages for thread {thread_id}"))?;
        tx.commit()
            .context("failed to commit clear messages transaction")?;

        Ok(result)
    }

    /// Save (or update) a named checkpoint for a thread.
    ///
    /// If a checkpoint with the same `thread_id` and `checkpoint_id` already exists,
    /// its state and timestamp are overwritten.
    pub fn save_checkpoint(
        &self,
        thread_id: &str,
        checkpoint_id: &str,
        state: &Value,
    ) -> Result<()> {
        let conn = self.conn()?;
        let state_json =
            serde_json::to_string(state).context("failed to encode checkpoint state")?;
        conn.execute(
            r#"
            INSERT INTO checkpoints(thread_id, checkpoint_id, state_json, created_at)
            VALUES (?1, ?2, ?3, ?4)
            ON CONFLICT(thread_id, checkpoint_id) DO UPDATE SET
                state_json = excluded.state_json,
                created_at = excluded.created_at
            "#,
            params![thread_id, checkpoint_id, state_json, Utc::now().timestamp()],
        )
        .with_context(|| {
            format!("failed to save checkpoint {checkpoint_id} for thread {thread_id}")
        })?;
        Ok(())
    }

    /// Load a checkpoint for a thread.
    ///
    /// If `checkpoint_id` is provided, loads that specific checkpoint. Otherwise,
    /// loads the most recently created checkpoint for the thread. Returns `None`
    /// if no matching checkpoint exists.
    pub fn load_checkpoint(
        &self,
        thread_id: &str,
        checkpoint_id: Option<&str>,
    ) -> Result<Option<CheckpointRecord>> {
        let conn = self.conn()?;
        if let Some(checkpoint_id) = checkpoint_id {
            let row = conn
                .query_row(
                    "SELECT thread_id, checkpoint_id, state_json, created_at FROM checkpoints WHERE thread_id = ?1 AND checkpoint_id = ?2",
                    params![thread_id, checkpoint_id],
                    |row| {
                        let state_json: String = row.get(2)?;
                        let state = parse_checkpoint_state(&state_json)?;
                        Ok(CheckpointRecord {
                            thread_id: row.get(0)?,
                            checkpoint_id: row.get(1)?,
                            state,
                            created_at: row.get(3)?,
                        })
                    },
                )
                .optional()
                .with_context(|| {
                    format!("failed to load checkpoint {checkpoint_id} for thread {thread_id}")
                })?;
            return Ok(row);
        }

        conn.query_row(
            "SELECT thread_id, checkpoint_id, state_json, created_at FROM checkpoints WHERE thread_id = ?1 ORDER BY created_at DESC LIMIT 1",
            params![thread_id],
            |row| {
                let state_json: String = row.get(2)?;
                let state = parse_checkpoint_state(&state_json)?;
                Ok(CheckpointRecord {
                    thread_id: row.get(0)?,
                    checkpoint_id: row.get(1)?,
                    state,
                    created_at: row.get(3)?,
                })
            },
        )
        .optional()
        .with_context(|| format!("failed to load latest checkpoint for thread {thread_id}"))
    }

    /// List checkpoints for a thread, ordered by creation time (newest first).
    ///
    /// The `limit` parameter caps the number of results and defaults to 100.
    pub fn list_checkpoints(
        &self,
        thread_id: &str,
        limit: Option<usize>,
    ) -> Result<Vec<CheckpointRecord>> {
        let conn = self.conn()?;
        let limit = i64::try_from(limit.unwrap_or(100)).unwrap_or(100);
        let mut stmt = conn
            .prepare(
                "SELECT thread_id, checkpoint_id, state_json, created_at FROM checkpoints WHERE thread_id = ?1 ORDER BY created_at DESC LIMIT ?2",
            )
            .context("failed to prepare checkpoint list query")?;
        let mut rows = stmt
            .query(params![thread_id, limit])
            .with_context(|| format!("failed to list checkpoints for thread {thread_id}"))?;

        let mut out = Vec::new();
        while let Some(row) = rows.next().context("failed to iterate checkpoint rows")? {
            let state_json: String = row.get(2).context("failed to read checkpoint state json")?;
            let state = parse_checkpoint_state(&state_json)?;
            out.push(CheckpointRecord {
                thread_id: row.get(0).context("failed to read checkpoint thread id")?,
                checkpoint_id: row.get(1).context("failed to read checkpoint id")?,
                state,
                created_at: row.get(3).context("failed to read checkpoint timestamp")?,
            });
        }
        Ok(out)
    }

    /// Delete a specific checkpoint from a thread.
    pub fn delete_checkpoint(&self, thread_id: &str, checkpoint_id: &str) -> Result<()> {
        let conn = self.conn()?;
        conn.execute(
            "DELETE FROM checkpoints WHERE thread_id = ?1 AND checkpoint_id = ?2",
            params![thread_id, checkpoint_id],
        )
        .with_context(|| {
            format!("failed to delete checkpoint {checkpoint_id} for thread {thread_id}")
        })?;
        Ok(())
    }

    /// Insert or update a background job record.
    pub fn upsert_job(&self, job: &JobStateRecord) -> Result<()> {
        let conn = self.conn()?;
        conn.execute(
            r#"
            INSERT INTO jobs(id, name, status, progress, detail, created_at, updated_at)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
            ON CONFLICT(id) DO UPDATE SET
                name = excluded.name,
                status = excluded.status,
                progress = excluded.progress,
                detail = excluded.detail,
                created_at = excluded.created_at,
                updated_at = excluded.updated_at
            "#,
            params![
                job.id,
                job.name,
                job_state_status_to_str(&job.status),
                job.progress.map(i64::from),
                job.detail,
                job.created_at,
                job.updated_at
            ],
        )
        .with_context(|| format!("failed to upsert job {}", job.id))?;
        Ok(())
    }

    /// Retrieve a single job by its ID.
    ///
    /// Returns `None` if no job with the given ID exists.
    pub fn get_job(&self, id: &str) -> Result<Option<JobStateRecord>> {
        let conn = self.conn()?;
        conn.query_row(
            "SELECT id, name, status, progress, detail, created_at, updated_at FROM jobs WHERE id = ?1",
            params![id],
            |row| {
                let status_raw: String = row.get(2)?;
                let progress: Option<i64> = row.get(3)?;
                Ok(JobStateRecord {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    status: job_state_status_from_str(&status_raw),
                    progress: progress.and_then(|v| u8::try_from(v).ok()),
                    detail: row.get(4)?,
                    created_at: row.get(5)?,
                    updated_at: row.get(6)?,
                })
            },
        )
        .optional()
        .with_context(|| format!("failed to read job {id}"))
    }

    /// List jobs ordered by most recently updated.
    ///
    /// The `limit` parameter caps the number of results and defaults to 100.
    pub fn list_jobs(&self, limit: Option<usize>) -> Result<Vec<JobStateRecord>> {
        let conn = self.conn()?;
        let limit = i64::try_from(limit.unwrap_or(100)).unwrap_or(100);
        let mut stmt = conn
            .prepare(
                "SELECT id, name, status, progress, detail, created_at, updated_at FROM jobs ORDER BY updated_at DESC LIMIT ?1",
            )
            .context("failed to prepare job list query")?;
        let mut rows = stmt
            .query(params![limit])
            .context("failed to query persisted jobs")?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().context("failed to iterate persisted jobs")? {
            let status_raw: String = row.get(2).context("failed to read job status")?;
            let progress: Option<i64> = row.get(3).context("failed to read job progress")?;
            out.push(JobStateRecord {
                id: row.get(0).context("failed to read job id")?,
                name: row.get(1).context("failed to read job name")?,
                status: job_state_status_from_str(&status_raw),
                progress: progress.and_then(|v| u8::try_from(v).ok()),
                detail: row.get(4).context("failed to read job detail")?,
                created_at: row.get(5).context("failed to read job created_at")?,
                updated_at: row.get(6).context("failed to read job updated_at")?,
            });
        }
        Ok(out)
    }

    /// Permanently delete a job record.
    pub fn delete_job(&self, id: &str) -> Result<()> {
        let conn = self.conn()?;
        conn.execute("DELETE FROM jobs WHERE id = ?1", params![id])
            .with_context(|| format!("failed to delete job {id}"))?;
        Ok(())
    }

    /// The whole available-models catalog, providers in lexical order and
    /// each provider's rows in stored (`position`) order — so a caller
    /// grouping by provider sees each route's default model first. An empty
    /// list is a catalog nobody has written yet.
    pub fn list_available_models(&self) -> Result<Vec<AvailableModel>> {
        let conn = self.conn()?;
        let mut stmt = conn
            .prepare(
                "SELECT provider, model_id, display_name, context_window, vision, position, updated_at
                 FROM available_models
                 ORDER BY provider ASC, position ASC",
            )
            .context("failed to prepare available_models query")?;
        let rows = stmt
            .query_map([], |row| {
                Ok(AvailableModel {
                    provider: row.get(0)?,
                    model_id: row.get(1)?,
                    display_name: row.get(2)?,
                    context_window: row.get(3)?,
                    vision: row.get::<_, i64>(4)? != 0,
                    position: row.get(5)?,
                    updated_at: row.get(6)?,
                })
            })
            .context("failed to query available_models")?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .context("failed to read available_models rows")
    }

    /// One provider's catalog rows in stored order (a filter over
    /// [`list_available_models`](Self::list_available_models); the catalog is
    /// a handful of providers times a handful of models).
    pub fn available_models_for(&self, provider: &str) -> Result<Vec<AvailableModel>> {
        Ok(self
            .list_available_models()?
            .into_iter()
            .filter(|model| model.provider == provider)
            .collect())
    }

    /// Replace `provider`'s catalog rows with `models`, in one transaction:
    /// the input is the provider's whole list (the Models page's array), so
    /// rows absent from it are dropped. Each row's `position` is its index
    /// and `updated_at` the write time — the caller supplies identity and
    /// attributes only; a row's own `provider`/`position`/`updated_at` are
    /// ignored. An empty `model_id`, or one repeated in the batch, is
    /// refused before anything is written (the primary key would otherwise
    /// make the second row a silent replacement of the first). Other
    /// providers' rows are untouched. Known limitation: the write is
    /// per-provider whole-list — there is no single-row upsert, because the
    /// only writer (the Models page) always sends the list it shows.
    pub fn replace_available_models(
        &self,
        provider: &str,
        models: &[AvailableModel],
    ) -> Result<Vec<AvailableModel>> {
        let provider = provider.trim();
        if provider.is_empty() {
            anyhow::bail!("an available-models write needs a provider");
        }
        let mut seen = std::collections::BTreeSet::new();
        for model in models {
            let id = model.model_id.trim();
            if id.is_empty() {
                anyhow::bail!("a model row without an id cannot be cataloged");
            }
            if !seen.insert(id) {
                anyhow::bail!("model id {id:?} is listed twice for provider {provider}");
            }
        }
        let now = Utc::now().timestamp();
        // The guard is scoped: the read below goes through other store
        // methods, which take the lock again (the mutex is not reentrant).
        {
            let mut conn = self.conn()?;
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .context("failed to begin available_models transaction")?;
            tx.execute(
                "DELETE FROM available_models WHERE provider = ?1",
                [provider],
            )
            .context("failed to clear the provider's available_models rows")?;
            for (position, model) in models.iter().enumerate() {
                tx.execute(
                    "INSERT INTO available_models
                    (provider, model_id, display_name, context_window, vision, position, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![
                        provider,
                        model.model_id.trim(),
                        model
                            .display_name
                            .as_deref()
                            .map(str::trim)
                            .filter(|name| !name.is_empty()),
                        model.context_window.filter(|window| *window > 0),
                        bool_to_i64(model.vision),
                        position as i64,
                        now,
                    ],
                )
                .with_context(|| format!("failed to catalog model {}", model.model_id))?;
            }
            tx.commit().context("failed to commit available_models")?;
        }
        self.available_models_for(provider)
    }

    /// Every workspace's model preference (see [`WorkspaceModel`]), in path
    /// order.
    pub fn list_workspace_models(&self) -> Result<Vec<WorkspaceModel>> {
        let conn = self.conn()?;
        let mut stmt = conn
            .prepare(
                "SELECT workspace, main_model, worker_model, updated_at
                 FROM workspace_models ORDER BY workspace",
            )
            .context("failed to prepare workspace_models query")?;
        let rows = stmt
            .query_map([], workspace_model_of_row)
            .context("failed to query workspace_models")?
            .collect::<std::result::Result<Vec<_>, _>>()
            .context("failed to read workspace_models rows")?;
        Ok(rows)
    }

    /// The preference stored for `workspace` (a canonical path), if any.
    pub fn workspace_model(&self, workspace: &str) -> Result<Option<WorkspaceModel>> {
        let conn = self.conn()?;
        let rows = conn
            .prepare("SELECT workspace, main_model, worker_model, updated_at FROM workspace_models WHERE workspace = ?1")
            .context("failed to prepare workspace_models lookup")?
            .query_map([workspace.trim()], workspace_model_of_row)
            .context("failed to query workspace_models")?
            .collect::<std::result::Result<Vec<_>, _>>()
            .context("failed to read workspace_models rows")?;
        Ok(rows.into_iter().next())
    }

    /// Store `model` under its `workspace` key, replacing any earlier row
    /// (and stamping `updated_at`); a preference with neither model set
    /// removes the entry instead. A blank `workspace` or a blank model id is
    /// refused before anything is written. Answers what the store holds
    /// afterwards (`None` for a removal).
    pub fn upsert_workspace_model(&self, model: &WorkspaceModel) -> Result<Option<WorkspaceModel>> {
        let workspace = model.workspace.trim();
        if workspace.is_empty() {
            anyhow::bail!("a workspace model preference needs a workspace path");
        }
        let clean = |value: Option<&str>| {
            value
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        };
        let main_model = clean(model.main_model.as_deref());
        let worker_model = clean(model.worker_model.as_deref());
        let now = Utc::now().timestamp();
        let stored = if main_model.is_none() && worker_model.is_none() {
            self.conn()?
                .execute(
                    "DELETE FROM workspace_models WHERE workspace = ?1",
                    [workspace],
                )
                .context("failed to remove the workspace_models row")?;
            None
        } else {
            self.conn()?
                .execute(
                    "INSERT INTO workspace_models (workspace, main_model, worker_model, updated_at)
                    VALUES (?1, ?2, ?3, ?4)
                    ON CONFLICT(workspace) DO UPDATE SET
                        main_model = excluded.main_model,
                        worker_model = excluded.worker_model,
                        updated_at = excluded.updated_at",
                    params![workspace, main_model, worker_model, now],
                )
                .context("failed to store the workspace_models row")?;
            Some(WorkspaceModel {
                workspace: workspace.to_string(),
                main_model,
                worker_model,
                updated_at: now,
            })
        };
        Ok(stored)
    }

    /// Replace the hot-list index with `workspaces` (one whole reconcile,
    /// in one transaction). Workspaces absent from the input are dropped,
    /// so the index mirrors the files after every call. Known limitation:
    /// the write is whole-index, not per-workspace — the input is the full
    /// list the caller already built, and a partial update would need a
    /// second merge path for no observable gain.
    pub fn replace_workspace_index(
        &self,
        workspaces: &[IndexedWorkspace],
        indexed_at: i64,
    ) -> Result<()> {
        let mut conn = self.conn()?;
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .context("failed to begin workspace index transaction")?;
        tx.execute("DELETE FROM workspace_recent_session", [])
            .context("failed to clear workspace_recent_session")?;
        tx.execute("DELETE FROM workspace_index", [])
            .context("failed to clear workspace_index")?;
        for ws in workspaces {
            tx.execute(
                "INSERT INTO workspace_index (workspace, session_count, last_session_updated_at, indexed_at)
                 VALUES (?1, ?2, ?3, ?4)",
                params![ws.workspace, ws.session_count as i64, ws.last_session_updated_at, indexed_at],
            )
            .with_context(|| format!("failed to index workspace {}", ws.workspace))?;
            for (position, session) in ws.recent_sessions.iter().enumerate() {
                tx.execute(
                    "INSERT INTO workspace_recent_session
                        (workspace, position, session_id, title, preview, model, mode, archived, updated_at, latest_turn_id, latest_turn_status)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                    params![
                        ws.workspace,
                        position as i64,
                        session.id,
                        session.title,
                        session.preview,
                        session.model,
                        session.mode,
                        bool_to_i64(session.archived),
                        session.updated_at,
                        session.latest_turn_id,
                        session.latest_turn_status,
                    ],
                )
                .with_context(|| format!("failed to index session {} of {}", session.id, ws.workspace))?;
            }
        }
        tx.commit().context("failed to commit workspace index")?;
        Ok(())
    }

    /// The whole hot-list index, workspaces by most-recently-touched session
    /// first, each with its recent sessions in stored order. `None` when the
    /// index has never been written (the caller builds it the hard way).
    pub fn workspace_index(&self) -> Result<Option<Vec<IndexedWorkspace>>> {
        let conn = self.conn()?;
        // MAX() always yields one row; an empty table yields NULL, which
        // the Option<i64> column type reads as None (a never-written index).
        let indexed: Option<i64> = conn
            .query_row("SELECT MAX(indexed_at) FROM workspace_index", [], |row| {
                row.get::<_, Option<i64>>(0)
            })
            .context("failed to read workspace index stamp")?;
        if indexed.is_none() {
            return Ok(None);
        }
        let mut ws_stmt = conn
            .prepare(
                "SELECT workspace, session_count, last_session_updated_at, indexed_at
                 FROM workspace_index ORDER BY last_session_updated_at DESC",
            )
            .context("failed to prepare workspace_index read")?;
        let workspaces = ws_stmt
            .query_map([], |row| {
                Ok(IndexedWorkspace {
                    workspace: row.get(0)?,
                    session_count: row.get::<_, i64>(1)? as usize,
                    last_session_updated_at: row.get(2)?,
                    indexed_at: row.get(3)?,
                    recent_sessions: Vec::new(),
                })
            })
            .context("failed to query workspace_index")?
            .collect::<std::result::Result<Vec<_>, _>>()
            .context("failed to read workspace_index rows")?;
        let mut sess_stmt = conn
            .prepare(
                "SELECT workspace, session_id, title, preview, model, mode, archived, updated_at, latest_turn_id, latest_turn_status
                 FROM workspace_recent_session ORDER BY workspace, position",
            )
            .context("failed to prepare workspace_recent_session read")?;
        let sessions = sess_stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    IndexedSession {
                        id: row.get(1)?,
                        title: row.get(2)?,
                        preview: row.get(3)?,
                        model: row.get(4)?,
                        mode: row.get(5)?,
                        archived: i64_to_bool(row.get(6)?),
                        updated_at: row.get(7)?,
                        latest_turn_id: row.get(8)?,
                        latest_turn_status: row.get(9)?,
                    },
                ))
            })
            .context("failed to query workspace_recent_session")?
            .collect::<std::result::Result<Vec<_>, _>>()
            .context("failed to read workspace_recent_session rows")?;
        let mut by_ws: std::collections::HashMap<String, Vec<IndexedSession>> =
            std::collections::HashMap::new();
        for (ws, session) in sessions {
            by_ws.entry(ws).or_default().push(session);
        }
        Ok(Some(
            workspaces
                .into_iter()
                .map(|mut ws| {
                    ws.recent_sessions = by_ws.remove(&ws.workspace).unwrap_or_default();
                    ws
                })
                .collect(),
        ))
    }

    /// Whether the index can still answer the hot list. Fresh means: every
    /// indexed session still exists on disk, and no record is newer than the
    /// last reconcile — `indexed_at` is the scan's start in whole seconds,
    /// so a record with an mtime in that same second counts as newer (it may
    /// have been written after the scan read it). A new or edited record
    /// could enter a workspace's recent five. Records on disk that the index
    /// does not carry are fine — the index keeps only each workspace's
    /// recent rows, by design.
    pub fn workspace_index_is_fresh(&self, sessions: &[(String, i64)]) -> Result<bool> {
        let conn = self.conn()?;
        let indexed_at: Option<i64> = conn
            .query_row("SELECT MAX(indexed_at) FROM workspace_index", [], |row| {
                row.get::<_, Option<i64>>(0)
            })
            .context("failed to read workspace index stamp")?;
        let Some(indexed_at) = indexed_at else {
            return Ok(false);
        };
        // Any record written at or after the scan began may change a recent
        // five — one whole-list check, before the per-row lookups. `>=`: a
        // record stamped in the scan's own second may postdate the scan's
        // read of it (second-granular mtimes cannot order the two).
        if sessions.iter().any(|(_, mtime)| *mtime >= indexed_at) {
            return Ok(false);
        }
        // Every indexed row must still exist (a deleted session would
        // otherwise keep showing in the collapsed list).
        let mut indexed_stmt = conn
            .prepare("SELECT session_id FROM workspace_recent_session")
            .context("failed to prepare indexed-session list")?;
        let indexed_ids = indexed_stmt
            .query_map([], |row| row.get::<_, String>(0))
            .context("failed to query indexed sessions")?
            .collect::<std::result::Result<std::collections::HashSet<_>, _>>()
            .context("failed to read indexed sessions")?;
        let on_disk: std::collections::HashSet<&str> =
            sessions.iter().map(|(id, _)| id.as_str()).collect();
        Ok(indexed_ids.iter().all(|id| on_disk.contains(id.as_str())))
    }

    /// Replace the whole session catalog with `entries` in one transaction;
    /// rows for sessions no longer on disk vanish with it. Whole-index like
    /// [`replace_workspace_index`](Self::replace_workspace_index): the caller
    /// rebuilt the full list from the store, and a partial update would need a
    /// second merge path for no observable gain.
    pub fn replace_session_catalog(
        &self,
        entries: &[SessionCatalogEntry],
        indexed_at: i64,
    ) -> Result<()> {
        let mut conn = self.conn()?;
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .context("failed to begin session catalog transaction")?;
        tx.execute("DELETE FROM session_catalog", [])
            .context("failed to clear session_catalog")?;
        for entry in entries {
            tx.execute(
                "INSERT INTO session_catalog
                    (session_id, workspace, archived, created_at, updated_at, title, model,
                     message_count, snapshot_mtime_ms, snapshot_size, metadata_json, indexed_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                params![
                    entry.session_id,
                    entry.workspace,
                    bool_to_i64(entry.archived),
                    entry.created_at,
                    entry.updated_at,
                    entry.title,
                    entry.model,
                    entry.message_count,
                    entry.snapshot_mtime_ms,
                    entry.snapshot_size,
                    entry.metadata_json,
                    indexed_at,
                ],
            )
            .with_context(|| format!("failed to catalog session {}", entry.session_id))?;
        }
        tx.commit().context("failed to commit session catalog")?;
        Ok(())
    }

    /// The whole catalog, newest session first. `None` when it has never been
    /// written (the caller builds it from the store).
    pub fn session_catalog(&self) -> Result<Option<Vec<SessionCatalogEntry>>> {
        let conn = self.conn()?;
        // MAX() always yields one row; an empty table yields NULL, which
        // the Option<i64> column type reads as None (a never-written catalog).
        let written: Option<i64> = conn
            .query_row("SELECT MAX(indexed_at) FROM session_catalog", [], |row| {
                row.get::<_, Option<i64>>(0)
            })
            .context("failed to read session catalog stamp")?;
        if written.is_none() {
            return Ok(None);
        }
        let mut stmt = conn
            .prepare(
                "SELECT session_id, workspace, archived, created_at, updated_at, title, model,
                        message_count, snapshot_mtime_ms, snapshot_size, metadata_json
                 FROM session_catalog
                 ORDER BY updated_at DESC, session_id",
            )
            .context("failed to prepare session_catalog read")?;
        let entries = stmt
            .query_map([], |row| {
                Ok(SessionCatalogEntry {
                    session_id: row.get(0)?,
                    workspace: row.get(1)?,
                    archived: i64_to_bool(row.get(2)?),
                    created_at: row.get(3)?,
                    updated_at: row.get(4)?,
                    title: row.get(5)?,
                    model: row.get(6)?,
                    message_count: row.get(7)?,
                    snapshot_mtime_ms: row.get(8)?,
                    snapshot_size: row.get(9)?,
                    metadata_json: row.get(10)?,
                })
            })
            .context("failed to query session_catalog")?
            .collect::<std::result::Result<Vec<_>, _>>()
            .context("failed to read session_catalog rows")?;
        Ok(Some(entries))
    }

    /// Whether the catalog still mirrors the snapshot files `on_disk` lists.
    /// Fresh means the same session ids with the same (mtime, size) on both
    /// sides: a snapshot rewritten since the catalog was written, a file the
    /// catalog has never seen, and a row whose file is gone are each stale.
    ///
    /// A catalog with no rows — never written, or written over an empty
    /// store, which `MAX(indexed_at)` cannot tell apart — mirrors an empty
    /// `on_disk` and nothing else: fresh with nothing to list, stale as soon
    /// as a file appears.
    pub fn session_catalog_is_fresh(&self, on_disk: &[SessionCatalogStamp]) -> Result<bool> {
        type Stamp = (String, i64, i64);
        let flatten = |stamp: &SessionCatalogStamp| {
            (
                stamp.session_id.clone(),
                stamp.snapshot_mtime_ms,
                stamp.snapshot_size,
            )
        };
        let conn = self.conn()?;
        let written: Option<i64> = conn
            .query_row("SELECT MAX(indexed_at) FROM session_catalog", [], |row| {
                row.get::<_, Option<i64>>(0)
            })
            .context("failed to read session catalog stamp")?;
        if written.is_none() {
            return Ok(on_disk.is_empty());
        }
        let mut stmt = conn
            .prepare("SELECT session_id, snapshot_mtime_ms, snapshot_size FROM session_catalog")
            .context("failed to prepare session_catalog stamps")?;
        let indexed = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            })
            .context("failed to query session_catalog stamps")?
            .collect::<std::result::Result<std::collections::HashSet<Stamp>, _>>()
            .context("failed to read session_catalog stamps")?;
        let disk: std::collections::HashSet<Stamp> = on_disk.iter().map(flatten).collect();
        Ok(indexed == disk)
    }
}

/// One workspace row in the desktop hot-list index.
#[derive(Debug, Clone)]
pub struct IndexedWorkspace {
    pub workspace: String,
    pub session_count: usize,
    /// Unix microseconds of the most recently updated session in this workspace.
    pub last_session_updated_at: i64,
    /// Unix seconds of the scan's start that wrote this row (see
    /// [`StateStore::workspace_index_is_fresh`]).
    pub indexed_at: i64,
    /// The most recent `RECENT_SESSIONS_PER_WORKSPACE` sessions, newest first.
    pub recent_sessions: Vec<IndexedSession>,
}

/// One recent-session row: what a collapsed sidebar row needs, nothing more.
/// The transcript, turns and items stay in the session files — a row that is
/// expanded reads them the way it always did.
#[derive(Debug, Clone)]
pub struct IndexedSession {
    pub id: String,
    pub title: String,
    pub preview: String,
    pub model: String,
    pub mode: String,
    pub archived: bool,
    /// Unix microseconds: the session's `updated_at` at chrono's native
    /// precision, so the round trip is lossless (seconds reordered rows that
    /// shared a second; milliseconds still disagreed with the file scan's
    /// JSON in the sub-millisecond digits — both found by the e2e diff).
    pub updated_at: i64,
    pub latest_turn_id: Option<String>,
    pub latest_turn_status: Option<String>,
}

/// One saved session's row in the session catalog (state.db v4): the
/// `SessionMetadata` a listing surface reads, cached as the snapshot file
/// last wrote it, keyed by the file's (mtime, size) generation. Derived and
/// re-queryable — the saved-session files stay authoritative.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionCatalogEntry {
    pub session_id: String,
    /// Workspace path the snapshot names, for scoped listings.
    pub workspace: String,
    pub archived: bool,
    /// Unix seconds.
    pub created_at: i64,
    /// Unix seconds.
    pub updated_at: i64,
    pub title: String,
    pub model: String,
    pub message_count: i64,
    /// The snapshot file's (mtime, size) when the row was written — the
    /// generation [`StateStore::session_catalog_is_fresh`] compares.
    pub snapshot_mtime_ms: i64,
    pub snapshot_size: i64,
    /// The whole `SessionMetadata`, serialized by the writer that read the
    /// snapshot: a listing never re-parses a file to show one.
    pub metadata_json: String,
}

/// One snapshot file's generation as the catalog records it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionCatalogStamp {
    pub session_id: String,
    pub snapshot_mtime_ms: i64,
    pub snapshot_size: i64,
}

/// How many recent sessions each workspace keeps in the hot-list index.
pub const RECENT_SESSIONS_PER_WORKSPACE: usize = 5;

fn default_state_db_path() -> PathBuf {
    // Same home-override convention as `codesmith_config::codesmith_home`.
    if let Ok(val) = std::env::var("CODESMITH_HOME") {
        let trimmed = val.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed).join("state.db");
        }
    }
    resolve_state_db_path(codesmith_config::codesmith_home().ok())
}

/// Resolve `~/.codesmith/state.db`, falling back to a relative path when the
/// home directory cannot be determined.
fn resolve_state_db_path(home: Option<PathBuf>) -> PathBuf {
    // `home` is `codesmith_home()`'s output — already `~/.codesmith` — so
    // joining ".codesmith" again double-nested to
    // `~/.codesmith/.codesmith/state.db`, silently ignoring any pre-existing
    // state file (persisted thread history appeared lost).
    let Some(home) = home else {
        return PathBuf::from(".codesmith").join("state.db");
    };
    home.join("state.db")
}

/// One `workspace_models` row off a `SELECT workspace, main_model,
/// worker_model, updated_at` query.
fn workspace_model_of_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<WorkspaceModel> {
    Ok(WorkspaceModel {
        workspace: row.get(0)?,
        main_model: row.get(1)?,
        worker_model: row.get(2)?,
        updated_at: row.get(3)?,
    })
}

fn bool_to_i64(value: bool) -> i64 {
    if value { 1 } else { 0 }
}

fn i64_to_bool(value: i64) -> bool {
    value != 0
}

fn thread_status_to_str(status: &ThreadStatus) -> &'static str {
    match status {
        ThreadStatus::Running => "running",
        ThreadStatus::Idle => "idle",
        ThreadStatus::Completed => "completed",
        ThreadStatus::Failed => "failed",
        ThreadStatus::Paused => "paused",
        ThreadStatus::Archived => "archived",
    }
}

fn thread_status_from_str(value: &str) -> ThreadStatus {
    match value {
        "running" => ThreadStatus::Running,
        "idle" => ThreadStatus::Idle,
        "completed" => ThreadStatus::Completed,
        "failed" => ThreadStatus::Failed,
        "paused" => ThreadStatus::Paused,
        "archived" => ThreadStatus::Archived,
        // Tolerant read (D1): unknown values keep a row loadable, but schema
        // drift must be observable rather than silently relabeled.
        _ => {
            tracing::warn!("unknown thread status {value:?} in state db; defaulting to idle");
            ThreadStatus::Idle
        }
    }
}

fn session_source_to_str(source: &SessionSource) -> &'static str {
    match source {
        SessionSource::Interactive => "interactive",
        SessionSource::Resume => "resume",
        SessionSource::Fork => "fork",
        SessionSource::Api => "api",
        SessionSource::Unknown => "unknown",
    }
}

fn session_source_from_str(value: &str) -> SessionSource {
    match value {
        "interactive" => SessionSource::Interactive,
        "resume" => SessionSource::Resume,
        "fork" => SessionSource::Fork,
        "api" => SessionSource::Api,
        _ => SessionSource::Unknown,
    }
}

fn path_to_opt_string(path: Option<&Path>) -> Option<String> {
    path.map(|p| p.display().to_string())
}

/// Decode a checkpoint `state_json` column, failing loudly on corrupt JSON.
/// Silently substituting `Null` would let a caller restore a checkpoint whose
/// state was wiped with no error — inconsistent with `item_json` handling.
fn parse_checkpoint_state(state_json: &str) -> rusqlite::Result<Value> {
    serde_json::from_str(state_json).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(2, rusqlite::types::Type::Text, Box::new(err))
    })
}

fn job_state_status_to_str(status: &JobStateStatus) -> &'static str {
    match status {
        JobStateStatus::Queued => "queued",
        JobStateStatus::Running => "running",
        JobStateStatus::Paused => "paused",
        JobStateStatus::Completed => "completed",
        JobStateStatus::Failed => "failed",
        JobStateStatus::Cancelled => "cancelled",
    }
}

fn job_state_status_from_str(value: &str) -> JobStateStatus {
    match value {
        "queued" => JobStateStatus::Queued,
        "running" => JobStateStatus::Running,
        "paused" => JobStateStatus::Paused,
        "completed" => JobStateStatus::Completed,
        "failed" => JobStateStatus::Failed,
        "cancelled" => JobStateStatus::Cancelled,
        // Tolerant read (D1): see `thread_status_from_str`.
        _ => {
            tracing::warn!("unknown job state status {value:?} in state db; defaulting to queued");
            JobStateStatus::Queued
        }
    }
}

fn row_to_thread(row: &rusqlite::Row<'_>) -> rusqlite::Result<ThreadMetadata> {
    let status_raw: String = row.get(6)?;
    let source_raw: String = row.get(10)?;
    let path: Option<String> = row.get(7)?;
    Ok(ThreadMetadata {
        id: row.get(0)?,
        preview: row.get(1)?,
        ephemeral: i64_to_bool(row.get(2)?),
        model_provider: row.get(3)?,
        created_at: row.get(4)?,
        updated_at: row.get(5)?,
        status: thread_status_from_str(&status_raw),
        path: path.map(PathBuf::from),
        cwd: PathBuf::from(row.get::<_, String>(8)?),
        cli_version: row.get(9)?,
        source: session_source_from_str(&source_raw),
        name: row.get(11)?,
        sandbox_policy: row.get(12)?,
        approval_mode: row.get(13)?,
        archived: i64_to_bool(row.get(14)?),
        archived_at: row.get(15)?,
        git_sha: row.get(16)?,
        git_branch: row.get(17)?,
        git_origin_url: row.get(18)?,
        memory_mode: row.get(19)?,
        current_leaf_id: row.get(20)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn indexed_session(id: &str, updated_at: i64) -> IndexedSession {
        IndexedSession {
            id: id.to_string(),
            title: format!("title {id}"),
            preview: format!("preview {id}"),
            model: "test-model".to_string(),
            mode: "agent".to_string(),
            archived: false,
            updated_at,
            latest_turn_id: Some(format!("turn_{id}")),
            latest_turn_status: Some("completed".to_string()),
        }
    }

    /// The per-workspace model preferences (v0.14.0): a fresh database
    /// carries the step (and reports the release-numbered version), a v4
    /// database gains the table on reopen, and the rows round-trip — one
    /// per canonical path, a preference with neither model removes it, and
    /// blank input is refused before anything is written.
    #[test]
    fn workspace_models_round_trip_and_the_schema_steps_to_0_14_0() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("state.db");
        let store = StateStore::open(Some(path.clone())).expect("open");
        assert_eq!(
            store.user_version().expect("version"),
            SCHEMA_VERSION,
            "a fresh database carries the 0.14.0 step"
        );
        assert_eq!(SCHEMA_VERSION, 14_000, "0.14.0 in SQLite's encoding");
        assert!(store.list_workspace_models().expect("list").is_empty());

        let stored = store
            .upsert_workspace_model(&WorkspaceModel {
                workspace: "/ws/alpha".to_string(),
                main_model: Some(" alpha ".to_string()),
                worker_model: Some("   ".to_string()),
                updated_at: 0,
            })
            .expect("write");
        assert_eq!(
            stored,
            Some(WorkspaceModel {
                workspace: "/ws/alpha".to_string(),
                main_model: Some("alpha".to_string()),
                worker_model: None,
                updated_at: stored.as_ref().map_or(0, |row| row.updated_at),
            }),
            "ids are trimmed and a blank one reads as unset"
        );
        assert!(
            store
                .upsert_workspace_model(&WorkspaceModel {
                    workspace: "/ws/beta".to_string(),
                    main_model: None,
                    worker_model: Some("beta-worker".to_string()),
                    updated_at: 0,
                })
                .expect("write beta")
                .is_some()
        );
        let listed = store.list_workspace_models().expect("list");
        assert_eq!(
            listed
                .iter()
                .map(|row| row.workspace.as_str())
                .collect::<Vec<_>>(),
            vec!["/ws/alpha", "/ws/beta"],
            "path order"
        );
        assert_eq!(
            store
                .workspace_model("/ws/beta")
                .expect("lookup")
                .and_then(|row| row.worker_model),
            Some("beta-worker".to_string())
        );
        assert!(
            store
                .workspace_model("/ws/gamma")
                .expect("lookup")
                .is_none(),
            "an unconfigured workspace has no row"
        );

        // Clearing both removes the row; a blank workspace never writes.
        assert!(
            store
                .upsert_workspace_model(&WorkspaceModel {
                    workspace: "/ws/alpha".to_string(),
                    main_model: None,
                    worker_model: None,
                    updated_at: 0,
                })
                .expect("clear")
                .is_none()
        );
        assert!(
            store
                .workspace_model("/ws/alpha")
                .expect("lookup")
                .is_none()
        );
        assert!(
            store
                .upsert_workspace_model(&WorkspaceModel {
                    workspace: "  ".to_string(),
                    main_model: Some("x".to_string()),
                    worker_model: None,
                    updated_at: 0,
                })
                .is_err(),
            "a blank workspace is refused"
        );

        // A database last written by 0.13 (user_version 4, no table) gains
        // the step on reopen.
        drop(store);
        let conn = rusqlite::Connection::open(&path).expect("reopen");
        conn.execute_batch("DROP TABLE workspace_models; PRAGMA user_version = 4;")
            .expect("downgrade");
        drop(conn);
        let store = StateStore::open(Some(path)).expect("reopen");
        assert_eq!(store.user_version().expect("version"), SCHEMA_VERSION);
        assert!(store.list_workspace_models().expect("list").is_empty());
    }

    /// The desktop hot-list index: a whole-index replace round-trips, an
    /// empty index reads as "never written" so the caller rebuilds, and the
    /// freshness check flips on a newer session file, a new session, and a
    /// session deleted from disk.
    #[test]
    fn workspace_index_round_trips_and_reports_staleness() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = StateStore::open(Some(dir.path().join("state.db"))).expect("open");

        assert!(
            store.workspace_index().expect("read empty").is_none(),
            "a never-written index must read as None, not as an empty list"
        );
        assert!(!store.workspace_index_is_fresh(&[]).expect("fresh empty"));

        let indexed_at = 1_000;
        let workspaces = vec![IndexedWorkspace {
            workspace: "/ws/a".to_string(),
            session_count: 2,
            last_session_updated_at: 900,
            indexed_at,
            recent_sessions: vec![indexed_session("s1", 900), indexed_session("s2", 800)],
        }];
        store
            .replace_workspace_index(&workspaces, indexed_at)
            .expect("write");

        let read = store.workspace_index().expect("read").expect("some");
        assert_eq!(read.len(), 1);
        assert_eq!(read[0].workspace, "/ws/a");
        assert_eq!(read[0].session_count, 2);
        assert_eq!(read[0].recent_sessions.len(), 2);
        assert_eq!(read[0].recent_sessions[0].id, "s1");
        assert_eq!(
            read[0].recent_sessions[1].latest_turn_status.as_deref(),
            Some("completed")
        );

        let stamps = vec![("s1".to_string(), 900), ("s2".to_string(), 800)];
        assert!(
            store.workspace_index_is_fresh(&stamps).expect("fresh"),
            "unchanged files stay fresh"
        );
        assert!(
            !store
                .workspace_index_is_fresh(&[("s1".to_string(), 1_001)])
                .expect("stale"),
            "a session file newer than the index forces a rebuild"
        );
        assert!(
            !store
                .workspace_index_is_fresh(&[("s1".to_string(), 1_000), ("s2".to_string(), 1_000)])
                .expect("stale"),
            "a record stamped in the index's own second may postdate the scan — rebuild"
        );
        assert!(
            store
                .workspace_index_is_fresh(&[
                    stamps[0].clone(),
                    stamps[1].clone(),
                    ("s3".to_string(), 500)
                ])
                .expect("fresh"),
            "an older session the index never carried cannot enter a recent five — still fresh"
        );
        assert!(
            !store
                .workspace_index_is_fresh(&[
                    stamps[0].clone(),
                    stamps[1].clone(),
                    ("s3".to_string(), 1_050)
                ])
                .expect("stale"),
            "a NEW session (newer than the index) may enter a recent five — rebuild"
        );
        assert!(
            !store
                .workspace_index_is_fresh(&[stamps[0].clone()])
                .expect("stale"),
            "an indexed session gone from disk is stale"
        );

        // A second replace drops the workspace that is no longer in the input.
        store
            .replace_workspace_index(
                &[IndexedWorkspace {
                    workspace: "/ws/b".to_string(),
                    session_count: 1,
                    last_session_updated_at: 700,
                    indexed_at: 2_000,
                    recent_sessions: vec![indexed_session("s9", 700)],
                }],
                2_000,
            )
            .expect("rewrite");
        let read = store.workspace_index().expect("read").expect("some");
        assert_eq!(read.len(), 1);
        assert_eq!(read[0].workspace, "/ws/b");
    }

    /// The index must hand back the exact `updated_at` it was given, at
    /// wire precision: the desktop sorts rows by it, and a truncated round
    /// trip reordered rows that shared a second and disagreed with the file
    /// scan's JSON (both found by the e2e diff).
    #[test]
    fn workspace_index_preserves_sub_second_precision_and_order() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = StateStore::open(Some(dir.path().join("state.db"))).expect("open");
        // Three sessions inside one millisecond: only the microsecond
        // digits order them — the case a milliseconds column got wrong.
        let base = 1_700_000_000_000_000;
        let rows = vec![
            indexed_session("late", base + 901),
            indexed_session("early", base + 1),
            indexed_session("mid", base + 500),
        ];
        store
            .replace_workspace_index(
                &[IndexedWorkspace {
                    workspace: "/ws".to_string(),
                    session_count: 3,
                    last_session_updated_at: base + 901,
                    indexed_at: 1_700_000_001,
                    recent_sessions: rows.clone(),
                }],
                1_700_000_001,
            )
            .expect("write");
        let read = store.workspace_index().expect("read").expect("some");
        let sessions = &read[0].recent_sessions;
        // Stored order (position) is what the reader returns; the caller
        // sorts by updated_at. Both must carry the exact millisecond stamps.
        assert_eq!(
            sessions.iter().map(|s| s.updated_at).collect::<Vec<_>>(),
            rows.iter().map(|s| s.updated_at).collect::<Vec<_>>(),
            "every microsecond stamp must round-trip exactly"
        );
        assert_eq!(read[0].last_session_updated_at, base + 901);
        let mut sorted: Vec<_> = sessions.iter().collect();
        sorted.sort_by_key(|s| std::cmp::Reverse(s.updated_at));
        assert_eq!(
            sorted.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(),
            vec!["late", "mid", "early"],
            "microsecond digits alone must order rows that share a millisecond"
        );
    }

    #[test]
    fn unknown_status_strings_fall_back_to_their_default() {
        assert!(matches!(
            thread_status_from_str("hibernating"),
            ThreadStatus::Idle
        ));
        assert!(matches!(
            job_state_status_from_str("vanishing"),
            JobStateStatus::Queued
        ));
    }

    fn test_thread(id: &str) -> ThreadMetadata {
        let now = chrono::Utc::now().timestamp();
        ThreadMetadata {
            id: id.to_string(),
            preview: "test".to_string(),
            ephemeral: false,
            model_provider: "deepseek".to_string(),
            created_at: now,
            updated_at: now,
            status: ThreadStatus::Running,
            path: None,
            cwd: std::path::PathBuf::from("/tmp/project"),
            cli_version: "0.0.0-test".to_string(),
            source: SessionSource::Interactive,
            name: None,
            sandbox_policy: None,
            approval_mode: None,
            archived: false,
            archived_at: None,
            git_sha: None,
            git_branch: None,
            git_origin_url: None,
            memory_mode: None,
            current_leaf_id: None,
        }
    }

    #[test]
    fn delete_thread_cascades_to_messages_and_checkpoints() {
        // Regression guard for the schema's ON DELETE CASCADE clauses.
        // libsqlite3-sys (bundled) compiles SQLite with
        // SQLITE_DEFAULT_FOREIGN_KEYS=1, so cascade works today — but that
        // is a build default, not a contract; switching rusqlite to a
        // system SQLite (or a bundled-config change) silently flips FK
        // enforcement OFF and `delete_thread` would orphan rows forever.
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = StateStore::open(Some(tmp.path().join("cascade.db"))).expect("open");
        store
            .upsert_thread(&test_thread("t-cascade"))
            .expect("upsert");

        store
            .append_message("t-cascade", "user", "hello", None)
            .expect("append message");
        store
            .save_checkpoint("t-cascade", "cp1", &serde_json::json!({"k": 1}))
            .expect("checkpoint");

        store.delete_thread("t-cascade").expect("delete");

        // The public listing APIs anchor on threads.current_leaf_id, so they
        // return empty once the thread row is gone regardless — the defect
        // this guards against is orphaned ROWS still in the tables. Count
        // them directly.
        let conn = store.conn().expect("conn");
        let msgs: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE thread_id = 't-cascade'",
                [],
                |r| r.get(0),
            )
            .expect("count messages");
        let cps: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM checkpoints WHERE thread_id = 't-cascade'",
                [],
                |r| r.get(0),
            )
            .expect("count checkpoints");
        assert!(
            msgs == 0 && cps == 0,
            "delete_thread must cascade; {} message rows / {} checkpoint rows remain",
            msgs,
            cps
        );
    }

    #[test]
    fn connections_enable_wal_journal_mode() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = StateStore::open(Some(tmp.path().join("wal.db"))).expect("open");
        let conn = store.conn().expect("conn");
        let mode: String = conn
            .query_row("PRAGMA journal_mode;", [], |r| r.get(0))
            .expect("journal mode");
        assert_eq!(
            mode.to_lowercase(),
            "wal",
            "state db should run in WAL mode for concurrent readers/writers"
        );
    }

    /// One connection per store, for the store's life: under WAL the `-wal`
    /// file lives while a connection is open and is checkpointed into the
    /// database — and removed — when the last one closes. The store that
    /// opened a connection per call paid that close on every write.
    #[test]
    fn one_connection_per_store_checkpoints_only_on_drop() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("state.db");
        let wal = tmp.path().join("state.db-wal");
        {
            let store = StateStore::open(Some(path.clone())).expect("open");
            store
                .upsert_thread(&test_thread("t-lived"))
                .expect("upsert");
            assert!(
                wal.exists(),
                "an open connection keeps its WAL on disk between calls"
            );
            // A clone shares the connection: what it writes lands in the
            // same database, and dropping the clone leaves the WAL in place.
            let clone = store.clone();
            clone
                .upsert_job(&JobStateRecord {
                    id: "j-lived".to_string(),
                    name: "job via a clone".to_string(),
                    status: JobStateStatus::Queued,
                    progress: None,
                    detail: None,
                    created_at: 1,
                    updated_at: 1,
                })
                .expect("upsert via clone");
            drop(clone);
            assert!(wal.exists(), "one live handle keeps the connection open");
        }
        assert!(
            !wal.exists(),
            "the last connection closing checkpoints and removes the WAL"
        );
        let store = StateStore::open(Some(path)).expect("reopen");
        assert!(store.get_thread("t-lived").expect("get").is_some());
        assert!(store.get_job("j-lived").expect("get").is_some());
    }

    /// A database the store creates is owner-only, and so are the WAL
    /// sidecars SQLite creates beside it (they take the main file's mode).
    /// An existing file's mode is left alone: tightening those is
    /// `codesmith update-inner`'s step.
    #[cfg(unix)]
    #[test]
    fn the_database_and_its_wal_sidecars_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("state.db");
        let mode = |name: &str| {
            std::fs::metadata(tmp.path().join(name))
                .unwrap_or_else(|err| panic!("stat {name}: {err}"))
                .permissions()
                .mode()
                & 0o777
        };
        let store = StateStore::open(Some(path.clone())).expect("open");
        store
            .upsert_thread(&test_thread("t-perms"))
            .expect("upsert");
        assert_eq!(mode("state.db"), 0o600);
        assert_eq!(
            mode("state.db-wal"),
            0o600,
            "the WAL takes the database's mode"
        );
        assert_eq!(
            mode("state.db-shm"),
            0o600,
            "the shm index takes the database's mode"
        );

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).expect("chmod");
        drop(store);
        let _store = StateStore::open(Some(path)).expect("reopen");
        assert_eq!(
            mode("state.db"),
            0o644,
            "a pre-existing file keeps its mode; the store tightens nothing"
        );
    }

    #[test]
    fn resolve_prefers_modern_codesmith_path() {
        // The helper receives `codesmith_home()` output (`~/.codesmith`),
        // not a raw home dir — feeding a raw home masked the old
        // double-nesting bug.
        let raw = tempfile::tempdir().expect("tempdir");
        let codesmith_home = raw.path().join(".codesmith");
        std::fs::create_dir_all(&codesmith_home).expect("mkdir modern");
        std::fs::write(codesmith_home.join("state.db"), b"").expect("touch db");

        let resolved = resolve_state_db_path(Some(codesmith_home.clone()));
        assert_eq!(resolved, codesmith_home.join("state.db"));
    }

    #[test]
    fn resolve_returns_primary_for_fresh_install() {
        let raw = tempfile::tempdir().expect("tempdir");
        let codesmith_home = raw.path().join(".codesmith");

        let resolved = resolve_state_db_path(Some(codesmith_home.clone()));
        assert_eq!(resolved, codesmith_home.join("state.db"));
    }

    #[test]
    fn resolve_without_home_dir_uses_relative_primary() {
        assert_eq!(
            resolve_state_db_path(None),
            PathBuf::from(".codesmith").join("state.db")
        );
    }

    #[test]
    fn available_models_replace_per_provider_in_order() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = StateStore::open(Some(tmp.path().join("state.db"))).expect("open");
        assert!(store.list_available_models().expect("list").is_empty());

        let row = |id: &str, name: Option<&str>, window: Option<i64>, vision| AvailableModel {
            // The write names the provider; the row's own copy is ignored.
            provider: String::new(),
            model_id: id.to_string(),
            display_name: name.map(str::to_string),
            context_window: window,
            vision,
            position: 0,
            updated_at: 0,
        };
        let deepseek = vec![
            row("deepseek-v4-flash", Some(" Flash "), Some(131072), false),
            row("deepseek-v4-pro", None, None, true),
        ];
        let written = store
            .replace_available_models("deepseek", &deepseek)
            .expect("write");
        assert_eq!(written.len(), 2);
        // Position is the list index; a blank display name and a zero
        // window are stored as absent; the write stamps the row's time.
        assert_eq!(written[0].provider, "deepseek");
        assert_eq!(written[0].position, 0);
        assert_eq!(written[0].display_name.as_deref(), Some("Flash"));
        assert_eq!(written[0].context_window, Some(131072));
        assert!(!written[0].vision);
        assert_eq!(written[1].position, 1);
        assert!(written[1].display_name.is_none());
        assert!(written[1].context_window.is_none());
        assert!(written[1].vision);
        assert!(written.iter().all(|model| model.updated_at > 0));

        // A second provider joins without touching the first; the whole
        // list is provider-ordered, each provider's rows in position order.
        store
            .replace_available_models("acme-gateway", &[row("acme-1", Some("Acme"), None, false)])
            .expect("write acme");
        let all = store.list_available_models().expect("list");
        let ids: Vec<(&str, &str)> = all
            .iter()
            .map(|model| (model.provider.as_str(), model.model_id.as_str()))
            .collect();
        assert_eq!(
            ids,
            vec![
                ("acme-gateway", "acme-1"),
                ("deepseek", "deepseek-v4-flash"),
                ("deepseek", "deepseek-v4-pro"),
            ]
        );

        // A shorter list drops the rows it no longer names; an empty one
        // clears the provider alone.
        let shrunk = store
            .replace_available_models("deepseek", &[row("deepseek-v4-pro", None, None, true)])
            .expect("shrink");
        assert_eq!(shrunk.len(), 1);
        assert_eq!(
            store
                .available_models_for("acme-gateway")
                .expect("acme")
                .len(),
            1,
            "other providers survive a provider's rewrite"
        );
        assert!(
            store
                .replace_available_models("deepseek", &[])
                .expect("clear")
                .is_empty()
        );

        // Rows the table could not hold distinctly are refused before the
        // write, and leave the catalog as it was.
        let twice = vec![row("x", None, None, false), row(" x ", None, None, false)];
        assert!(
            store
                .replace_available_models("acme-gateway", &twice)
                .is_err()
        );
        assert!(
            store
                .replace_available_models("acme-gateway", &[row("  ", None, None, false)])
                .is_err()
        );
        assert!(store.replace_available_models("  ", &[]).is_err());
        assert_eq!(
            store
                .available_models_for("acme-gateway")
                .expect("acme")
                .len(),
            1,
            "a refused write changes nothing"
        );
    }

    #[test]
    fn available_models_migrate_a_v2_database() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("state.db");
        // A database from before the catalog: schema at v2, no such table.
        {
            let store = StateStore::open(Some(path.clone())).expect("open");
            store
                .conn()
                .expect("conn")
                .execute_batch("DROP TABLE available_models; PRAGMA user_version = 2;")
                .expect("rewind");
        }
        let store = StateStore::open(Some(path)).expect("reopen");
        assert!(store.list_available_models().expect("list").is_empty());
    }

    #[test]
    fn session_catalog_round_trips_and_tracks_the_files() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = StateStore::open(Some(tmp.path().join("state.db"))).expect("open");
        assert_eq!(
            store.user_version().expect("version"),
            SCHEMA_VERSION,
            "a fresh database carries every step up to 0.14.0"
        );
        // Never written: the caller builds it from the store. With nothing on
        // disk there is nothing to build — an absent catalog mirrors an empty
        // store; a file the catalog never saw is stale.
        assert!(store.session_catalog().expect("catalog").is_none());
        assert!(store.session_catalog_is_fresh(&[]).expect("fresh"));
        assert!(
            !store
                .session_catalog_is_fresh(&[SessionCatalogStamp {
                    session_id: "s0".to_string(),
                    snapshot_mtime_ms: 1,
                    snapshot_size: 1,
                }])
                .expect("stale")
        );

        let entry = |id: &str, title: &str, updated_at: i64| SessionCatalogEntry {
            session_id: id.to_string(),
            workspace: "/ws".to_string(),
            archived: false,
            created_at: 1,
            updated_at,
            title: title.to_string(),
            model: "m".to_string(),
            message_count: 2,
            snapshot_mtime_ms: 10,
            snapshot_size: 20,
            metadata_json: format!("{{\"id\":\"{id}\"}}"),
        };
        let stamp = |id: &str, mtime_ms: i64, size: i64| SessionCatalogStamp {
            session_id: id.to_string(),
            snapshot_mtime_ms: mtime_ms,
            snapshot_size: size,
        };
        store
            .replace_session_catalog(&[entry("s1", "one", 1), entry("s2", "two", 2)], 100)
            .expect("replace");

        let catalog = store.session_catalog().expect("catalog").expect("written");
        assert_eq!(
            catalog
                .iter()
                .map(|e| e.session_id.as_str())
                .collect::<Vec<_>>(),
            ["s2", "s1"]
        );
        assert!(catalog[0].metadata_json.contains("s2"));

        // The files as indexed: fresh. A rewritten snapshot (same id, new
        // size), a file the catalog never saw, and a row whose file is gone
        // are each stale.
        let on_disk = [stamp("s1", 10, 20), stamp("s2", 10, 20)];
        assert!(store.session_catalog_is_fresh(&on_disk).expect("fresh"));
        assert!(
            !store
                .session_catalog_is_fresh(&[stamp("s1", 10, 21), stamp("s2", 10, 20)])
                .expect("stale")
        );
        assert!(
            !store
                .session_catalog_is_fresh(&[
                    stamp("s1", 10, 20),
                    stamp("s2", 10, 20),
                    stamp("s3", 1, 1)
                ])
                .expect("stale")
        );
        assert!(
            !store
                .session_catalog_is_fresh(&[stamp("s1", 10, 20)])
                .expect("stale")
        );

        // A rebuild replaces the whole index: s2's row goes with its file.
        store
            .replace_session_catalog(&[entry("s1", "one renamed", 3)], 200)
            .expect("replace again");
        let catalog = store.session_catalog().expect("catalog").expect("written");
        assert_eq!(catalog.len(), 1);
        assert_eq!(catalog[0].title, "one renamed");
        assert!(
            store
                .session_catalog_is_fresh(&[stamp("s1", 10, 20)])
                .expect("fresh")
        );

        // Written over an empty store, the catalog reads as never written
        // (`MAX(indexed_at)` is NULL) and still counts as fresh: an empty
        // mirror of an empty directory, not a rebuild on every listing.
        store.replace_session_catalog(&[], 300).expect("emptied");
        assert!(store.session_catalog().expect("catalog").is_none());
        assert!(store.session_catalog_is_fresh(&[]).expect("fresh"));
        assert!(
            !store
                .session_catalog_is_fresh(&[stamp("s2", 10, 20)])
                .expect("stale")
        );
    }

    #[test]
    fn session_catalog_migrates_a_v3_database() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("state.db");
        // A database from before the catalog: schema at v3, no such table.
        {
            let store = StateStore::open(Some(path.clone())).expect("open");
            store
                .conn()
                .expect("conn")
                .execute_batch("DROP TABLE session_catalog; PRAGMA user_version = 3;")
                .expect("rewind");
        }
        let store = StateStore::open(Some(path)).expect("reopen");
        assert_eq!(
            store.user_version().expect("version"),
            SCHEMA_VERSION,
            "the rewind replays v4 and the 0.14.0 step alike"
        );
        assert!(store.session_catalog().expect("catalog").is_none());
    }

    #[test]
    fn memory_mode_round_trips_and_missing_thread_fails_loud() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = StateStore::open(Some(tmp.path().join("memory.db"))).expect("open");
        store.upsert_thread(&test_thread("t-mem")).expect("upsert");

        assert_eq!(store.get_thread_memory_mode("t-mem").expect("get"), None);
        store
            .set_thread_memory_mode("t-mem", Some("local"))
            .expect("set");
        assert_eq!(
            store.get_thread_memory_mode("t-mem").expect("get"),
            Some("local".to_string())
        );
        store.set_thread_memory_mode("t-mem", None).expect("clear");
        assert_eq!(store.get_thread_memory_mode("t-mem").expect("get"), None);

        // Missing thread: the setter fails loud, the getter reports absence.
        assert!(
            store
                .set_thread_memory_mode("t-missing", Some("local"))
                .is_err()
        );
        assert_eq!(
            store.get_thread_memory_mode("t-missing").expect("get"),
            None
        );
    }

    fn dyn_tool(position: i64, name: &str) -> DynamicToolRecord {
        DynamicToolRecord {
            position,
            name: name.to_string(),
            description: Some(format!("tool {name}")),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {"x": {"type": "integer"}}
            }),
        }
    }

    #[test]
    fn dynamic_tools_persist_replace_and_clear() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = StateStore::open(Some(tmp.path().join("tools.db"))).expect("open");
        store
            .upsert_thread(&test_thread("t-tools"))
            .expect("upsert");

        // Nothing registered yet; an unknown thread lists empty.
        assert!(store.get_dynamic_tools("t-tools").expect("get").is_empty());
        assert!(
            store
                .get_dynamic_tools("t-missing")
                .expect("get")
                .is_empty()
        );

        // Inserted out of position order; reads come back position-ordered.
        store
            .persist_dynamic_tools("t-tools", &[dyn_tool(1, "beta"), dyn_tool(0, "alpha")])
            .expect("persist");
        let tools = store.get_dynamic_tools("t-tools").expect("get");
        assert_eq!(
            tools.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(),
            ["alpha", "beta"]
        );
        assert_eq!(tools[0].description.as_deref(), Some("tool alpha"));
        assert_eq!(
            tools[0].input_schema,
            serde_json::json!({"type": "object", "properties": {"x": {"type": "integer"}}})
        );

        // Persisting replaces the whole set.
        store
            .persist_dynamic_tools("t-tools", &[dyn_tool(0, "gamma")])
            .expect("replace");
        let tools = store.get_dynamic_tools("t-tools").expect("get");
        assert_eq!(
            tools.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(),
            ["gamma"]
        );

        // An empty list clears.
        store
            .persist_dynamic_tools("t-tools", &[])
            .expect("clear with empty list");
        assert!(store.get_dynamic_tools("t-tools").expect("get").is_empty());

        // The FK on thread_id makes persisting for an unknown thread fail loud.
        assert!(
            store
                .persist_dynamic_tools("t-missing", &[dyn_tool(0, "x")])
                .is_err()
        );
    }

    /// A legacy `messages` table (no `parent_entry_id` yet) is backfilled
    /// on first open. The predecessor was keyed on second-granularity
    /// `created_at`, so two messages written in the same second (a tool call
    /// and its result) got no parent, and the branch was cut there.
    #[test]
    fn legacy_backfill_links_same_second_messages() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("legacy.db");
        {
            let store = StateStore::open(Some(path.clone())).expect("open");
            store.upsert_thread(&test_thread("t")).expect("upsert");
            for text in ["one", "two", "three"] {
                store
                    .append_message("t", "user", text, None)
                    .expect("append");
            }
        }
        {
            // Back to the legacy shape: no parent column, one shared second,
            // and the pre-migration schema version (the backfill only runs
            // at `user_version` 0).
            let db = rusqlite::Connection::open(&path).expect("open");
            db.execute_batch(
                "UPDATE messages SET created_at = 100;
                 DROP INDEX IF EXISTS idx_messages_parent_entry_id;
                 ALTER TABLE messages DROP COLUMN parent_entry_id;
                 PRAGMA user_version = 0;",
            )
            .expect("legacy shape");
        }

        let store = StateStore::open(Some(path)).expect("reopen");
        let msgs = store.list_messages("t", None).expect("list");
        assert_eq!(
            msgs.iter().map(|m| m.content.as_str()).collect::<Vec<_>>(),
            ["one", "two", "three"]
        );
    }

    #[test]
    fn append_chain_links_parents_and_lists_branch_and_leaves() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = StateStore::open(Some(tmp.path().join("msgs.db"))).expect("open");
        store.upsert_thread(&test_thread("t-msgs")).expect("upsert");

        let m1 = store
            .append_message("t-msgs", "user", "one", None)
            .expect("append");
        let item = serde_json::json!({"kind": "tool_call", "name": "ls"});
        let m2 = store
            .append_message("t-msgs", "assistant", "two", Some(item.clone()))
            .expect("append");
        let m3 = store
            .append_message("t-msgs", "user", "three", None)
            .expect("append");

        // Chronological order, parent chaining, item round-trip.
        let msgs = store.list_messages("t-msgs", None).expect("list");
        assert_eq!(
            msgs.iter().map(|m| m.content.as_str()).collect::<Vec<_>>(),
            ["one", "two", "three"]
        );
        assert_eq!(msgs[0].parent_entry_id, None);
        assert_eq!(msgs[1].parent_entry_id, Some(m1));
        assert_eq!(msgs[2].parent_entry_id, Some(m2));
        assert_eq!(msgs[1].item, Some(item));
        assert_eq!(msgs[2].item, None);

        // A linear chain has exactly one leaf: the last message.
        let leaves = store.list_leaf_messages("t-msgs").expect("leaves");
        assert_eq!(leaves.len(), 1);
        assert_eq!(leaves[0].id, m3);

        // limit caps the ancestor walk but always keeps the leaf.
        let head = store.list_messages("t-msgs", Some(2)).expect("list limit");
        assert_eq!(
            head.iter().map(|m| m.content.as_str()).collect::<Vec<_>>(),
            ["two", "three"]
        );

        // A thread with no messages lists empty.
        store
            .upsert_thread(&test_thread("t-empty"))
            .expect("upsert");
        assert!(
            store
                .list_messages("t-empty", None)
                .expect("list")
                .is_empty()
        );
        assert!(
            store
                .list_leaf_messages("t-empty")
                .expect("leaves")
                .is_empty()
        );
    }

    #[test]
    fn fork_at_message_creates_branch_and_moves_current_leaf() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = StateStore::open(Some(tmp.path().join("fork.db"))).expect("open");
        store.upsert_thread(&test_thread("t-fork")).expect("upsert");

        let m1 = store
            .append_message("t-fork", "user", "one", None)
            .expect("append");
        let m2 = store
            .append_message("t-fork", "assistant", "two", None)
            .expect("append");
        let m3 = store
            .append_message("t-fork", "user", "three", None)
            .expect("append");

        let fork_item = serde_json::json!({"kind": "fork"});
        let f = store
            .fork_at_message(m1, "user", "forked", Some(fork_item.clone()))
            .expect("fork");

        // The branch walk follows the fork, not the old chain.
        let msgs = store.list_messages("t-fork", None).expect("list");
        assert_eq!(
            msgs.iter().map(|m| m.content.as_str()).collect::<Vec<_>>(),
            ["one", "forked"]
        );
        assert_eq!(msgs[1].parent_entry_id, Some(m1));
        assert_eq!(msgs[1].item, Some(fork_item));
        assert_eq!(
            store
                .get_thread("t-fork")
                .expect("get thread")
                .expect("thread exists")
                .current_leaf_id,
            Some(f)
        );

        // Both the old chain tip and the fork message are leaves now.
        let leaf_ids: Vec<i64> = store
            .list_leaf_messages("t-fork")
            .expect("leaves")
            .iter()
            .map(|m| m.id)
            .collect();
        assert!(leaf_ids.contains(&m3));
        assert!(leaf_ids.contains(&f));
        assert!(!leaf_ids.contains(&m1));
        assert!(!leaf_ids.contains(&m2));

        // Forking at an unknown message fails loud.
        assert!(store.fork_at_message(999_999, "user", "x", None).is_err());
    }

    #[test]
    fn clear_messages_empties_thread_and_resets_leaf() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = StateStore::open(Some(tmp.path().join("clear.db"))).expect("open");
        store
            .upsert_thread(&test_thread("t-clear"))
            .expect("upsert");

        store
            .append_message("t-clear", "user", "one", None)
            .expect("append");
        store
            .append_message("t-clear", "assistant", "two", None)
            .expect("append");

        assert_eq!(store.clear_messages("t-clear").expect("clear"), 2);
        assert!(
            store
                .list_messages("t-clear", None)
                .expect("list")
                .is_empty()
        );
        assert!(
            store
                .list_leaf_messages("t-clear")
                .expect("leaves")
                .is_empty()
        );
        assert_eq!(
            store
                .get_thread("t-clear")
                .expect("get thread")
                .expect("thread exists")
                .current_leaf_id,
            None
        );

        // Clearing again is a no-op, and an unknown thread clears nothing
        // without error.
        assert_eq!(store.clear_messages("t-clear").expect("clear again"), 0);
        assert_eq!(store.clear_messages("t-missing").expect("clear missing"), 0);
    }

    #[test]
    fn checkpoint_save_load_list_delete_cycle() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = StateStore::open(Some(tmp.path().join("cp.db"))).expect("open");
        store.upsert_thread(&test_thread("t-cp")).expect("upsert");

        // Nothing saved yet: a named id and "latest" both report absence.
        assert!(
            store
                .load_checkpoint("t-cp", Some("cp1"))
                .expect("load")
                .is_none()
        );
        assert!(
            store
                .load_checkpoint("t-cp", None)
                .expect("load latest")
                .is_none()
        );
        assert!(
            store
                .list_checkpoints("t-cp", None)
                .expect("list")
                .is_empty()
        );

        store
            .save_checkpoint("t-cp", "cp1", &serde_json::json!({"v": 1}))
            .expect("save");
        store
            .save_checkpoint("t-cp", "cp2", &serde_json::json!({"v": 2}))
            .expect("save");

        // created_at is second-granular; pin distinct timestamps so
        // "latest" and list ordering are deterministic. The guard is scoped:
        // a store call under a live guard would deadlock on the mutex.
        {
            let conn = store.conn().expect("conn");
            conn.execute(
                "UPDATE checkpoints SET created_at = 100 WHERE checkpoint_id = 'cp1'",
                [],
            )
            .expect("pin cp1 timestamp");
            conn.execute(
                "UPDATE checkpoints SET created_at = 200 WHERE checkpoint_id = 'cp2'",
                [],
            )
            .expect("pin cp2 timestamp");
        }

        let latest = store
            .load_checkpoint("t-cp", None)
            .expect("load latest")
            .expect("checkpoint exists");
        assert_eq!(latest.thread_id, "t-cp");
        assert_eq!(latest.checkpoint_id, "cp2");
        assert_eq!(latest.state, serde_json::json!({"v": 2}));
        assert_eq!(latest.created_at, 200);

        let cp1 = store
            .load_checkpoint("t-cp", Some("cp1"))
            .expect("load")
            .expect("checkpoint exists");
        assert_eq!(cp1.state, serde_json::json!({"v": 1}));

        // Newest first, limit respected.
        let listed: Vec<String> = store
            .list_checkpoints("t-cp", None)
            .expect("list")
            .iter()
            .map(|c| c.checkpoint_id.clone())
            .collect();
        assert_eq!(listed, ["cp2", "cp1"]);
        let limited = store.list_checkpoints("t-cp", Some(1)).expect("list limit");
        assert_eq!(limited.len(), 1);
        assert_eq!(limited[0].checkpoint_id, "cp2");

        // Saving an existing id overwrites its state in place.
        store
            .save_checkpoint("t-cp", "cp1", &serde_json::json!({"v": 3}))
            .expect("overwrite");
        assert_eq!(
            store
                .load_checkpoint("t-cp", Some("cp1"))
                .expect("load")
                .expect("checkpoint exists")
                .state,
            serde_json::json!({"v": 3})
        );
        assert_eq!(store.list_checkpoints("t-cp", None).expect("list").len(), 2);

        // Delete removes exactly that checkpoint; deleting again is a no-op.
        store.delete_checkpoint("t-cp", "cp1").expect("delete");
        assert!(
            store
                .load_checkpoint("t-cp", Some("cp1"))
                .expect("load")
                .is_none()
        );
        assert_eq!(store.list_checkpoints("t-cp", None).expect("list").len(), 1);
        store
            .delete_checkpoint("t-cp", "cp1")
            .expect("delete unknown");
    }

    #[test]
    fn corrupt_checkpoint_state_fails_loud_on_read() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = StateStore::open(Some(tmp.path().join("corrupt.db"))).expect("open");
        store
            .upsert_thread(&test_thread("t-corrupt"))
            .expect("upsert");

        // Plant a row with corrupt state_json, as a partial write or manual
        // edit could leave behind. Reads must fail rather than silently
        // substituting Null. The guard is scoped: a store call under a live
        // guard would deadlock on the mutex.
        {
            let conn = store.conn().expect("conn");
            conn.execute(
                "INSERT INTO checkpoints(thread_id, checkpoint_id, state_json, created_at) \
                 VALUES ('t-corrupt', 'cp', 'not json', 1)",
                [],
            )
            .expect("plant corrupt row");
        }

        assert!(store.load_checkpoint("t-corrupt", Some("cp")).is_err());
        assert!(store.load_checkpoint("t-corrupt", None).is_err());
        assert!(store.list_checkpoints("t-corrupt", None).is_err());
    }

    #[test]
    fn job_upsert_get_list_delete_cycle() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = StateStore::open(Some(tmp.path().join("jobs.db"))).expect("open");

        assert!(store.get_job("j1").expect("get").is_none());
        assert!(store.list_jobs(None).expect("list").is_empty());

        let j1 = JobStateRecord {
            id: "j1".to_string(),
            name: "job j1".to_string(),
            status: JobStateStatus::Queued,
            progress: None,
            detail: None,
            created_at: 1,
            updated_at: 100,
        };
        let j2 = JobStateRecord {
            id: "j2".to_string(),
            name: "job j2".to_string(),
            status: JobStateStatus::Running,
            progress: Some(42),
            detail: Some("compiling".to_string()),
            created_at: 1,
            updated_at: 200,
        };
        store.upsert_job(&j1).expect("upsert");
        store.upsert_job(&j2).expect("upsert");

        let got = store.get_job("j1").expect("get").expect("job exists");
        assert_eq!(got.name, "job j1");
        assert_eq!(got.status, JobStateStatus::Queued);
        assert_eq!(got.progress, None);
        assert_eq!(got.detail, None);
        assert_eq!(got.created_at, 1);
        assert_eq!(got.updated_at, 100);

        let got = store.get_job("j2").expect("get").expect("job exists");
        assert_eq!(got.status, JobStateStatus::Running);
        assert_eq!(got.progress, Some(42));
        assert_eq!(got.detail, Some("compiling".to_string()));

        // Upsert with the same id rewrites every column.
        store
            .upsert_job(&JobStateRecord {
                id: "j1".to_string(),
                name: "renamed".to_string(),
                status: JobStateStatus::Completed,
                progress: Some(100),
                detail: Some("done".to_string()),
                created_at: 2,
                updated_at: 300,
            })
            .expect("upsert update");
        let got = store.get_job("j1").expect("get").expect("job exists");
        assert_eq!(got.name, "renamed");
        assert_eq!(got.status, JobStateStatus::Completed);
        assert_eq!(got.progress, Some(100));
        assert_eq!(got.detail, Some("done".to_string()));
        assert_eq!(got.updated_at, 300);

        // Listing is updated_at DESC and limit-capped.
        let ids: Vec<String> = store
            .list_jobs(None)
            .expect("list")
            .iter()
            .map(|j| j.id.clone())
            .collect();
        assert_eq!(ids, ["j1", "j2"]);
        let limited = store.list_jobs(Some(1)).expect("list limit");
        assert_eq!(limited.len(), 1);
        assert_eq!(limited[0].id, "j1");

        // Delete removes exactly that job; deleting again is a no-op.
        store.delete_job("j1").expect("delete");
        assert!(store.get_job("j1").expect("get").is_none());
        store.delete_job("j1").expect("delete unknown");
        assert_eq!(store.list_jobs(None).expect("list").len(), 1);
    }
}
