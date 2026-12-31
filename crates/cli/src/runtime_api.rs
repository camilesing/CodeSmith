//! Runtime HTTP/SSE API for local DeepSeek automation.

use std::collections::HashSet;
use std::convert::Infallible;
use std::fs;
use std::net::{SocketAddr, UdpSocket};
use std::path::{Path as FsPath, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use async_stream::stream;
use axum::Router;
use axum::extract::{DefaultBodyLimit, FromRequest, Path, Query, Request, State};
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::Html;
use axum::response::Redirect;
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post, put};
use chrono::Utc;
use codesmith_protocol::runtime::{RUNTIME_EVENT_ENVELOPE_SCHEMA_VERSION, RuntimeEventEnvelope};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use tower_http::cors::{Any, CorsLayer};

use codesmith_agent_runtime::dependencies::ExternalTool;

use codesmith_agent::ModelRegistry;

use crate::automation_manager::{
    AutomationManager, AutomationRecord, AutomationRunRecord, AutomationSchedulerConfig,
    CreateAutomationRequest, SharedAutomationManager, UpdateAutomationRequest, spawn_scheduler,
};
use crate::config::{ApiProvider, Config};
use crate::media::base64_len;
use crate::runtime_threads::{
    CompactThreadRequest, CreateThreadRequest, EditQueuedRequest, EnqueueRequest, EnqueueResponse,
    ExternalApprovalDecision, GoalAction, QueuedItemRecord, RuntimeThreadManager,
    RuntimeThreadManagerConfig, SharedRuntimeThreadManager, StartTurnRequest, SteerTurnRequest,
    SubagentSummary, ThreadDetail, ThreadListFilter, ThreadRecord, TurnItemKind, TurnRecord,
    UpdateThreadRequest, UsageGroupBy, overlay_thread_with_session, project_saved_session_detail,
    thread_record_from_session_meta,
};
use crate::skill_state::SkillStateStore;
use crate::task_manager::{
    NewTaskRequest, SharedTaskManager, TaskManager, TaskManagerConfig, TaskRecord, TaskSummary,
    wrap_task_manager,
};
use codesmith_agent_runtime::mcp::{McpConfig, McpPool};
use codesmith_session::store::{SavedSession, SessionMetadata, default_sessions_dir};

#[derive(Clone)]
pub struct RuntimeApiState {
    config: Config,
    workspace: PathBuf,
    task_manager: SharedTaskManager,
    runtime_threads: SharedRuntimeThreadManager,
    cors_origins: Vec<String>,
    /// Shared session store (opened once; the per-endpoint
    /// `FileSessionStore::new` reopened the directory on every request).
    sessions: std::sync::Arc<codesmith_session::store::FileSessionStore>,
    /// `~/.codesmith/state.db`, opened once per process. Two derived
    /// indexes serve the listings: the desktop hot-list index (workspaces
    /// and each one's recent sessions, so `/v1/threads/summary` answers
    /// from SQLite instead of rescanning every session and runtime file)
    /// and the session catalog (every saved session's metadata, so the
    /// thread and session listings parse no snapshot file while it mirrors
    /// them — see `saved_sessions`). The files stay authoritative, and
    /// each index is rebuilt whenever a file is newer than its last write.
    /// `None` when the db cannot be opened: the listings then run the file
    /// scans they ran before. The same handle serves the available-models
    /// catalog (`/v1/models/catalog`), which is authored data, not an
    /// index: those endpoints refuse with 503 while it is `None` instead
    /// of degrading.
    state_store: Option<std::sync::Arc<codesmith_state::StateStore>>,
    mcp_config_path: PathBuf,
    automations: SharedAutomationManager,
    runtime_token: Option<String>,
    skill_state: Arc<Mutex<SkillStateStore>>,
    auth_required: bool,
    bind_host: String,
    bind_port: u16,
    mobile_enabled: bool,
}

#[derive(Debug, Clone)]
pub struct RuntimeApiOptions {
    pub host: String,
    pub port: u16,
    pub workers: usize,
    /// Additional CORS origins to allow on top of the built-in defaults
    /// (`http://localhost:{3000,1420}`, `http://127.0.0.1:{3000,1420}`,
    /// `tauri://localhost`). Populated by `--cors-origin` (repeatable),
    /// `CODESMITH_CORS_ORIGINS` (comma-separated), and `[runtime_api]
    /// cors_origins` in `config.toml`. Whalescale#255 / #561.
    pub cors_origins: Vec<String>,
    /// Optional bearer token required for `/v1/*` routes. If omitted here,
    /// `run_http_server` also checks `CODESMITH_RUNTIME_TOKEN`.
    pub auth_token: Option<String>,
    /// Allow `/v1/*` routes without auth when no token is configured.
    pub insecure_no_auth: bool,
    /// Enables the built-in mobile control page at `/mobile`.
    pub mobile: bool,
    /// Show a QR code for the mobile URL in the terminal.
    pub show_qr: bool,
}

impl Default for RuntimeApiOptions {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".to_string(),
            port: 7878,
            workers: 2,
            cors_origins: Vec::new(),
            auth_token: None,
            insecure_no_auth: false,
            mobile: false,
            show_qr: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ResolvedRuntimeAuth {
    token: Option<String>,
    generated: bool,
}

fn resolve_runtime_auth(
    cli_token: Option<String>,
    env_token: Option<String>,
    insecure_no_auth: bool,
) -> ResolvedRuntimeAuth {
    if let Some(token) = first_nonblank_token(cli_token).or_else(|| first_nonblank_token(env_token))
    {
        return ResolvedRuntimeAuth {
            token: Some(token),
            generated: false,
        };
    }
    if insecure_no_auth {
        return ResolvedRuntimeAuth {
            token: None,
            generated: false,
        };
    }
    ResolvedRuntimeAuth {
        token: Some(generate_runtime_token()),
        generated: true,
    }
}

fn first_nonblank_token(token: Option<String>) -> Option<String> {
    token
        .map(|token| token.trim().to_string())
        .filter(|token| !token.is_empty())
}

fn generate_runtime_token() -> String {
    format!(
        "dst_{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

#[derive(Debug, Deserialize)]
struct StreamTurnRequest {
    prompt: String,
    model: Option<String>,
    mode: Option<String>,
    workspace: Option<PathBuf>,
    allow_shell: Option<bool>,
    trust_mode: Option<bool>,
    auto_approve: Option<bool>,
}

#[derive(Debug, Serialize)]
struct HealthResponse {
    status: &'static str,
    service: &'static str,
    mode: &'static str,
}

#[derive(Debug, Serialize)]
struct SessionsResponse {
    sessions: Vec<SessionMetadata>,
}

#[derive(Debug, Serialize)]
struct SessionDetailResponse {
    metadata: SessionMetadata,
    messages: Vec<serde_json::Value>,
    system_prompt: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ResumeSessionRequest {
    model: Option<String>,
    mode: Option<String>,
}

#[derive(Debug, Serialize)]
struct ResumeSessionResponse {
    thread_id: String,
    session_id: String,
    message_count: usize,
    summary: String,
}

#[derive(Debug, Serialize)]
struct TasksResponse {
    tasks: Vec<TaskSummary>,
    counts: crate::task_manager::TaskCounts,
}

#[derive(Debug, Deserialize)]
struct SessionsQuery {
    limit: Option<usize>,
    search: Option<String>,
}

#[derive(Debug, Deserialize)]
struct TasksQuery {
    limit: Option<usize>,
}

#[derive(Debug, Deserialize)]
struct ThreadsQuery {
    limit: Option<usize>,
    include_archived: Option<bool>,
    /// When `true`, returns archived threads only (overrides `include_archived`).
    /// Whalescale#260 / #563.
    archived_only: Option<bool>,
}

#[derive(Debug, Clone, Deserialize)]
struct ThreadSummaryQuery {
    limit: Option<usize>,
    search: Option<String>,
    include_archived: Option<bool>,
    /// When `true`, returns archived threads only (overrides `include_archived`).
    /// Whalescale#260 / #563.
    archived_only: Option<bool>,
}

fn resolve_thread_filter(
    include_archived: Option<bool>,
    archived_only: Option<bool>,
) -> ThreadListFilter {
    if archived_only.unwrap_or(false) {
        ThreadListFilter::ArchivedOnly
    } else if include_archived.unwrap_or(false) {
        ThreadListFilter::IncludeArchived
    } else {
        ThreadListFilter::ActiveOnly
    }
}

#[derive(Debug, Clone, Serialize)]
struct ThreadSummary {
    id: String,
    title: String,
    preview: String,
    model: String,
    mode: String,
    archived: bool,
    updated_at: chrono::DateTime<Utc>,
    latest_turn_id: Option<String>,
    latest_turn_status: Option<String>,
    /// The directory the thread runs in — on the wire: with the status fields
    /// it makes the summary the one read a sidebar row needs (the desktop
    /// bridge used to join the full thread list by id for it). The workspace
    /// index also groups rows by it during reconcile.
    workspace: PathBuf,
}

#[derive(Debug, Serialize)]
struct WorkspaceStatusResponse {
    workspace: PathBuf,
    git_repo: bool,
    branch: Option<String>,
    staged: usize,
    unstaged: usize,
    untracked: usize,
    ahead: Option<u32>,
    behind: Option<u32>,
}

#[derive(Debug, Serialize)]
struct SkillEntry {
    name: String,
    description: String,
    path: PathBuf,
    enabled: bool,
    is_bundled: bool,
    when_to_use: Option<String>,
    allowed_tools: Option<Vec<String>>,
    user_invocable: bool,
    paths: Vec<String>,
    version: Option<String>,
    source: String,
}

#[derive(Debug, Serialize)]
struct SkillsResponse {
    directory: PathBuf,
    directories: Vec<PathBuf>,
    warnings: Vec<String>,
    skills: Vec<SkillEntry>,
}

#[derive(Debug, Deserialize)]
struct SetSkillEnabledRequest {
    enabled: bool,
}

#[derive(Debug, Serialize)]
struct SetSkillEnabledResponse {
    name: String,
    enabled: bool,
}

#[derive(Debug, Deserialize)]
struct DecideApprovalBody {
    decision: String,
    #[serde(default)]
    remember: bool,
}

#[derive(Debug, Serialize)]
struct DecideApprovalResponse {
    ok: bool,
    approval_id: String,
    decision: String,
    delivered: bool,
}

#[derive(Debug, Deserialize)]
struct SubmitUserInputBody {
    answers: Vec<UserInputAnswerBody>,
}

#[derive(Debug, Deserialize)]
struct UserInputAnswerBody {
    id: String,
    label: String,
    value: String,
}

#[derive(Debug, Serialize)]
struct SubmitUserInputResponse {
    ok: bool,
    input_id: String,
    delivered: bool,
}

#[derive(Debug, Serialize)]
struct RuntimeInfoResponse {
    bind_host: String,
    port: u16,
    auth_required: bool,
    version: &'static str,
    /// Short SHA of the commit this binary was built from (build.rs), for
    /// surfaces that show version and commit apart (the desktop brand
    /// badge). `null` when no SHA resolved at build time.
    commit: Option<&'static str>,
}

#[derive(Debug, Serialize)]
struct McpServerEntry {
    name: String,
    enabled: bool,
    required: bool,
    command: Option<String>,
    url: Option<String>,
    transport: String,
    connected: bool,
    enabled_tools: Vec<String>,
    disabled_tools: Vec<String>,
}

#[derive(Debug, Serialize)]
struct McpServersResponse {
    servers: Vec<McpServerEntry>,
}

#[derive(Debug, Deserialize)]
struct McpToolsQuery {
    server: Option<String>,
}

#[derive(Debug, Serialize)]
struct McpToolEntry {
    server: String,
    name: String,
    prefixed_name: String,
    description: Option<String>,
    input_schema: Value,
}

#[derive(Debug, Serialize)]
struct McpToolsResponse {
    tools: Vec<McpToolEntry>,
}

#[derive(Debug, Deserialize)]
struct AutomationRunsQuery {
    limit: Option<usize>,
}

#[derive(Debug, Deserialize)]
struct ThreadEventsQuery {
    since_seq: Option<u64>,
}

#[derive(Debug, Serialize)]
struct StartTurnResponse {
    thread: ThreadRecord,
    turn: TurnRecord,
}

/// Start the runtime API server.
pub async fn run_http_server(
    config: Config,
    workspace: PathBuf,
    options: RuntimeApiOptions,
) -> Result<()> {
    if options.port == 0 {
        bail!("Port must be > 0");
    }

    let task_cfg = TaskManagerConfig::from_runtime(
        &config,
        workspace.clone(),
        Some(config.default_model()),
        Some(options.workers),
    );
    // The saved-session store is the conversation record (`~/.codesmith/
    // sessions`); the runtime threads are their live execution projection and
    // write every completed turn back here.
    let sessions_dir = default_sessions_dir().unwrap_or_else(|_| {
        dirs::home_dir()
            .map(|h| h.join(".codesmith").join("sessions"))
            .unwrap_or_else(|| PathBuf::from(".codesmith").join("sessions"))
    });
    // Fail loud beats serving endpoints that would each fail at open time
    // anyway — same error, earlier, once — but as an `Err` the caller can
    // handle: a panic here skipped the scheduler/handle cleanup at the end
    // of this function and surfaced as a backtrace.
    let sessions = std::sync::Arc::new(
        codesmith_session::store::FileSessionStore::new(sessions_dir.clone()).with_context(
            || {
                format!(
                    "runtime API: cannot open sessions directory {}",
                    sessions_dir.display()
                )
            },
        )?,
    );
    let runtime_threads = Arc::new(
        RuntimeThreadManager::open(
            config.clone(),
            workspace.clone(),
            RuntimeThreadManagerConfig::from_task_data_dir(task_cfg.data_dir.clone()),
        )?
        .with_session_store(sessions.clone()),
    );
    let task_manager =
        TaskManager::start_with_runtime_manager(task_cfg, config.clone(), runtime_threads.clone())
            .await?;
    let automations = Arc::new(Mutex::new(
        AutomationManager::default_location()?
            .with_max_run_record_bytes(config.automation_max_run_record_bytes()),
    ));
    runtime_threads.attach_automation_manager(automations.clone());
    let scheduler_cancel = CancellationToken::new();
    let scheduler_handle = spawn_scheduler(
        automations.clone(),
        task_manager.clone(),
        scheduler_cancel.clone(),
        AutomationSchedulerConfig::default(),
    );

    let resolved_auth = resolve_runtime_auth(
        options.auth_token.clone(),
        codesmith_config::codesmith_env("RUNTIME_TOKEN"),
        options.insecure_no_auth,
    );
    let runtime_token = resolved_auth.token.clone();
    let auth_enabled = runtime_token.is_some();
    let skill_state = SkillStateStore::load_default().unwrap_or_else(|err| {
        tracing::warn!(
            "Failed to load skills_state.toml ({}); treating all skills as enabled",
            err
        );
        SkillStateStore::default()
    });
    let state = RuntimeApiState {
        config: config.clone(),
        workspace,
        task_manager,
        runtime_threads,
        cors_origins: options.cors_origins.clone(),
        sessions,
        // An accelerator, not a dependency: a store that cannot be opened
        // degrades to the file scan (same posture as `index::build_index_service`).
        // Opening runs the schema migration — blocking I/O, off the runtime
        // worker (the blocking-call convention).
        state_store: match tokio::task::spawn_blocking(|| codesmith_state::StateStore::open(None))
            .await
        {
            Ok(Ok(store)) => Some(std::sync::Arc::new(store)),
            Ok(Err(err)) => {
                tracing::warn!(%err, "state index unavailable; session lists scan files this run");
                None
            }
            Err(err) => {
                tracing::warn!(%err, "state index open task failed; session lists scan files this run");
                None
            }
        },
        mcp_config_path: config.mcp_config_path(),
        automations,
        runtime_token: runtime_token.clone(),
        skill_state: Arc::new(Mutex::new(skill_state)),
        auth_required: auth_enabled,
        bind_host: options.host.clone(),
        bind_port: options.port,
        mobile_enabled: options.mobile,
    };
    let app = build_router(state);

    let addr: SocketAddr = parse_bind_addr(&options.host, options.port)
        .with_context(|| format!("Invalid bind address '{}:{}'", options.host, options.port))?;
    let listener = TcpListener::bind(addr)
        .await
        .with_context(|| format!("Failed to bind {addr}"))?;

    println!("Runtime API listening on http://{addr}");
    if resolved_auth.generated {
        if let Some(token) = runtime_token.as_deref() {
            println!("Runtime API auth: generated bearer token for this process.");
            println!("  Authorization: Bearer {token}");
            println!("  Set CODESMITH_RUNTIME_TOKEN or pass --auth-token for a stable token.");
        }
    } else if auth_enabled {
        println!("Runtime API auth: bearer token required for /v1/* routes.");
    } else {
        println!("Runtime API auth: disabled by explicit insecure mode.");
    }
    if options.mobile {
        print_mobile_urls(
            addr,
            runtime_token.as_deref(),
            auth_enabled,
            options.show_qr,
        );
    }
    let is_loopback = codesmith_agent_runtime::network_policy::is_loopback_host(&options.host);
    if is_loopback {
        println!("Security: this server is local-first. Do not expose it to untrusted networks.");
    } else {
        println!(
            "Security: bound to {host}; reachable from any peer that can route to this address.",
            host = options.host
        );
        if !auth_enabled {
            println!(
                "  WARNING: auth is disabled. Anyone on the network can call /v1/* without authentication."
            );
        }
        println!(
            "  /v1/runtime/info reports bind_host={host:?}, port={port}, auth_required={auth}.",
            host = options.host,
            port = options.port,
            auth = auth_enabled,
        );
    }
    let serve_result = axum::serve(listener, app)
        .await
        .map_err(|e| anyhow!("Runtime API server error: {e}"));
    scheduler_cancel.cancel();
    scheduler_handle.abort();
    serve_result
}

/// `host:port` concatenation cannot express a bare IPv6 literal (`::1:8787`
/// is ambiguous), so parse the host as an IP first; both `::1` and the
/// bracketed `[::1]` spelling then bind correctly.
fn parse_bind_addr(host: &str, port: u16) -> Option<SocketAddr> {
    if let Ok(ip) = host.trim().parse::<std::net::IpAddr>() {
        return Some(SocketAddr::new(ip, port));
    }
    format!("{host}:{port}").parse().ok()
}

const MIB: usize = 1024 * 1024;

/// Request-body ceiling for one turn request: the per-message attachment
/// budget ([`crate::media::MAX_MESSAGE_ATTACHMENT_BYTES`]) as canonical
/// base64, rounded up to whole MiB, plus 2 MiB for the JSON envelope and
/// the prompt text — 24 MiB for a 16 MiB budget. The budget is the number
/// to raise; this follows. The desktop bridge cannot import this crate and
/// mirrors the budget (`MAX_MESSAGE_ATTACHMENT_BYTES` in
/// `desktop/src-tauri/src/host/uploads.rs`), so a message it lets through
/// stays under this ceiling.
const MAX_REQUEST_BODY_BYTES: usize =
    base64_len(crate::media::MAX_MESSAGE_ATTACHMENT_BYTES).div_ceil(MIB) * MIB + 2 * MIB;

pub fn build_router(state: RuntimeApiState) -> Router {
    let api_routes = Router::new()
        .route("/v1/sessions", get(list_sessions))
        .route("/v1/sessions/{id}", get(get_session).delete(delete_session))
        .route(
            "/v1/sessions/{id}/resume-thread",
            post(resume_session_thread),
        )
        .route("/v1/workspace/status", get(workspace_status))
        .route("/v1/stream", post(stream_turn))
        .route("/v1/threads", get(list_threads).post(create_thread))
        .route("/v1/threads/summary", get(list_threads_summary))
        .route("/v1/threads/{id}", get(get_thread).patch(update_thread))
        .route(
            "/v1/threads/{id}/goal",
            get(get_thread_goal).post(set_thread_goal),
        )
        .route("/v1/threads/{id}/resume", post(resume_thread))
        .route("/v1/threads/{id}/fork", post(fork_thread))
        .route("/v1/threads/{id}/turns", post(start_thread_turn))
        .route("/v1/threads/{id}/queue", post(enqueue_thread_item))
        .route(
            "/v1/threads/{id}/queue/{item_id}",
            patch(edit_thread_queue_item).delete(remove_thread_queue_item),
        )
        .route(
            "/v1/threads/{id}/queue/{item_id}/steer",
            post(steer_thread_queue_item),
        )
        .route(
            "/v1/threads/{id}/turns/{turn_id}/steer",
            post(steer_thread_turn),
        )
        .route(
            "/v1/threads/{id}/turns/{turn_id}/interrupt",
            post(interrupt_thread_turn),
        )
        .route("/v1/threads/{id}/compact", post(compact_thread))
        .route("/v1/threads/{id}/events", get(stream_thread_events))
        .route("/v1/threads/{id}/subagents", get(list_subagent_catalog))
        // Child-session continuation/stop: the desktop bridge's
        // `subagents/prompt` and `subagents/interruptByUser` map here.
        .route("/v1/subagents/{id}/input", post(send_subagent_input))
        .route("/v1/subagents/{id}/cancel", post(cancel_subagent))
        .route("/v1/approvals/{approval_id}", post(decide_approval))
        .route(
            "/v1/user-input/{thread_id}/{input_id}",
            post(submit_user_input),
        )
        .route("/v1/tasks", get(list_tasks).post(create_task))
        .route("/v1/tasks/{id}", get(get_task))
        .route("/v1/tasks/{id}/cancel", post(cancel_task))
        .route("/v1/skills", get(list_skills))
        .route("/v1/skills/{name}", post(set_skill_enabled))
        .route("/v1/apps/mcp/servers", get(list_mcp_servers))
        .route("/v1/apps/mcp/tools", get(list_mcp_tools))
        .route(
            "/v1/automations",
            get(list_automations).post(create_automation),
        )
        .route(
            "/v1/automations/{id}",
            get(get_automation)
                .patch(update_automation)
                .delete(delete_automation),
        )
        .route("/v1/automations/{id}/run", post(run_automation))
        .route("/v1/automations/{id}/pause", post(pause_automation))
        .route("/v1/automations/{id}/resume", post(resume_automation))
        .route("/v1/automations/{id}/runs", get(list_automation_runs))
        .route("/v1/usage", get(get_usage))
        .route("/v1/models", get(list_models))
        .route("/v1/models/catalog", get(models_catalog))
        .route("/v1/models/catalog/{provider}", put(replace_models_catalog))
        .route(
            "/v1/workspace/models",
            get(workspace_models).put(put_workspace_model),
        )
        .route("/v1/presets", get(preset_snapshot))
        .route("/v1/presets/apply", post(preset_apply))
        // Authenticated like the rest of /v1/*: it echoes the bind host,
        // port, and auth mode, which is exactly the recon an unauthenticated
        // caller must not get for free.
        .route("/v1/runtime/info", get(runtime_info))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            require_runtime_token,
        ));

    Router::new()
        .route("/health", get(health))
        .route("/", get(root))
        .route("/mobile", get(mobile_page))
        .route("/mobile/", get(mobile_page))
        .merge(api_routes)
        .fallback(api_not_found)
        .layer(cors_layer(&state.cors_origins))
        // Turn attachments ride the request body as canonical base64, so
        // the body has to fit a full attachment budget — far past axum's
        // 2MB default.
        .layer(DefaultBodyLimit::max(MAX_REQUEST_BODY_BYTES))
        .with_state(state)
}

async fn require_runtime_token(
    State(state): State<RuntimeApiState>,
    req: Request,
    next: Next,
) -> Response {
    let Some(expected) = state.runtime_token.as_deref() else {
        return next.run(req).await;
    };
    let authorized = request_has_runtime_token(&req, expected);

    if authorized {
        next.run(req).await
    } else {
        runtime_token_required_response()
    }
}

fn request_has_runtime_token(req: &Request, expected: &str) -> bool {
    // Header-only: a `?token=` query variant used to be accepted here, but
    // query strings land in server/proxy access logs and EventSource-style
    // clients re-send them on every reconnect. The one exception is the
    // static `/mobile` page bootstrap (see `mobile_page`), which strips the
    // token from the URL immediately after load.
    req.headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|raw| raw.strip_prefix("Bearer "))
        .is_some_and(|token| constant_time_eq(token.as_bytes(), expected.as_bytes()))
        || req
            .headers()
            .get("x-codesmith-runtime-token")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|token| constant_time_eq(token.as_bytes(), expected.as_bytes()))
}

/// Constant-time equality for token comparisons: ordinary `==` short-circuits
/// on the first differing byte, letting a LAN-bound caller time out the
/// bearer token one byte at a time. Length is compared up front — leaking
/// the token's length is not exploitable here.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |diff, (x, y)| diff | (x ^ y)) == 0
}

fn runtime_token_required_response() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({
            "error": {
                "message": "runtime API bearer token required",
                "status": StatusCode::UNAUTHORIZED.as_u16(),
            }
        })),
    )
        .into_response()
}

fn token_from_query(query: Option<&str>) -> Option<String> {
    query.and_then(|query| {
        query.split('&').find_map(|pair| {
            let (key, value) = pair.split_once('=')?;
            (key == "token")
                .then(|| percent_decode_query_component(value))
                .flatten()
        })
    })
}

fn percent_decode_query_component(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' => {
                let hi = *bytes.get(index + 1)?;
                let lo = *bytes.get(index + 2)?;
                let hi = (hi as char).to_digit(16)? as u8;
                let lo = (lo as char).to_digit(16)? as u8;
                decoded.push((hi << 4) | lo);
                index += 3;
            }
            b'+' => {
                decoded.push(b' ');
                index += 1;
            }
            byte => {
                decoded.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8(decoded).ok()
}

async fn mobile_page(State(state): State<RuntimeApiState>, req: Request) -> Response {
    if !state.mobile_enabled {
        return (
            StatusCode::NOT_FOUND,
            "mobile control is disabled; start with `codesmith serve --mobile`",
        )
            .into_response();
    }
    if let Some(expected) = state.runtime_token.as_deref()
        && !request_has_runtime_token(&req, expected)
        // The static page itself may bootstrap via `?token=` — a browser
        // address-bar navigation cannot set headers. The client strips the
        // token from the URL immediately after load and every subsequent
        // `/v1/*` call uses the Authorization header instead.
        && token_from_query(req.uri().query())
            .is_none_or(|token| !constant_time_eq(token.as_bytes(), expected.as_bytes()))
    {
        return runtime_token_required_response();
    }
    Html(MOBILE_HTML).into_response()
}

/// A bare IPv6 host (`::1`) is not a valid URL authority — bracket it for
/// URL construction; IPv4 and already-bracketed hosts pass through.
fn bracketed_host_port(host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

fn print_mobile_urls(addr: SocketAddr, token: Option<&str>, auth_enabled: bool, show_qr: bool) {
    println!("Mobile control page enabled.");
    // URLs are printed without the token embedded: terminal scrollback and
    // shared logs would otherwise capture a live bearer credential. When
    // auth is on, the page is opened via the one-time `?token=` bootstrap
    // (the client strips it from the address bar immediately) or by pasting
    // the token into the page's token box.
    let port = addr.port();
    let qr_url = if addr.ip().is_unspecified() {
        println!("  Local: http://127.0.0.1:{port}/mobile");
        if let Some(ip) = detect_lan_ip() {
            let lan_url = format!("http://{}/mobile", bracketed_host_port(&ip, port));
            println!("  LAN:   {lan_url}");
            lan_url
        } else {
            println!("  LAN:   bind is 0.0.0.0; open http://<this-machine-ip>:{port}/mobile");
            format!("http://127.0.0.1:{port}/mobile")
        }
    } else {
        let url = format!("http://{addr}/mobile");
        println!("  URL:   {url}");
        url
    };
    if auth_enabled && let Some(token) = token.filter(|token| !token.trim().is_empty()) {
        println!(
            "  Auth:  open /mobile?token={} once, or paste this token into the page:",
            url_query_component(token)
        );
        println!("         {token}");
    }
    println!("Mobile security: use only on a trusted LAN/VPN; this server does not provide TLS.");

    if show_qr {
        match qrcode::QrCode::new(qr_url.as_bytes()) {
            Ok(qr) => {
                let qr_str = qr.render::<qrcode::render::unicode::Dense1x2>().build();
                println!("\n{qr_str}");
            }
            Err(e) => {
                eprintln!("Warning: could not generate QR code: {e}");
            }
        }
    }
}

fn url_query_component(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                encoded.push(byte as char);
            }
            _ => {
                use std::fmt::Write as _;
                let _ = write!(encoded, "%{byte:02X}");
            }
        }
    }
    encoded
}

fn detect_lan_ip() -> Option<String> {
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    // UDP connect only selects the outbound interface locally; no packet is sent.
    socket.connect("10.255.255.255:1").ok()?;
    let addr = socket.local_addr().ok()?;
    Some(addr.ip().to_string())
}

async fn health() -> Json<HealthResponse> {
    Json(HealthResponse {
        status: "ok",
        service: "deepseek-runtime-api",
        mode: "local",
    })
}

async fn list_sessions(
    State(state): State<RuntimeApiState>,
    Query(query): Query<SessionsQuery>,
) -> Result<Json<SessionsResponse>, ApiError> {
    let mut sessions = if let Some(search) = query.search {
        // The search opens and reads every session file: off the runtime
        // worker, like the list branch below.
        let manager = state.sessions.clone();
        tokio::task::spawn_blocking(move || manager.search_sessions(&search))
            .await
            .map_err(|e| ApiError::internal(format!("Failed to search sessions: {e}")))?
            .map_err(|e| ApiError::internal(format!("Failed to search sessions: {e}")))?
    } else {
        // Catalog-backed (see `saved_sessions`): no snapshot is parsed
        // unless one changed since the catalog was written.
        saved_sessions(&state).await?
    };
    let limit = query.limit.unwrap_or(50).clamp(1, 500);
    sessions.truncate(limit);
    Ok(Json(SessionsResponse { sessions }))
}

async fn get_session(
    State(state): State<RuntimeApiState>,
    Path(id): Path<String>,
) -> Result<Json<SessionDetailResponse>, ApiError> {
    use codesmith_session::store::SessionStore;
    let store: std::sync::Arc<dyn SessionStore> = state.sessions.clone();
    let session = store
        .load(&id)
        .await
        .map_err(|e| map_session_store_err(&id, &e, "read"))?;
    Ok(Json(session_to_detail(session)))
}

async fn resume_session_thread(
    State(state): State<RuntimeApiState>,
    Path(id): Path<String>,
    Json(req): Json<ResumeSessionRequest>,
) -> Result<(StatusCode, Json<ResumeSessionResponse>), ApiError> {
    // The resume path consumes the SessionStore seam: dyn-dispatched load
    // through the trait, not the concrete file type.
    use codesmith_session::store::SessionStore;
    let store: std::sync::Arc<dyn SessionStore> = state.sessions.clone();
    let session = store
        .load(&id)
        .await
        .map_err(|e| map_session_store_err(&id, &e, "read"))?;

    // Idempotent: the thread id is the saved session id, so a second call
    // (or a session already imported at server start) returns the same
    // thread instead of duplicating the conversation.
    let thread = state
        .runtime_threads
        .import_saved_session(&session, req.model, req.mode)
        .await
        .map_err(|e| ApiError::internal(format!("Failed to resume session: {e}")))?;

    let msg_count = session.messages.len();

    let summary = format!(
        "Resumed session '{}' ({} messages) into thread {}",
        session.metadata.title, msg_count, thread.id
    );

    Ok((
        StatusCode::CREATED,
        Json(ResumeSessionResponse {
            thread_id: thread.id,
            session_id: id,
            message_count: msg_count,
            summary,
        }),
    ))
}

async fn delete_session(
    State(state): State<RuntimeApiState>,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    use codesmith_session::store::SessionStore;
    let store: std::sync::Arc<dyn SessionStore> = state.sessions.clone();
    store
        .delete(&id)
        .await
        .map_err(|e| map_session_store_err(&id, &e, "delete"))?;
    // Round-7 TODO-48 — the session's inbox journal dies with the session
    // (best-effort here; the REPL startup sweep is the backstop).
    // A directory removal: off the runtime worker, best-effort as before.
    let journal_id = id.clone();
    let _ = tokio::task::spawn_blocking(move || {
        crate::interactive::inbox_journal::remove_at_default_location(&journal_id)
    })
    .await;
    Ok(StatusCode::NO_CONTENT)
}

fn session_to_detail(session: SavedSession) -> SessionDetailResponse {
    let messages: Vec<serde_json::Value> = session
        .messages
        .iter()
        .map(|msg| {
            let content_blocks: Vec<serde_json::Value> = msg
                .content
                .iter()
                .map(|block| match block {
                    crate::models::ContentBlock::Text { text, .. } => {
                        json!({ "type": "text", "text": text })
                    }
                    crate::models::ContentBlock::Thinking { thinking, .. } => {
                        json!({ "type": "thinking", "text": thinking })
                    }
                    crate::models::ContentBlock::Image { source } => {
                        json!({ "type": "image", "summary": source.summary() })
                    }
                    crate::models::ContentBlock::ToolUse { id, name, input, caller } => {
                        let mut obj =
                            json!({ "type": "tool_use", "id": id, "name": name, "input": input });
                        if let Some(caller) = caller {
                            obj["caller"] = json!(caller);
                        }
                        obj
                    }
                    crate::models::ContentBlock::ToolResult { tool_use_id, content, is_error, content_blocks, .. } => {
                        let mut obj = json!({ "type": "tool_result", "tool_use_id": tool_use_id });
                        if let Some(cbs) = content_blocks {
                            obj["content_blocks"] = json!(cbs);
                            if !content.is_empty() {
                                obj["content"] = json!(content);
                            }
                        } else {
                            obj["content"] = json!(content);
                        }
                        if let Some(e) = is_error {
                            obj["is_error"] = json!(e);
                        }
                        obj
                    }
                    crate::models::ContentBlock::ServerToolUse { id, name, input } => {
                        json!({ "type": "tool_use", "id": id, "name": name, "input": input })
                    }
                    crate::models::ContentBlock::ToolSearchToolResult { tool_use_id, content } => {
                        json!({ "type": "tool_result", "tool_use_id": tool_use_id, "content": content })
                    }
                    crate::models::ContentBlock::CodeExecutionToolResult { tool_use_id, content } => {
                        json!({ "type": "tool_result", "tool_use_id": tool_use_id, "content": content })
                    }
                })
                .collect();
            json!({
                "role": msg.role,
                "content": content_blocks,
            })
        })
        .collect();
    SessionDetailResponse {
        metadata: session.metadata,
        messages,
        system_prompt: session.system_prompt,
    }
}

/// [`map_session_err`] for `SessionStore` (anyhow-typed) results: the file
/// provider's io error rides the chain, so kind classification still works.
fn map_session_store_err(id: &str, err: &anyhow::Error, action: &str) -> ApiError {
    let io_kind = err
        .downcast_ref::<std::io::Error>()
        .map(|io| io.kind())
        .or_else(|| {
            err.chain()
                .find_map(|cause| cause.downcast_ref::<std::io::Error>().map(|io| io.kind()))
        });
    match io_kind {
        Some(std::io::ErrorKind::NotFound) => {
            ApiError::not_found(format!("Session '{id}' not found"))
        }
        Some(std::io::ErrorKind::InvalidData) => {
            ApiError::bad_request(format!("Failed to parse session '{id}': {err}"))
        }
        Some(std::io::ErrorKind::InvalidInput) => {
            ApiError::bad_request(format!("Invalid session id '{id}'"))
        }
        _ => ApiError::internal(format!("Failed to {action} session '{id}': {err}")),
    }
}

async fn create_task(
    State(state): State<RuntimeApiState>,
    Json(mut req): Json<NewTaskRequest>,
) -> Result<(StatusCode, Json<TaskRecord>), ApiError> {
    if req.prompt.trim().is_empty() {
        return Err(ApiError::bad_request("prompt is required"));
    }
    if req.workspace.is_none() {
        req.workspace = Some(state.workspace.clone());
    }
    if req.model.is_none() {
        req.model = Some(state.config.default_model());
    }
    let task = state
        .task_manager
        .add_task(req)
        .await
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
    Ok((StatusCode::CREATED, Json(task)))
}

async fn create_thread(
    State(state): State<RuntimeApiState>,
    Json(mut req): Json<CreateThreadRequest>,
) -> Result<(StatusCode, Json<ThreadRecord>), ApiError> {
    if req.workspace.is_none() {
        req.workspace = Some(state.workspace.clone());
    }
    // A request that names no model in a workspace with a stored preference
    // (the desktop's Preferences dialog or `/space-main-model`) is born on
    // it — the rule lives here, so every API client gets it, not only the
    // bridge. Unset fields keep the runtime's own defaults.
    let preferred =
        preferred_workspace_models(&state, req.workspace.as_deref().unwrap_or(&state.workspace))
            .await;
    if req.model.as_ref().is_none_or(|m| m.trim().is_empty()) {
        req.model = Some(
            preferred
                .as_ref()
                .and_then(|preference| preference.main_model.clone())
                .unwrap_or_else(|| state.config.default_model()),
        );
    }
    if req
        .worker_model
        .as_deref()
        .is_none_or(|m| m.trim().is_empty())
    {
        req.worker_model = preferred.and_then(|preference| preference.worker_model.clone());
    }
    if req.mode.as_ref().is_none_or(|m| m.trim().is_empty()) {
        req.mode = Some("agent".to_string());
    }

    let thread = state
        .runtime_threads
        .create_thread(req)
        .await
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
    Ok((StatusCode::CREATED, Json(thread)))
}

/// Every saved session's metadata, newest first: the conversation record
/// the thread and session listings read, so terminal conversations list
/// and open without an import pass copying them into the runtime store.
/// Through the session catalog when the process opened one (`state.db` v4,
/// `crate::session_catalog`): one `stat` per snapshot and no parse while
/// the catalog mirrors the files, a rebuild from the store when one changed
/// — and the store scan itself when no catalog is available.
async fn saved_sessions(state: &RuntimeApiState) -> Result<Vec<SessionMetadata>, ApiError> {
    let store = state.sessions.clone();
    let catalog = state.state_store.clone();
    tokio::task::spawn_blocking(move || match catalog {
        Some(catalog) => crate::session_catalog::list_sessions_with(&store, &catalog),
        None => store.list_sessions(),
    })
    .await
    .map_err(|err| ApiError::internal(format!("saved-session list task: {err}")))?
    .map_err(|err| ApiError::internal(format!("saved-session list: {err}")))
}

/// [`saved_sessions`] as an id-keyed map.
async fn saved_session_metadata(
    state: &RuntimeApiState,
) -> Result<std::collections::HashMap<String, SessionMetadata>, ApiError> {
    Ok(saved_sessions(state)
        .await?
        .into_iter()
        .map(|meta| (meta.id.clone(), meta))
        .collect())
}

/// Load one saved session; `None` when absent. A corrupt/unreadable file is
/// an error, not an empty history.
async fn load_saved_session(
    state: &RuntimeApiState,
    id: &str,
) -> Result<Option<SavedSession>, ApiError> {
    let store = state.sessions.clone();
    let lookup = id.to_string();
    match tokio::task::spawn_blocking(move || store.load_session(&lookup)).await {
        Ok(Ok(session)) => Ok(Some(session)),
        Ok(Err(err)) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Ok(Err(err)) => Err(ApiError::internal(format!(
            "cannot read session {id}: {err}"
        ))),
        Err(err) => Err(ApiError::internal(format!(
            "session read task failed: {err}"
        ))),
    }
}

async fn saved_session_exists(state: &RuntimeApiState, id: &str) -> Result<bool, ApiError> {
    let store = state.sessions.clone();
    let lookup = id.to_string();
    tokio::task::spawn_blocking(move || store.session_exists(&lookup))
        .await
        .map_err(|err| ApiError::internal(format!("session check task failed: {err}")))?
        .map_err(|err| ApiError::internal(format!("cannot check session {id}: {err}")))
}

/// A session-backed thread is a row over the session file; a write (prompt,
/// rename, queue, goal, fork) materializes the runtime record on demand. The
/// session stays canonical — the record carries execution state only.
async fn ensure_thread_materialized(state: &RuntimeApiState, id: &str) -> Result<(), ApiError> {
    if state
        .runtime_threads
        .has_thread(id)
        .map_err(map_thread_err)?
    {
        return Ok(());
    }
    match load_saved_session(state, id).await? {
        Some(session) => {
            state
                .runtime_threads
                .import_saved_session(&session, None, None)
                .await
                .map_err(|err| {
                    ApiError::internal(format!("Failed to materialize thread: {err}"))
                })?;
            Ok(())
        }
        None => Err(ApiError::not_found(format!("Thread not found: {id}"))),
    }
}

fn thread_allowed(filter: ThreadListFilter, archived: bool) -> bool {
    match filter {
        ThreadListFilter::ActiveOnly => !archived,
        ThreadListFilter::ArchivedOnly => archived,
        ThreadListFilter::IncludeArchived => true,
    }
}

async fn list_threads(
    State(state): State<RuntimeApiState>,
    Query(query): Query<ThreadsQuery>,
) -> Result<Json<Vec<ThreadRecord>>, ApiError> {
    let filter = resolve_thread_filter(query.include_archived, query.archived_only);
    // Read both archives and filter after the overlay: the session metadata
    // is canonical for a session-backed row's archive flag.
    let threads = state
        .runtime_threads
        .list_threads(ThreadListFilter::IncludeArchived, None)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    let mut metas = saved_session_metadata(&state).await?;
    let mut rows = Vec::with_capacity(threads.len() + metas.len());
    for mut thread in threads {
        if let Some(meta) = metas.remove(&thread.id) {
            overlay_thread_with_session(&mut thread, &meta);
        }
        if thread_allowed(filter, thread.archived) {
            rows.push(thread);
        }
    }
    for meta in metas.into_values() {
        let thread = thread_record_from_session_meta(&meta, None);
        if thread_allowed(filter, thread.archived) {
            rows.push(thread);
        }
    }
    rows.sort_by_key(|thread| std::cmp::Reverse(thread.updated_at));
    if let Some(limit) = query.limit {
        rows.truncate(limit);
    }
    Ok(Json(rows))
}

async fn list_threads_summary(
    State(state): State<RuntimeApiState>,
    Query(query): Query<ThreadSummaryQuery>,
) -> Result<Json<Vec<ThreadSummary>>, ApiError> {
    let limit = query.limit.unwrap_or(50).clamp(1, 500);
    let search = query.search.as_deref().map(str::to_ascii_lowercase);
    let filter = resolve_thread_filter(query.include_archived, query.archived_only);

    // Fast path: the SQLite hot-list index. A search, or a stale/missing
    // index, falls through to the file scan below (a search previews every
    // row's transcript, which the index does not carry). Only the collapsed
    // rows live here — anything expanded still reads the files.
    if search.is_none()
        && let Some(store) = state.state_store.as_ref()
    {
        let (sessions, mtime_ok) = summary_file_stamps(&state).await;
        let store = store.clone();
        let stamps = sessions.clone();
        let fresh_store = store.clone();
        let fresh = tokio::task::spawn_blocking(move || {
            if !mtime_ok {
                return Ok(false);
            }
            fresh_store.workspace_index_is_fresh(&stamps)
        })
        .await
        .map_err(|err| ApiError::internal(format!("state index task: {err}")))?
        .unwrap_or(false);
        if fresh {
            let indexed = tokio::task::spawn_blocking(move || store.workspace_index())
                .await
                .map_err(|err| ApiError::internal(format!("state index task: {err}")))?
                .unwrap_or(None);
            if let Some(indexed) = indexed {
                // Each row keeps its workspace's directory: the index groups
                // by it, and the wire carries it.
                let mut rows: Vec<ThreadSummary> = indexed
                    .into_iter()
                    .flat_map(|ws| {
                        ws.recent_sessions
                            .into_iter()
                            .map(move |session| (ws.workspace.clone(), session))
                    })
                    .map(|(workspace, session)| ThreadSummary {
                        updated_at: chrono::DateTime::from_timestamp_micros(session.updated_at)
                            .unwrap_or_else(chrono::Utc::now),
                        id: session.id,
                        title: session.title,
                        preview: session.preview,
                        model: session.model,
                        mode: session.mode,
                        archived: session.archived,
                        latest_turn_id: session.latest_turn_id,
                        latest_turn_status: session.latest_turn_status,
                        workspace: PathBuf::from(workspace),
                    })
                    .collect();
                rows.sort_by_key(|row| std::cmp::Reverse(row.updated_at));
                rows.retain(|row| thread_allowed(filter, row.archived));
                rows.truncate(limit);
                return Ok(Json(rows));
            }
        }
    }

    // The scan reads every thread, archived ones included: the index it
    // feeds must not depend on the filter of the request that happened to
    // rebuild it (an `archived_only` rebuild otherwise left the next default
    // listing an empty "fresh" index). The client's filter applies to the page.
    let scan_started = chrono::Utc::now().timestamp();
    let built = build_thread_summaries_from_scan(&state, search.clone()).await?;
    // Reconcile the index from the rows just built (no second scan). The
    // index keeps every workspace's recent sessions, so the write uses the
    // untruncated list; the response is the client's page. The watermark is
    // the scan's start, not its end: a record written while the scan ran is
    // at or after it and reads as newer, never as already indexed.
    if search.is_none()
        && let Some(store) = state.state_store.clone()
    {
        // An Immediate transaction that rewrites the whole index: on the
        // blocking pool, like every other StateStore access in this handler.
        let rows = built.clone();
        let reconciled = tokio::task::spawn_blocking(move || {
            reconcile_workspace_index(&store, &rows, scan_started)
        })
        .await
        .map_err(|err| anyhow::anyhow!("workspace index reconcile join failed: {err}"))
        .and_then(|result| result);
        if let Err(err) = reconciled {
            tracing::warn!(%err, "workspace index reconcile skipped");
        }
    }
    let mut rows = built;
    rows.retain(|row| thread_allowed(filter, row.archived));
    rows.truncate(limit);
    Ok(Json(rows))
}

/// Every `(id, mtime)` a summary row reads: the session files, and the
/// runtime's thread and turn records — a thread created, renamed or archived,
/// or a turn starting, writes one of those and no session file, so stamps
/// over the sessions alone never saw a new thread until its first turn
/// completed. Plus whether every stamp could be read (a directory that
/// cannot be listed is not fresh — the file scan runs and reports the real
/// error).
async fn summary_file_stamps(state: &RuntimeApiState) -> (Vec<(String, i64)>, bool) {
    let mut dirs = vec![state.sessions.sessions_dir().to_path_buf()];
    dirs.extend(state.runtime_threads.store().summary_stamp_dirs());
    tokio::task::spawn_blocking(move || {
        let mut stamps = Vec::new();
        let mut ok = true;
        for dir in dirs {
            ok &= stamp_json_dir(&dir, &mut stamps);
        }
        (stamps, ok)
    })
    .await
    .unwrap_or((Vec::new(), false))
}

/// `(stem, mtime)` in whole seconds of every `.json` file directly under
/// `dir`; `false` when the directory cannot be listed or a file's metadata
/// cannot be read.
fn stamp_json_dir(dir: &std::path::Path, stamps: &mut Vec<(String, i64)>) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
            continue;
        };
        let Ok(meta) = entry.metadata() else {
            return false;
        };
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_secs() as i64);
        stamps.push((stem.to_string(), mtime));
    }
    true
}

/// Rewrite the index from freshly built summaries. Sessions are grouped by
/// their workspace (a runtime row without one falls under the file path
/// the session metadata names); each group keeps the most recent
/// `RECENT_SESSIONS_PER_WORKSPACE` rows, and the whole set is replaced.
/// `indexed_at` is the scan's start (whole seconds) — the watermark the
/// freshness check compares record mtimes against.
fn reconcile_workspace_index(
    store: &codesmith_state::StateStore,
    rows: &[ThreadSummary],
    indexed_at: i64,
) -> anyhow::Result<()> {
    use std::collections::HashMap;
    let mut by_ws: HashMap<PathBuf, Vec<&ThreadSummary>> = HashMap::new();
    for row in rows {
        by_ws.entry(row.workspace.clone()).or_default().push(row);
    }
    let workspaces: Vec<codesmith_state::IndexedWorkspace> = by_ws
        .into_iter()
        .map(|(workspace, mut sessions)| {
            sessions.sort_by_key(|row| std::cmp::Reverse(row.updated_at));
            let last = sessions
                .first()
                .map_or(0, |row| row.updated_at.timestamp_micros());
            codesmith_state::IndexedWorkspace {
                workspace: workspace.display().to_string(),
                session_count: sessions.len(),
                last_session_updated_at: last,
                indexed_at,
                recent_sessions: sessions
                    .into_iter()
                    .take(codesmith_state::RECENT_SESSIONS_PER_WORKSPACE)
                    .map(|row| codesmith_state::IndexedSession {
                        updated_at: row.updated_at.timestamp_micros(),
                        id: row.id.clone(),
                        title: row.title.clone(),
                        preview: row.preview.clone(),
                        model: row.model.clone(),
                        mode: row.mode.clone(),
                        archived: row.archived,
                        latest_turn_id: row.latest_turn_id.clone(),
                        latest_turn_status: row.latest_turn_status.clone(),
                    })
                    .collect(),
            }
        })
        .collect();
    store.replace_workspace_index(&workspaces, indexed_at)
}

/// The turn a thread row's fallback title reads: the latest turn the user
/// prompted, else the latest turn at all. A host-originated turn (`/compact`,
/// an idle wake) carries only its internal reason as its summary and files no
/// user message, so it never names the thread — the rule the desktop bridge
/// applies to its own title projection (`host::sessions::session_title`); a
/// list row and a followed session must not disagree.
fn titled_turn(detail: &ThreadDetail) -> Option<&TurnRecord> {
    detail
        .turns
        .iter()
        .rev()
        .find(|turn| {
            detail
                .items
                .iter()
                .any(|item| item.turn_id == turn.id && item.kind == TurnItemKind::UserMessage)
        })
        .or_else(|| detail.turns.last())
}

/// The scan path behind the index-backed fast path: read every runtime
/// thread record, overlay the saved sessions' metadata ([`saved_sessions`]
/// — the catalog, so no snapshot file is parsed for a row), and project —
/// unfiltered and untruncated (the caller pages and filters; the reconcile
/// needs every row, archived ones included, to count each workspace and to
/// answer any later filter). Also the reconcile source when the index is
/// stale. Only a search reads transcripts: it previews every row, which
/// neither index carries.
async fn build_thread_summaries_from_scan(
    state: &RuntimeApiState,
    search: Option<String>,
) -> Result<Vec<ThreadSummary>, ApiError> {
    let threads = state
        .runtime_threads
        .list_threads(ThreadListFilter::IncludeArchived, None)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    let mut metas = saved_session_metadata(state).await?;

    let mut summaries = Vec::new();
    for mut thread in threads {
        let meta = metas.remove(&thread.id);
        if let Some(meta) = meta.as_ref() {
            overlay_thread_with_session(&mut thread, meta);
        }
        // A session-backed row reads the session's own title/clock instead of
        // replaying its whole transcript: the row needs a preview, not the
        // turn/item projection. `running` still comes from the runtime.
        let (title, preview, latest_turn_id, latest_status) = if let Some(meta) = meta {
            let title = thread
                .title
                .clone()
                .or_else(|| Some(meta.title.clone()))
                .unwrap_or_else(|| "New Thread".to_string());
            let preview = match search.as_ref() {
                Some(_) => match load_saved_session(state, &meta.id).await? {
                    Some(session) => session_preview(&session).unwrap_or_else(|| title.clone()),
                    None => title.clone(),
                },
                None => title.clone(),
            };
            let running = state.runtime_threads.has_active_turn(&thread.id).await;
            let latest_status = if running {
                Some("in_progress".to_string())
            } else if !thread.queue.is_empty() {
                Some("queued".to_string())
            } else {
                (meta.message_count > 0).then(|| "completed".to_string())
            };
            let latest_turn_id = thread
                .latest_turn_id
                .clone()
                .or_else(|| (meta.message_count > 0).then(|| format!("turn_sess_{}", meta.id)));
            (title, preview, latest_turn_id, latest_status)
        } else {
            let detail = state
                .runtime_threads
                .get_thread_detail(&thread.id)
                .await
                .map_err(map_thread_err)?;
            let latest_turn = detail.turns.last();
            // Wire vocabulary, not Debug: the desktop's session rows match the
            // serde snake_case names ("in_progress"); the Debug form lowercases
            // to "inprogress", so no reader ever saw a live turn.
            let latest_status = latest_turn.map(|turn| {
                serde_json::to_value(turn.status)
                    .ok()
                    .and_then(|status| status.as_str().map(str::to_string))
                    .unwrap_or_else(|| format!("{:?}", turn.status).to_ascii_lowercase())
            });
            let title = thread
                .title
                .as_deref()
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(|t| truncate_text(t, 72))
                .unwrap_or_else(|| {
                    titled_turn(&detail)
                        .map(|turn| {
                            if turn.input_summary.trim().is_empty() {
                                "New Thread".to_string()
                            } else {
                                truncate_text(&turn.input_summary, 72)
                            }
                        })
                        .unwrap_or_else(|| "New Thread".to_string())
                });
            let preview = detail
                .items
                .iter()
                .rev()
                .find_map(|item| match item.kind {
                    TurnItemKind::AgentMessage | TurnItemKind::UserMessage => {
                        let text = item.detail.clone().unwrap_or_else(|| item.summary.clone());
                        if text.trim().is_empty() {
                            None
                        } else {
                            Some(truncate_text(&text, 140))
                        }
                    }
                    _ => None,
                })
                .unwrap_or_else(|| title.clone());
            (title, preview, thread.latest_turn_id.clone(), latest_status)
        };

        let title = truncate_text(&title, 72);
        let preview = truncate_text(&preview, 140);
        if let Some(search) = &search {
            let haystack = format!(
                "{} {} {} {}",
                thread.id.to_ascii_lowercase(),
                title.to_ascii_lowercase(),
                preview.to_ascii_lowercase(),
                thread.model.to_ascii_lowercase()
            );
            if !haystack.contains(search) {
                continue;
            }
        }

        summaries.push(ThreadSummary {
            id: thread.id,
            title,
            preview,
            model: thread.model,
            mode: thread.mode,
            archived: thread.archived,
            updated_at: thread.updated_at,
            latest_turn_id,
            latest_turn_status: latest_status,
            workspace: thread.workspace.clone(),
        });
    }

    // Sessions the runtime has never opened: the list is the saved-session
    // store, so these rows need no thread file at all.
    for meta in metas.into_values() {
        let preview = match search.as_ref() {
            Some(_) => match load_saved_session(state, &meta.id).await? {
                Some(session) => session_preview(&session).unwrap_or_else(|| meta.title.clone()),
                None => meta.title.clone(),
            },
            None => meta.title.clone(),
        };
        let title = meta.title.clone();
        let title = truncate_text(&title, 72);
        let preview = truncate_text(&preview, 140);
        if let Some(search) = &search {
            let haystack = format!(
                "{} {} {} {}",
                meta.id.to_ascii_lowercase(),
                title.to_ascii_lowercase(),
                preview.to_ascii_lowercase(),
                meta.model.to_ascii_lowercase()
            );
            if !haystack.contains(search) {
                continue;
            }
        }
        summaries.push(ThreadSummary {
            id: meta.id.clone(),
            title,
            preview,
            model: meta.model.clone(),
            mode: thread_record_from_session_meta(&meta, None).mode,
            archived: meta.archived,
            updated_at: meta.updated_at,
            latest_turn_id: (meta.message_count > 0).then(|| format!("turn_sess_{}", meta.id)),
            latest_turn_status: (meta.message_count > 0).then(|| "completed".to_string()),
            workspace: meta.workspace.clone(),
        });
    }

    summaries.sort_by_key(|summary| std::cmp::Reverse(summary.updated_at));
    Ok(summaries)
}

fn session_preview(session: &SavedSession) -> Option<String> {
    session.messages.iter().rev().find_map(|message| {
        message.content.iter().rev().find_map(|block| match block {
            crate::models::ContentBlock::Text { text, .. } if !text.trim().is_empty() => {
                Some(truncate_text(text, 140))
            }
            _ => None,
        })
    })
}

/// `GET /v1/threads/{id}/subagents` — the parent's direct child catalog,
/// read from the durable store (no engine load).
async fn list_subagent_catalog(
    State(state): State<RuntimeApiState>,
    Path(id): Path<String>,
) -> Result<Json<Vec<SubagentSummary>>, ApiError> {
    let children = state
        .runtime_threads
        .subagent_catalog(&id)
        .await
        .map_err(map_thread_err)?;
    Ok(Json(children))
}

/// `POST /v1/subagents/{id}/input` — follow-up text for a running
/// continuable child (`agent_send_input`). The desktop bridge's
/// `subagents/prompt` maps here; `queue` and `steer` deliveries both land at
/// the child's next step boundary.
async fn send_subagent_input(
    State(state): State<RuntimeApiState>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let text = body
        .get("text")
        .and_then(Value::as_str)
        .or_else(|| body.get("message").and_then(Value::as_str))
        .map(str::to_string)
        .or_else(|| {
            body.get("content").and_then(Value::as_array).map(|parts| {
                parts
                    .iter()
                    .filter_map(|part| {
                        (part.get("type").and_then(Value::as_str) == Some("text"))
                            .then(|| part.get("text").and_then(Value::as_str))
                            .flatten()
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            })
        })
        .filter(|text| !text.trim().is_empty())
        .ok_or_else(|| ApiError::bad_request("sub-agent input requires text"))?;
    state
        .runtime_threads
        .send_subagent_input(&id, text)
        .await
        .map_err(map_thread_err)?;
    Ok(Json(json!({ "accepted": true })))
}

/// `POST /v1/subagents/{id}/cancel` — stop a running child. Terminal or
/// absent children are accepted no-ops.
async fn cancel_subagent(
    State(state): State<RuntimeApiState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    state
        .runtime_threads
        .cancel_subagent(&id)
        .await
        .map_err(map_thread_err)?;
    Ok(Json(json!({ "accepted": true })))
}

async fn workspace_status(
    State(state): State<RuntimeApiState>,
) -> Result<Json<WorkspaceStatusResponse>, ApiError> {
    // `collect_workspace_status` runs 4+ sequential git subprocesses; keep
    // them off the async workers (the server may run with as few as 2).
    let workspace = state.workspace.clone();
    let status = tokio::task::spawn_blocking(move || collect_workspace_status(&workspace))
        .await
        .map_err(|e| ApiError::internal(format!("workspace status task failed: {e}")))?;
    Ok(Json(status))
}

async fn list_skills(
    State(state): State<RuntimeApiState>,
) -> Result<Json<SkillsResponse>, ApiError> {
    let (registry, directories, skills_dir) = discover_skills_blocking(&state).await?;
    // `skill_entry_is_bundled` canonicalizes two paths per bundled skill:
    // with the discovery on the blocking pool, not per row on the worker.
    let bundle_dir = skills_dir.clone();
    let (registry, bundled) = tokio::task::spawn_blocking(move || {
        let bundled: HashSet<String> = registry
            .list()
            .iter()
            .filter(|skill| skill_entry_is_bundled(skill, &bundle_dir))
            .map(|skill| skill.name.clone())
            .collect();
        (registry, bundled)
    })
    .await
    .map_err(|e| ApiError::internal(format!("skills discovery task failed: {e}")))?;
    let skill_state = state.skill_state.lock().await;
    let skills = registry
        .list()
        .iter()
        .map(|skill| SkillEntry {
            name: skill.name.clone(),
            description: skill.description.clone(),
            path: skill.path.clone(),
            enabled: skill_state.is_enabled(&skill.name),
            is_bundled: bundled.contains(&skill.name),
            when_to_use: skill.when_to_use.clone(),
            allowed_tools: skill.allowed_tools.clone(),
            user_invocable: skill.user_invocable,
            paths: skill.paths.clone(),
            version: skill.version.clone(),
            source: format!("{:?}", skill.loaded_from),
        })
        .collect();
    Ok(Json(SkillsResponse {
        directory: skills_dir,
        directories,
        warnings: registry.warnings().to_vec(),
        skills,
    }))
}

async fn set_skill_enabled(
    State(state): State<RuntimeApiState>,
    Path(name): Path<String>,
    Json(req): Json<SetSkillEnabledRequest>,
) -> Result<Json<SetSkillEnabledResponse>, ApiError> {
    let (registry, directories, _skills_dir) = discover_skills_blocking(&state).await?;
    let exists = registry.list().iter().any(|skill| skill.name == name);
    if !exists {
        return Err(ApiError::not_found(format!(
            "skill '{name}' not found in searched directories: {}",
            format_skill_search_paths(&directories)
        )));
    }

    // A file read and an fsync'd atomic write: off the runtime worker. The
    // guard stays held so a concurrent toggle cannot interleave.
    let mut store = state.skill_state.lock().await;
    *store = tokio::task::spawn_blocking({
        let mut store = (*store).clone();
        let name = name.clone();
        move || {
            store.set_enabled(&name, req.enabled)?;
            Ok::<_, anyhow::Error>(store)
        }
    })
    .await
    .map_err(|err| ApiError::internal(format!("persist skill state: {err}")))?
    .map_err(|err| ApiError::internal(format!("persist skill state: {err}")))?;
    Ok(Json(SetSkillEnabledResponse {
        name,
        enabled: req.enabled,
    }))
}

async fn decide_approval(
    State(state): State<RuntimeApiState>,
    Path(approval_id): Path<String>,
    Json(req): Json<DecideApprovalBody>,
) -> Result<Json<DecideApprovalResponse>, ApiError> {
    let decision = match req.decision.as_str() {
        "allow" => ExternalApprovalDecision::Allow {
            remember: req.remember,
        },
        "deny" => ExternalApprovalDecision::Deny {
            remember: req.remember,
        },
        other => {
            return Err(ApiError::bad_request(format!(
                "invalid decision '{other}'; expected \"allow\" or \"deny\""
            )));
        }
    };
    let delivered = state
        .runtime_threads
        .deliver_external_approval(&approval_id, decision);
    if !delivered {
        return Err(ApiError::not_found(format!(
            "no pending approval with id '{approval_id}'"
        )));
    }
    Ok(Json(DecideApprovalResponse {
        ok: true,
        approval_id,
        decision: req.decision,
        delivered,
    }))
}

async fn submit_user_input(
    State(state): State<RuntimeApiState>,
    Path((thread_id, input_id)): Path<(String, String)>,
    Json(req): Json<SubmitUserInputBody>,
) -> Result<Json<SubmitUserInputResponse>, ApiError> {
    use crate::tools::user_input::{UserInputAnswer, UserInputResponse};
    let answers: Vec<UserInputAnswer> = req
        .answers
        .into_iter()
        .map(|a| UserInputAnswer {
            id: a.id,
            label: a.label,
            value: a.value,
        })
        .collect();
    let response = UserInputResponse { answers };
    let delivered = state
        .runtime_threads
        .submit_user_input(&thread_id, &input_id, response)
        .await
        .map_err(map_thread_err)?;
    Ok(Json(SubmitUserInputResponse {
        ok: true,
        input_id,
        delivered,
    }))
}

/// One registry model projected for GUI consumers.
#[derive(Debug, Serialize)]
struct ModelEntry {
    id: String,
    provider: String,
    aliases: Vec<String>,
    supports_tools: bool,
    supports_reasoning: bool,
    default: bool,
    /// Approximate context window in tokens (absent when unknown), so a GUI
    /// can render context occupancy without hard-coding model tables.
    #[serde(skip_serializing_if = "Option::is_none")]
    context_window: Option<u32>,
}

/// The available-models catalog for the preset center: the store's rows,
/// then — for every route the store lists none for — config.toml's single
/// `[providers.<route>] model` as that route's one row. That is the row the
/// desktop Models page shows for the same route (desktop `host::llm`
/// `insert_model_row`), so a provider configured before the catalog existed,
/// or by hand for the CLI, lists on both pages or neither and the pickers
/// can select it. A route the Models page cataloged is the store's alone; one
/// whose rows were all removed carries no `model` mirror either (the page's
/// `write_models` clears it); one naming no model serves the provider's
/// default, which is not a model this catalog could name. Absent or
/// unreadable store — with a warning — leaves the mirrors, so the preset
/// page still renders (the catalog endpoints themselves refuse; see
/// `catalog_store`). Known limitation: the mirrors read the process's
/// load-time `Config`, so a hand-edited `[providers.<route>] model` shows
/// after a restart, like every provider edit.
fn read_model_catalog(
    store: Option<&codesmith_state::StateStore>,
    config: &Config,
) -> Vec<codesmith_state::AvailableModel> {
    let mut rows = match store {
        Some(store) => store.list_available_models().unwrap_or_else(|err| {
            tracing::warn!(
                %err,
                "available-models catalog unreadable; the preset model pickers list config.toml's models only this once"
            );
            Vec::new()
        }),
        None => Vec::new(),
    };
    for row in config_model_mirrors(config) {
        if !rows.iter().any(|stored| stored.provider == row.provider) {
            rows.push(row);
        }
    }
    // `list_available_models`'s listing order, kept whole: providers
    // lexical, and — the sort being stable — each provider's stored rows in
    // their stored order.
    rows.sort_by_key(|row| row.provider.clone());
    rows
}

/// config.toml's single model per route — every `[providers.<builtin>]` and
/// `[[providers.custom]]` entry that names one — as catalog rows.
fn config_model_mirrors(config: &Config) -> Vec<codesmith_state::AvailableModel> {
    let mut rows: Vec<codesmith_state::AvailableModel> = ApiProvider::all()
        .iter()
        .filter_map(|kind| {
            let table = config.provider_config_for(*kind)?;
            mirrored_model_row(
                kind.as_str(),
                &table.model,
                &table.display_model,
                &table.context_window,
                &table.vision,
            )
        })
        .collect();
    if let Some(providers) = config.providers.as_ref() {
        rows.extend(providers.custom.iter().filter_map(|entry| {
            mirrored_model_row(
                &entry.id,
                &entry.model,
                &entry.display_model,
                &entry.context_window,
                &entry.vision,
            )
        }));
    }
    rows
}

/// One route's config.toml single `model` as its catalog row (the same
/// fields the Models page mirrors into the table); `None` when the route
/// names none.
fn mirrored_model_row(
    route: &str,
    model: &Option<String>,
    display_model: &Option<String>,
    context_window: &Option<u32>,
    vision: &Option<bool>,
) -> Option<codesmith_state::AvailableModel> {
    let model_id = model
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())?
        .to_string();
    Some(codesmith_state::AvailableModel {
        provider: route.to_string(),
        model_id,
        display_name: display_model
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_string),
        context_window: context_window.map(i64::from),
        vision: vision.unwrap_or(false),
        position: 0,
        updated_at: 0,
    })
}

/// `GET /v1/presets` — the preset-center snapshot: tier catalog, selection
/// and diy deviation, every catalog key's effective value/source/baselines,
/// the available-models catalog its model pickers list, and the raw
/// config.toml tree (secrets masked). The desktop's Presets settings section
/// renders exactly this; see `preset_center`.
async fn preset_snapshot(
    State(state): State<RuntimeApiState>,
) -> Result<Json<crate::preset_center::PresetSnapshot>, ApiError> {
    let config = state.config.clone();
    let workspace = state.workspace.clone();
    let store = state.state_store.clone();
    let config_path = codesmith_config::resolve_config_path(None)
        .map_err(|err| ApiError::internal(format!("config path: {err}")))?;
    let snapshot = tokio::task::spawn_blocking(move || {
        crate::preset_center::snapshot(
            &config,
            &workspace,
            &config_path,
            &read_model_catalog(store.as_deref(), &config),
        )
    })
    .await
    .map_err(|err| ApiError::internal(format!("preset snapshot task: {err}")))?
    .map_err(|err| ApiError::internal(format!("preset snapshot: {err}")))?;
    Ok(Json(snapshot))
}

/// `POST /v1/presets/apply` — a batch of preset-center ops (selectPreset /
/// set / unset) written surgically into the user's config.toml. Rejects the
/// whole batch (400, `[code] message`) on any unknown key, bad value, or
/// non-resettable unset; a rejected batch leaves the file untouched.
async fn preset_apply(
    State(state): State<RuntimeApiState>,
    Json(ops): Json<Vec<crate::preset_center::PresetOp>>,
) -> Result<Json<crate::preset_center::PresetSnapshot>, ApiError> {
    if ops.is_empty() {
        return preset_snapshot(State(state)).await;
    }
    let config = state.config.clone();
    let workspace = state.workspace.clone();
    let store = state.state_store.clone();
    let config_path = codesmith_config::resolve_config_path(None)
        .map_err(|err| ApiError::internal(format!("config path: {err}")))?;
    let snapshot = tokio::task::spawn_blocking(move || {
        crate::preset_center::apply(
            &ops,
            &config,
            &workspace,
            &config_path,
            &read_model_catalog(store.as_deref(), &config),
        )
    })
    .await
    .map_err(|err| ApiError::internal(format!("preset apply task: {err}")))?
    .map_err(|err| ApiError::bad_request(format!("[{}] {}", err.code, err.message)))?;
    Ok(Json(snapshot))
}

/// `GET /v1/models[?provider=<route>]` — the active provider's model catalog
/// with the effective default flagged, so a GUI can render its model picker
/// (read-only; selection stays per thread/turn). A named `provider` answers
/// that route's registry rows alone, without a default row: the default is
/// the active provider's.
#[derive(serde::Deserialize)]
struct ListModelsQuery {
    provider: Option<String>,
}

async fn list_models(
    State(state): State<RuntimeApiState>,
    Query(query): Query<ListModelsQuery>,
) -> Result<Json<Vec<ModelEntry>>, ApiError> {
    let registry = ModelRegistry::default();
    // The default a client should offer is the model a new session actually
    // runs (`Config::default_model`: the active provider's slot model, the
    // custom entry, then `main_model`). The static registry alone
    // never names a provider-scoped custom model, so its list would mark the
    // wrong default and carry no row for the configured one — and the
    // desktop bridge's model seat reads exactly this catalog.
    let configured_default = state.config.default_model();
    // Only the active provider's rows are routable: every other builtin's
    // models would be offered with no key and no base URL to serve them.
    // Known limitation: the active provider's registry rows are listed even
    // when the user's gateway serves a different set; the configured default
    // row is always present, whatever the registry knows.
    // An explicitly named route — the desktop's model settings ask for a
    // builtin they are not switched to — answers that route's registry rows
    // alone (found in the desktop review: every other route's list was empty).
    let (active_provider, default_model) = match query
        .provider
        .as_deref()
        .map(str::trim)
        .filter(|provider| !provider.is_empty())
    {
        Some(provider) => (provider.to_string(), None),
        None => (
            state.config.api_provider().as_str().to_string(),
            Some(configured_default),
        ),
    };
    let mut entries: Vec<ModelEntry> = registry
        .list()
        .into_iter()
        .filter(|m| m.provider.as_str() == active_provider)
        .map(|m| ModelEntry {
            default: Some(m.id.as_str()) == default_model.as_deref(),
            context_window: codesmith_agent::models::context_window_for_model(&m.id),
            id: m.id,
            provider: m.provider.as_str().to_string(),
            aliases: m.aliases,
            supports_tools: m.supports_tools,
            supports_reasoning: m.supports_reasoning,
        })
        .collect();
    // The available-models catalog: a route's cataloged rows are routable
    // exactly like its registry rows (same key and endpoint, another model
    // id), so the picker lists them too; an id already listed is not
    // repeated — an id the registry lists keeps its aliases and capability
    // flags, but the catalog's explicit window is the user's override, the
    // way a `[providers.<route>] context_window` is. Read off the async
    // workers — it is a database query.
    let catalog_store = state.state_store.clone();
    let catalog_provider = active_provider.clone();
    let catalog = match catalog_store {
        Some(store) => tokio::task::spawn_blocking(move || {
            store
                .available_models_for(&catalog_provider)
                .map_err(|err| format!("{err:#}"))
        })
        .await
        .map_err(|err| ApiError::internal(format!("catalog read join failed: {err}")))?
        .map_err(ApiError::internal)?,
        None => Vec::new(),
    };
    for row in catalog {
        if let Some(entry) = entries.iter_mut().find(|entry| entry.id == row.model_id) {
            if let Some(window) = row
                .context_window
                .and_then(|window| u32::try_from(window).ok())
            {
                entry.context_window = Some(window);
            }
            continue;
        }
        entries.push(ModelEntry {
            default: Some(row.model_id.as_str()) == default_model.as_deref(),
            context_window: row
                .context_window
                .and_then(|window| u32::try_from(window).ok())
                .or_else(|| codesmith_agent::models::context_window_for_model(&row.model_id)),
            id: row.model_id,
            provider: row.provider,
            aliases: Vec::new(),
            // The catalog says nothing about tool support; a cataloged model
            // is assumed tool-capable — the assumption the configured
            // default row below makes.
            supports_tools: true,
            supports_reasoning: false,
        });
    }
    if let Some(default_model) = default_model
        && !entries.iter().any(|entry| entry.default)
    {
        entries.push(ModelEntry {
            id: default_model.clone(),
            provider: state.config.api_provider().as_str().to_string(),
            default: true,
            context_window: codesmith_agent::models::context_window_for_model(&default_model),
            aliases: Vec::new(),
            // A configured gateway model the registry does not know is
            // assumed tool-capable — the same assumption a custom
            // OpenAI-compatible route makes.
            supports_tools: true,
            supports_reasoning: false,
        });
    }
    Ok(Json(entries))
}

/// One row of a `PUT /v1/models/catalog/{provider}` body: the identity and
/// attributes the caller owns; the route, position and timestamp are the
/// store's to assign.
#[derive(Debug, Default, Deserialize)]
struct CatalogRow {
    model_id: String,
    #[serde(default)]
    display_name: Option<String>,
    #[serde(default)]
    context_window: Option<i64>,
    #[serde(default)]
    vision: bool,
}

/// The store behind the catalog endpoints: the handle `state_store` carries,
/// or 503 — the catalog is authored data and does not degrade like the index.
fn catalog_store(state: &RuntimeApiState) -> Result<Arc<codesmith_state::StateStore>, ApiError> {
    state.state_store.clone().ok_or_else(|| {
        ApiError::unavailable(
            "the available-models catalog and the workspace model preferences live in ~/.codesmith/state.db, which this process could not open",
        )
    })
}

/// Whether `provider` may carry catalog rows: a builtin provider slug (exact
/// spelling) or a `[[providers.custom]]` id the running fold knows — or one
/// config.toml declares now. The Models page writes a new route's declaration
/// to config.toml before it asks the backend to catalog it (desktop
/// `settings.rs` `provider_mutate`), and the backend's `Config` is a
/// load-time snapshot: without the file, a brand-new custom route's first
/// catalog write was refused until a restart. Known limitation: the file
/// settles the declaration only — serving the route still takes a restart,
/// as every provider edit does.
fn route_is_catalogable(config: &Config, provider: &str) -> bool {
    codesmith_config::ProviderKind::ALL
        .iter()
        .any(|kind| kind.as_str() == provider)
        || config
            .providers
            .as_ref()
            .is_some_and(|providers| providers.custom.iter().any(|entry| entry.id == provider))
}

/// The config.toml fallback for [`route_is_catalogable`]: a synchronous
/// file read plus TOML parse, so callers run it on the blocking pool.
fn route_declared_in_config_file(provider: &str) -> bool {
    codesmith_config::ConfigStore::load(None).is_ok_and(|store| {
        store
            .config
            .providers
            .custom
            .iter()
            .any(|entry| entry.id == provider)
    })
}

/// `GET /v1/workspace/models` — every workspace's model preference (see
/// `codesmith_state::WorkspaceModel`), in path order; the desktop's
/// workspace Preferences dialog and its bridge read it. Live like the
/// catalog: a write landing while the process runs shows here at once.
async fn workspace_models(
    State(state): State<RuntimeApiState>,
) -> Result<Json<Vec<codesmith_state::WorkspaceModel>>, ApiError> {
    let store = catalog_store(&state)?;
    let rows = tokio::task::spawn_blocking(move || {
        store
            .list_workspace_models()
            .map_err(|err| format!("{err:#}"))
    })
    .await
    .map_err(|err| ApiError::internal(format!("workspace models read join failed: {err}")))?
    .map_err(ApiError::internal)?;
    Ok(Json(rows))
}

/// The `PUT /v1/workspace/models` body: a workspace directory and the two
/// models, each absent or blank = follow the global config.
#[derive(Debug, Deserialize)]
struct WorkspaceModelRequest {
    workspace: PathBuf,
    #[serde(default)]
    main_model: Option<String>,
    #[serde(default)]
    worker_model: Option<String>,
}

/// `PUT /v1/workspace/models` — store one workspace's preference. `workspace`
/// is canonicalized when the directory resolves (an unreadable one keeps its
/// spelling), so the CLI's cwd and the desktop's registration address one
/// row; neither model set removes the row. Answers the stored row, or `null`
/// for a removal. Changing sessions that already exist is the caller's job
/// (the desktop bridge PATCHes its threads onto the change).
async fn put_workspace_model(
    State(state): State<RuntimeApiState>,
    Json(req): Json<WorkspaceModelRequest>,
) -> Result<Json<Option<codesmith_state::WorkspaceModel>>, ApiError> {
    let store = catalog_store(&state)?;
    let stored = tokio::task::spawn_blocking(move || {
        let workspace = std::fs::canonicalize(&req.workspace).unwrap_or(req.workspace);
        store
            .upsert_workspace_model(&codesmith_state::WorkspaceModel {
                workspace: workspace.to_string_lossy().into_owned(),
                main_model: req.main_model,
                worker_model: req.worker_model,
                updated_at: 0,
            })
            .map_err(|err| format!("{err:#}"))
    })
    .await
    .map_err(|err| ApiError::internal(format!("workspace models write join failed: {err}")))?
    .map_err(ApiError::bad_request)?;
    Ok(Json(stored))
}

/// The stored model preference for `workspace` (canonicalized when the
/// directory resolves), read off the runtime worker; `None` when the process
/// has no state store, the workspace has no row, or the read failed (logged —
/// the thread still takes the config default).
async fn preferred_workspace_models(
    state: &RuntimeApiState,
    workspace: &std::path::Path,
) -> Option<codesmith_state::WorkspaceModel> {
    let store = state.state_store.clone()?;
    let workspace = workspace.to_path_buf();
    // Both failure layers reach the log below: a store error, and a join
    // failure (the blocking task panicked or was cancelled at shutdown) —
    // the latter used to leave through `.ok()?` silently.
    let read = tokio::task::spawn_blocking(move || {
        let key = std::fs::canonicalize(&workspace).unwrap_or(workspace);
        store
            .workspace_model(&key.to_string_lossy())
            .map_err(|err| format!("{err:#}"))
    })
    .await
    .map_err(|err| format!("workspace models read join failed: {err}"))
    .and_then(|read| read);
    match read {
        Ok(row) => row,
        Err(err) => {
            tracing::warn!(
                target: "codesmith::runtime_api",
                %err,
                "workspace models unavailable; the thread takes the config default"
            );
            None
        }
    }
}

/// `GET /v1/models/catalog` — the whole available-models catalog, providers
/// in lexical order and each provider's rows with its default (first row)
/// first; the desktop Models page and the preset center's picker read it.
/// Live: a write landing while the process runs shows here at once (model
/// resolution itself is a load-time snapshot — see
/// `Config::load_available_models`).
async fn models_catalog(
    State(state): State<RuntimeApiState>,
) -> Result<Json<Vec<codesmith_state::AvailableModel>>, ApiError> {
    let store = catalog_store(&state)?;
    let rows = tokio::task::spawn_blocking(move || {
        store
            .list_available_models()
            .map_err(|err| format!("{err:#}"))
    })
    .await
    .map_err(|err| ApiError::internal(format!("catalog read join failed: {err}")))?
    .map_err(ApiError::internal)?;
    Ok(Json(rows))
}

/// `PUT /v1/models/catalog/{provider}` — replace one route's rows with the
/// body's list (rows absent from it are dropped). The route must be a builtin
/// slug or a declared custom id; an empty or repeated model id is refused by
/// the store before anything is written. Answers the route's stored rows.
/// Known limitation: config.toml's `[providers.<route>] model` is not written
/// here — the desktop bridge mirrors the first row there, so a CLI without
/// the catalog keeps its default.
async fn replace_models_catalog(
    State(state): State<RuntimeApiState>,
    Path(provider): Path<String>,
    Json(rows): Json<Vec<CatalogRow>>,
) -> Result<Json<Vec<codesmith_state::AvailableModel>>, ApiError> {
    let provider = provider.trim().to_string();
    let catalogable = if route_is_catalogable(&state.config, &provider) {
        true
    } else {
        // The file fallback reads and parses config.toml: off the worker,
        // like the catalog write below.
        let candidate = provider.clone();
        tokio::task::spawn_blocking(move || route_declared_in_config_file(&candidate))
            .await
            .map_err(|err| ApiError::internal(format!("config read join failed: {err}")))?
    };
    if !catalogable {
        return Err(ApiError::bad_request(format!(
            "provider {provider:?} is neither a builtin provider nor a declared [[providers.custom]] entry"
        )));
    }
    let models: Vec<codesmith_state::AvailableModel> = rows
        .into_iter()
        .map(|row| codesmith_state::AvailableModel {
            provider: provider.clone(),
            model_id: row.model_id,
            display_name: row.display_name,
            context_window: row.context_window,
            vision: row.vision,
            position: 0,
            updated_at: 0,
        })
        .collect();
    let store = catalog_store(&state)?;
    let written = tokio::task::spawn_blocking(move || {
        store
            .replace_available_models(&provider, &models)
            .map_err(|err| format!("{err:#}"))
    })
    .await
    .map_err(|err| ApiError::internal(format!("catalog write join failed: {err}")))?
    .map_err(ApiError::bad_request)?;
    Ok(Json(written))
}

async fn runtime_info(State(state): State<RuntimeApiState>) -> Json<RuntimeInfoResponse> {
    Json(RuntimeInfoResponse {
        bind_host: state.bind_host.clone(),
        port: state.bind_port,
        auth_required: state.auth_required,
        version: env!("CARGO_PKG_VERSION"),
        commit: option_env!("CODESMITH_BUILD_SHA"),
    })
}

async fn list_mcp_servers(
    State(state): State<RuntimeApiState>,
) -> Result<Json<McpServersResponse>, ApiError> {
    // The MCP config is a file read: off the runtime worker.
    let config_path = state.mcp_config_path.clone();
    let config = tokio::task::spawn_blocking(move || load_mcp_config_or_default(&config_path))
        .await
        .map_err(|e| ApiError::internal(format!("MCP config task failed: {e}")))??;
    let pool = McpPool::new(config.clone());
    let _errors = connect_all_bounded(&pool).await;
    let connected: HashSet<String> = pool.connected_servers().into_iter().collect();

    let mut servers = Vec::new();
    for (name, server_cfg) in config.servers {
        servers.push(McpServerEntry {
            name: name.clone(),
            enabled: server_cfg.is_enabled(),
            required: server_cfg.required,
            command: server_cfg.command.clone(),
            url: server_cfg.url.clone(),
            transport: codesmith_agent_runtime::mcp::mcp_transport_label(
                server_cfg.transport.as_deref(),
                server_cfg.url.is_some(),
            )
            .unwrap_or("invalid")
            .to_string(),
            connected: connected.contains(&name),
            enabled_tools: server_cfg.enabled_tools.clone(),
            disabled_tools: server_cfg.disabled_tools.clone(),
        });
    }
    servers.sort_by(|a, b| a.name.cmp(&b.name));

    Ok(Json(McpServersResponse { servers }))
}

async fn list_mcp_tools(
    State(state): State<RuntimeApiState>,
    Query(query): Query<McpToolsQuery>,
) -> Result<Json<McpToolsResponse>, ApiError> {
    // The MCP config is a file read: off the runtime worker.
    let config_path = state.mcp_config_path.clone();
    let pool = tokio::task::spawn_blocking(move || McpPool::from_config_path(&config_path))
        .await
        .map_err(|e| ApiError::internal(format!("MCP config task failed: {e}")))?
        .map_err(|e| ApiError::internal(format!("Failed to load MCP config: {e}")))?;
    let _errors = connect_all_bounded(&pool).await;

    let mut tools = Vec::new();
    for (prefixed_name, tool) in pool.all_tools() {
        let Ok((server, name)) =
            codesmith_agent_runtime::mcp::parse_mcp_tool_model_name(&prefixed_name)
        else {
            continue;
        };

        if let Some(filter) = query.server.as_deref()
            && server != filter
        {
            continue;
        }

        tools.push(McpToolEntry {
            server: server.to_string(),
            name: name.to_string(),
            prefixed_name,
            description: tool.description.clone(),
            input_schema: tool.input_schema.clone(),
        });
    }

    tools.sort_by(|a, b| a.server.cmp(&b.server).then_with(|| a.name.cmp(&b.name)));

    Ok(Json(McpToolsResponse { tools }))
}

async fn list_automations(
    State(state): State<RuntimeApiState>,
) -> Result<Json<Vec<AutomationRecord>>, ApiError> {
    let automations = automation_call(&state.automations, |manager| manager.list_automations())
        .await
        .map_err(|e| ApiError::internal(format!("Failed to list automations: {e}")))?;
    Ok(Json(automations))
}

async fn create_automation(
    State(state): State<RuntimeApiState>,
    Json(req): Json<CreateAutomationRequest>,
) -> Result<(StatusCode, Json<AutomationRecord>), ApiError> {
    let automation = automation_call(&state.automations, |manager| manager.create_automation(req))
        .await
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
    Ok((StatusCode::CREATED, Json(automation)))
}

async fn get_automation(
    State(state): State<RuntimeApiState>,
    Path(id): Path<String>,
) -> Result<Json<AutomationRecord>, ApiError> {
    let automation = automation_call(&state.automations, move |manager| {
        manager.get_automation(&id)
    })
    .await
    .map_err(map_automation_err)?;
    Ok(Json(automation))
}

async fn update_automation(
    State(state): State<RuntimeApiState>,
    Path(id): Path<String>,
    Json(req): Json<UpdateAutomationRequest>,
) -> Result<Json<AutomationRecord>, ApiError> {
    let automation = automation_call(&state.automations, move |manager| {
        manager.update_automation(&id, req)
    })
    .await
    .map_err(map_automation_err)?;
    Ok(Json(automation))
}

async fn delete_automation(
    State(state): State<RuntimeApiState>,
    Path(id): Path<String>,
) -> Result<Json<AutomationRecord>, ApiError> {
    let automation = automation_call(&state.automations, move |manager| {
        manager.delete_automation(&id)
    })
    .await
    .map_err(map_automation_err)?;
    Ok(Json(automation))
}

async fn run_automation(
    State(state): State<RuntimeApiState>,
    Path(id): Path<String>,
) -> Result<Json<AutomationRunRecord>, ApiError> {
    // Off the worker: the run record is an fsync write made while the task
    // is enqueued, under the manager lock — the same path `automation_call`
    // and the scheduler take, so neither a runtime worker nor a scheduler
    // tick waits on the disk write (the inline call held the tokio lock
    // across the await and blocked the scheduler's `blocking_lock`).
    let manager = crate::automation_manager::wrap_automation_manager(state.automations.clone());
    let task_manager = wrap_task_manager(state.task_manager.clone());
    let run = manager
        .run_now(&id, &task_manager)
        .await
        .map_err(map_automation_err)?;
    Ok(Json(run))
}

async fn pause_automation(
    State(state): State<RuntimeApiState>,
    Path(id): Path<String>,
) -> Result<Json<AutomationRecord>, ApiError> {
    let automation = automation_call(&state.automations, move |manager| {
        manager.pause_automation(&id)
    })
    .await
    .map_err(map_automation_err)?;
    Ok(Json(automation))
}

async fn resume_automation(
    State(state): State<RuntimeApiState>,
    Path(id): Path<String>,
) -> Result<Json<AutomationRecord>, ApiError> {
    let automation = automation_call(&state.automations, move |manager| {
        manager.resume_automation(&id)
    })
    .await
    .map_err(map_automation_err)?;
    Ok(Json(automation))
}

async fn list_automation_runs(
    State(state): State<RuntimeApiState>,
    Path(id): Path<String>,
    Query(query): Query<AutomationRunsQuery>,
) -> Result<Json<Vec<AutomationRunRecord>>, ApiError> {
    let runs = automation_call(&state.automations, move |manager| {
        manager.list_runs(&id, query.limit)
    })
    .await
    .map_err(map_automation_err)?;
    Ok(Json(runs))
}

async fn get_thread(
    State(state): State<RuntimeApiState>,
    Path(id): Path<String>,
) -> Result<Json<ThreadDetail>, ApiError> {
    let runtime = if state
        .runtime_threads
        .has_thread(&id)
        .map_err(map_thread_err)?
    {
        Some(
            state
                .runtime_threads
                .get_thread_detail(&id)
                .await
                .map_err(map_thread_err)?,
        )
    } else {
        None
    };
    // The session file is the conversation record: project it on every read
    // so a thread opened from the terminal (or one whose session grew since
    // the runtime last wrote) is never a stale copy. Live/runtime turns the
    // session does not hold yet are merged in by the projection.
    if let Some(session) = load_saved_session(&state, &id).await? {
        return Ok(Json(project_saved_session_detail(&session, runtime)));
    }
    runtime
        .map(Json)
        .ok_or_else(|| ApiError::not_found(format!("Thread not found: {id}")))
}

async fn update_thread(
    State(state): State<RuntimeApiState>,
    Path(id): Path<String>,
    Json(req): Json<UpdateThreadRequest>,
) -> Result<Json<ThreadRecord>, ApiError> {
    ensure_thread_materialized(&state, &id).await?;
    let thread = state
        .runtime_threads
        .update_thread(&id, req)
        .await
        .map_err(map_thread_err)?;
    Ok(Json(thread))
}

/// `GET /v1/threads/{id}/goal` — the live goal of one thread, plus whether
/// its engine is loaded. A `loaded: false` answer means the durable journal
/// is the client's fallback; reading a session must not spawn an engine.
async fn get_thread_goal(
    State(state): State<RuntimeApiState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    if !state
        .runtime_threads
        .has_thread(&id)
        .map_err(map_thread_err)?
    {
        // A not-yet-opened session has no runtime state: report "not loaded,
        // no goal" rather than 404 — viewing a session must not require an
        // engine or a materialized thread.
        if saved_session_exists(&state, &id).await? {
            return Ok(Json(json!({ "loaded": false, "goal": null })));
        }
        return Err(ApiError::not_found(format!("Thread not found: {id}")));
    }
    let (loaded, goal) = state
        .runtime_threads
        .goal_peek(&id)
        .await
        .map_err(map_thread_err)?;
    Ok(Json(json!({ "loaded": loaded, "goal": goal })))
}

/// The one desktop GoalBar mutation body.
#[derive(Debug, Deserialize)]
struct ThreadGoalActionRequest {
    /// `edit` | `pause` | `resume` | `clear`.
    action: String,
    /// Replacement objective for `edit`.
    #[serde(default)]
    objective: Option<String>,
    /// Replacement token budget for `edit` (absent keeps the current one).
    #[serde(default)]
    token_budget: Option<u32>,
}

/// `POST /v1/threads/{id}/goal` — edit, pause, resume or clear the live
/// goal. The engine reads the same shared state on its next turn.
async fn set_thread_goal(
    State(state): State<RuntimeApiState>,
    Path(id): Path<String>,
    Json(req): Json<ThreadGoalActionRequest>,
) -> Result<Json<Value>, ApiError> {
    let action = match req.action.trim().to_ascii_lowercase().as_str() {
        "edit" => GoalAction::Edit {
            objective: req.objective.unwrap_or_default(),
            token_budget: req.token_budget,
        },
        "pause" => GoalAction::Pause,
        "resume" => GoalAction::Resume,
        "clear" => GoalAction::Clear,
        other => {
            return Err(ApiError::bad_request(format!(
                "unsupported goal action {other:?} (edit|pause|resume|clear)"
            )));
        }
    };
    ensure_thread_materialized(&state, &id).await?;
    let goal = state
        .runtime_threads
        .apply_goal_action(&id, action)
        .await
        .map_err(map_thread_err)?;
    Ok(Json(json!({ "goal": goal })))
}

async fn resume_thread(
    State(state): State<RuntimeApiState>,
    Path(id): Path<String>,
) -> Result<Json<ThreadRecord>, ApiError> {
    ensure_thread_materialized(&state, &id).await?;
    let thread = state
        .runtime_threads
        .resume_thread(&id)
        .await
        .map_err(map_thread_err)?;
    Ok(Json(thread))
}

async fn fork_thread(
    State(state): State<RuntimeApiState>,
    Path(id): Path<String>,
) -> Result<(StatusCode, Json<ThreadRecord>), ApiError> {
    ensure_thread_materialized(&state, &id).await?;
    let thread = state
        .runtime_threads
        .fork_thread(&id)
        .await
        .map_err(map_thread_err)?;
    Ok((StatusCode::CREATED, Json(thread)))
}

async fn start_thread_turn(
    State(state): State<RuntimeApiState>,
    Path(id): Path<String>,
    Json(req): Json<StartTurnRequest>,
) -> Result<(StatusCode, Json<StartTurnResponse>), ApiError> {
    // Materialize a session-backed thread before running; an unknown id is
    // left to `start_turn`'s own admission so an over-budget attachment is
    // refused (400) before the thread lookup (404), as it always was.
    if state
        .runtime_threads
        .has_thread(&id)
        .map_err(map_thread_err)?
        || saved_session_exists(&state, &id).await?
    {
        ensure_thread_materialized(&state, &id).await?;
    }
    let turn = state
        .runtime_threads
        .start_turn(&id, req)
        .await
        .map_err(map_thread_err)?;
    let thread = state
        .runtime_threads
        .get_thread(&id)
        .await
        .map_err(map_thread_err)?;
    Ok((
        StatusCode::CREATED,
        Json(StartTurnResponse { thread, turn }),
    ))
}

async fn steer_thread_turn(
    State(state): State<RuntimeApiState>,
    Path((id, turn_id)): Path<(String, String)>,
    Json(req): Json<SteerTurnRequest>,
) -> Result<Json<TurnRecord>, ApiError> {
    let turn = state
        .runtime_threads
        .steer_turn(&id, &turn_id, req)
        .await
        .map_err(map_thread_err)?;
    Ok(Json(turn))
}

/// `POST /v1/threads/{id}/queue` — park one prompt on the thread's queue,
/// or start it right away when the thread is idle with nothing waiting.
async fn enqueue_thread_item(
    State(state): State<RuntimeApiState>,
    Path(id): Path<String>,
    Json(req): Json<EnqueueRequest>,
) -> Result<(StatusCode, Json<EnqueueResponse>), ApiError> {
    // Same ordering as `start_turn`: an unknown id still gets the runtime's
    // own admission/404, so the attachment budget is checked first.
    if state
        .runtime_threads
        .has_thread(&id)
        .map_err(map_thread_err)?
        || saved_session_exists(&state, &id).await?
    {
        ensure_thread_materialized(&state, &id).await?;
    }
    let response = state
        .runtime_threads
        .enqueue(&id, req)
        .await
        .map_err(map_thread_err)?;
    Ok((StatusCode::CREATED, Json(response)))
}

/// `PATCH /v1/threads/{id}/queue/{item_id}` — text-only edit (the item's
/// attachments stay as enqueued).
async fn edit_thread_queue_item(
    State(state): State<RuntimeApiState>,
    Path((id, item_id)): Path<(String, String)>,
    Json(req): Json<EditQueuedRequest>,
) -> Result<Json<QueuedItemRecord>, ApiError> {
    let item = state
        .runtime_threads
        .edit_queued(&id, &item_id, req)
        .await
        .map_err(map_thread_err)?;
    Ok(Json(item))
}

/// `DELETE /v1/threads/{id}/queue/{item_id}` — drop one queued prompt.
async fn remove_thread_queue_item(
    State(state): State<RuntimeApiState>,
    Path((id, item_id)): Path<(String, String)>,
) -> Result<Json<QueuedItemRecord>, ApiError> {
    let item = state
        .runtime_threads
        .remove_queued(&id, &item_id)
        .await
        .map_err(map_thread_err)?;
    Ok(Json(item))
}

/// `POST /v1/threads/{id}/queue/{item_id}/steer` — pull one queued prompt
/// out and steer the running turn with it.
async fn steer_thread_queue_item(
    State(state): State<RuntimeApiState>,
    Path((id, item_id)): Path<(String, String)>,
) -> Result<Json<TurnRecord>, ApiError> {
    let turn = state
        .runtime_threads
        .steer_queued(&id, &item_id)
        .await
        .map_err(map_thread_err)?;
    Ok(Json(turn))
}

async fn interrupt_thread_turn(
    State(state): State<RuntimeApiState>,
    Path((id, turn_id)): Path<(String, String)>,
) -> Result<Json<TurnRecord>, ApiError> {
    let turn = state
        .runtime_threads
        .interrupt_turn(&id, &turn_id)
        .await
        .map_err(map_thread_err)?;
    Ok(Json(turn))
}

async fn compact_thread(
    State(state): State<RuntimeApiState>,
    Path(id): Path<String>,
    Json(req): Json<CompactThreadRequest>,
) -> Result<(StatusCode, Json<StartTurnResponse>), ApiError> {
    ensure_thread_materialized(&state, &id).await?;
    let turn = state
        .runtime_threads
        .compact_thread(&id, req)
        .await
        .map_err(map_thread_err)?;
    let thread = state
        .runtime_threads
        .get_thread(&id)
        .await
        .map_err(map_thread_err)?;
    Ok((
        StatusCode::ACCEPTED,
        Json(StartTurnResponse { thread, turn }),
    ))
}

async fn list_tasks(
    State(state): State<RuntimeApiState>,
    Query(query): Query<TasksQuery>,
) -> Result<Json<TasksResponse>, ApiError> {
    let tasks = state.task_manager.list_tasks(query.limit).await;
    let counts = state.task_manager.counts().await;
    Ok(Json(TasksResponse { tasks, counts }))
}

async fn get_task(
    State(state): State<RuntimeApiState>,
    Path(id): Path<String>,
) -> Result<Json<TaskRecord>, ApiError> {
    let task = state
        .task_manager
        .get_task(&id)
        .await
        .map_err(map_task_err)?;
    Ok(Json(task))
}

async fn cancel_task(
    State(state): State<RuntimeApiState>,
    Path(id): Path<String>,
) -> Result<Json<TaskRecord>, ApiError> {
    let task = state
        .task_manager
        .cancel_task(&id)
        .await
        .map_err(map_task_err)?;
    Ok(Json(task))
}

async fn stream_thread_events(
    State(state): State<RuntimeApiState>,
    Path(id): Path<String>,
    Query(query): Query<ThreadEventsQuery>,
) -> Result<Sse<impl futures_util::Stream<Item = Result<SseEvent, Infallible>>>, ApiError> {
    // A saved session with no runtime thread still opens a follow stream:
    // history comes from the detail projection, and the stream carries the
    // live events once a write materializes the thread. Only an id that is
    // neither a thread nor a session is a 404.
    let thread = if state
        .runtime_threads
        .has_thread(&id)
        .map_err(map_thread_err)?
    {
        Some(
            state
                .runtime_threads
                .get_thread(&id)
                .await
                .map_err(map_thread_err)?,
        )
    } else if saved_session_exists(&state, &id).await? {
        None
    } else {
        return Err(ApiError::not_found(format!("Thread not found: {id}")));
    };
    // Resume-idle: a restored queue (a serve restart between enqueue and
    // turn) starts once a client watches the thread — the watcher can answer
    // the turn's approvals. Never blocks the stream open; a no-op whenever
    // the queue is empty or the thread is busy.
    if let Some(thread) = &thread
        && !thread.queue.is_empty()
    {
        let runtime = state.runtime_threads.clone();
        let thread_id = id.clone();
        tokio::spawn(async move {
            if let Err(err) = runtime.resume_queued_on_watch(&thread_id).await {
                tracing::warn!("queue resume on watch of {thread_id} failed: {err:#}");
            }
        });
    }

    // Subscribe before reading the backlog so no event can slip between the
    // snapshot and the subscription; the `seq <= last_seq` check inside the
    // stream deduplicates the overlap.
    let mut live = state.runtime_threads.subscribe_events();
    // The backlog is the thread's whole journal, parsed line by line: on
    // the blocking pool. Subscribed first, so the ordering above still holds.
    let threads = state.runtime_threads.clone();
    let backlog_id = id.clone();
    let backlog =
        tokio::task::spawn_blocking(move || threads.events_since(&backlog_id, query.since_seq))
            .await
            .map_err(|e| ApiError::internal(format!("Failed to load events: {e}")))?
            .map_err(|e| ApiError::internal(e.to_string()))?;
    let mut last_seq = query.since_seq.unwrap_or(0);
    if let Some(last) = backlog.last() {
        last_seq = last.seq;
    }

    let thread_id = id.clone();
    let stream = stream! {
        for event in backlog {
            let event_name = event.event.clone();
            yield Ok(sse_json(&event_name, runtime_event_payload(event)));
        }
        loop {
            let event = match live.recv().await {
                Ok(event) => event,
                // A slow consumer lost `n` ring-buffer slots: tell the
                // client (with the last seq it did get) so it can reconnect
                // with `?since_seq=` and replay the gap — ending the stream
                // here would look exactly like a normal end-of-stream while
                // an approval or turn completion silently went missing.
                Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                    yield Ok(sse_json(
                        "lagged",
                        serde_json::json!({
                            "thread_id": thread_id,
                            "skipped": skipped,
                            "last_seq": last_seq,
                        }),
                    ));
                    continue;
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            };
            if event.thread_id != thread_id {
                continue;
            }
            if event.seq <= last_seq {
                continue;
            }
            last_seq = event.seq;
            let event_name = event.event.clone();
            yield Ok(sse_json(&event_name, runtime_event_payload(event)));
        }
    };

    Ok(Sse::new(stream).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(15))
            .text("keepalive"),
    ))
}

async fn stream_turn(
    State(state): State<RuntimeApiState>,
    Json(req): Json<StreamTurnRequest>,
) -> Result<Sse<impl futures_util::Stream<Item = Result<SseEvent, Infallible>>>, ApiError> {
    if req.prompt.trim().is_empty() {
        return Err(ApiError::bad_request("prompt is required"));
    }

    let model = req
        .model
        .clone()
        .unwrap_or_else(|| state.config.default_model());
    let workspace = req
        .workspace
        .clone()
        .unwrap_or_else(|| state.workspace.clone());
    let mode = req.mode.clone().unwrap_or_else(|| "agent".to_string());
    // The thread manager derives the shell from the mode when the request
    // states none of its own.
    let trust_mode = req.trust_mode.unwrap_or(false);
    let auto_approve = req.auto_approve.unwrap_or(false);
    let prompt = req.prompt;

    let thread = state
        .runtime_threads
        .create_thread(CreateThreadRequest {
            worker_model: None,
            model: Some(model.clone()),
            workspace: Some(workspace.clone()),
            mode: Some(mode.clone()),
            allow_shell: req.allow_shell,
            trust_mode: Some(trust_mode),
            auto_approve: Some(auto_approve),
            archived: true,
            system_prompt: None,
            task_id: None,
        })
        .await
        .map_err(|e| ApiError::internal(format!("Failed to create stream thread: {e}")))?;

    let turn = state
        .runtime_threads
        .start_turn(
            &thread.id,
            StartTurnRequest {
                prompt,
                input_summary: None,
                model: Some(model.clone()),
                mode: Some(mode.clone()),
                allow_shell: req.allow_shell,
                trust_mode: Some(trust_mode),
                auto_approve: Some(auto_approve),
                attachments: Vec::new(),
            },
        )
        .await
        .map_err(|e| ApiError::internal(format!("Failed to start stream turn: {e}")))?;

    // Subscribe before reading the backlog (same race as
    // `stream_thread_events`): a `turn.completed` broadcast between the
    // snapshot and the subscription would otherwise leave this stream
    // waiting on keepalives forever.
    let live = state.runtime_threads.subscribe_events();
    // The backlog is the thread's whole journal: on the blocking pool.
    let threads = state.runtime_threads.clone();
    let backlog_thread = thread.id.clone();
    let backlog = tokio::task::spawn_blocking(move || threads.events_since(&backlog_thread, None))
        .await
        .map_err(|e| ApiError::internal(format!("Failed to load stream backlog: {e}")))?
        .map_err(|e| ApiError::internal(format!("Failed to load stream backlog: {e}")))?;
    let thread_id = thread.id.clone();
    let turn_id = turn.id.clone();
    let last_seq = backlog.last().map(|event| event.seq).unwrap_or(0);

    let stream = stream! {
        yield Ok(sse_json("turn.started", json!({
            "thread_id": thread.id,
            "turn_id": turn.id,
            "model": model,
            "mode": mode,
            "workspace": workspace,
        })));

        for event in backlog {
            if event.thread_id != thread_id || event.turn_id.as_deref() != Some(&turn_id) {
                continue;
            }
            if let Some(mapped) = map_compat_stream_event(&event) {
                yield Ok(mapped);
            }
            if event.event == "turn.completed" {
                yield Ok(sse_json("done", json!({})));
                return;
            }
        }

        let mut live_events = std::pin::pin!(follow_turn_events(live, thread_id, turn_id, last_seq));
        while let Some(event) = futures_util::StreamExt::next(&mut live_events).await {
            yield event;
        }

        yield Ok(sse_json("done", json!({})));
    };

    Ok(Sse::new(stream).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(15))
            .text("keepalive"),
    ))
}

fn runtime_event_payload(event: crate::runtime_threads::RuntimeEventRecord) -> serde_json::Value {
    let event_name = event.event.clone();
    let timestamp = event.timestamp.to_rfc3339();
    let schema_version = RUNTIME_EVENT_ENVELOPE_SCHEMA_VERSION;
    let envelope = RuntimeEventEnvelope {
        schema_version: Some(schema_version),
        seq: event.seq,
        event: event_name.clone(),
        kind: event_name,
        thread_id: event.thread_id,
        turn_id: event.turn_id,
        item_id: event.item_id,
        timestamp: timestamp.clone(),
        created_at: Some(timestamp),
        payload: event.payload,
        extra: Default::default(),
    };
    serde_json::to_value(envelope).expect("serialize runtime event envelope")
}

/// The live half of `/v1/stream`: this turn's events off the process-wide
/// broadcast, until its completion or the channel's close. A receiver that
/// fell more than a channel's worth behind is told — `lagged`, as in
/// `stream_thread_events` — and the turn is still followed: ending the
/// stream there looked exactly like a normal end while the turn ran on and
/// its approval requests and its real `turn.completed` went missing.
fn follow_turn_events(
    mut live: tokio::sync::broadcast::Receiver<crate::runtime_threads::RuntimeEventRecord>,
    thread_id: String,
    turn_id: String,
    mut last_seq: u64,
) -> impl futures_util::Stream<Item = Result<SseEvent, Infallible>> {
    stream! {
        loop {
            let event = match live.recv().await {
                Ok(event) => event,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                    yield Ok(sse_json(
                        "lagged",
                        json!({ "skipped": skipped, "last_seq": last_seq }),
                    ));
                    continue;
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                    yield Ok(sse_json("error", json!({ "message": "event channel closed" })));
                    break;
                }
            };
            if event.thread_id != thread_id || event.turn_id.as_deref() != Some(&turn_id) {
                continue;
            }
            // Deduplicate the subscribe-before-snapshot overlap.
            if event.seq <= last_seq {
                continue;
            }
            last_seq = event.seq;
            if let Some(mapped) = map_compat_stream_event(&event) {
                yield Ok(mapped);
            }
            if event.event == "turn.completed" {
                break;
            }
        }
    }
}

fn map_compat_stream_event(event: &crate::runtime_threads::RuntimeEventRecord) -> Option<SseEvent> {
    let payload = &event.payload;
    match event.event.as_str() {
        "item.delta" => {
            let kind = payload
                .get("kind")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            if kind == "agent_message" {
                let content = payload
                    .get("delta")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();
                Some(sse_json("message.delta", json!({ "content": content })))
            } else if kind == "tool_call" {
                let output = payload
                    .get("delta")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();
                Some(sse_json("tool.progress", json!({ "output": output })))
            } else {
                None
            }
        }
        "item.started" => {
            let tool = payload.get("tool")?;
            let id = tool.get("id").cloned().unwrap_or(Value::Null);
            let name = tool.get("name").cloned().unwrap_or(Value::Null);
            let input = tool.get("input").cloned().unwrap_or(Value::Null);
            Some(sse_json(
                "tool.started",
                json!({
                    "id": id,
                    "name": name,
                    "input": input,
                }),
            ))
        }
        "item.completed" | "item.failed" => {
            let item = payload.get("item")?;
            let kind = item
                .get("kind")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            if kind == "tool_call" || kind == "file_change" || kind == "command_execution" {
                let id = item.get("id").cloned().unwrap_or(Value::Null);
                let success = event.event == "item.completed";
                let output = item.get("detail").cloned().unwrap_or_else(|| {
                    Value::String(
                        item.get("summary")
                            .and_then(|v| v.as_str())
                            .unwrap_or_default()
                            .to_string(),
                    )
                });
                Some(sse_json(
                    "tool.completed",
                    json!({
                        "id": id,
                        "success": success,
                        "output": output,
                    }),
                ))
            } else if kind == "status" {
                let message = item
                    .get("detail")
                    .and_then(|v| v.as_str())
                    .or_else(|| item.get("summary").and_then(|v| v.as_str()))
                    .unwrap_or_default();
                Some(sse_json("status", json!({ "message": message })))
            } else if kind == "error" {
                let message = item
                    .get("detail")
                    .and_then(|v| v.as_str())
                    .or_else(|| item.get("summary").and_then(|v| v.as_str()))
                    .unwrap_or_default();
                Some(sse_json("error", json!({ "message": message })))
            } else {
                None
            }
        }
        "approval.required" => Some(sse_json("approval.required", payload.clone())),
        "approval.decided" => Some(sse_json("approval.decided", payload.clone())),
        "approval.timeout" => Some(sse_json("approval.timeout", payload.clone())),
        "sandbox.denied" => Some(sse_json("sandbox.denied", payload.clone())),
        "turn.completed" => {
            let usage = payload
                .get("turn")
                .and_then(|turn| turn.get("usage"))
                .cloned()
                .unwrap_or(json!(null));
            Some(sse_json("turn.completed", json!({ "usage": usage })))
        }
        _ => None,
    }
}

fn sse_json(event: &str, payload: serde_json::Value) -> SseEvent {
    let data = serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_string());
    SseEvent::default().event(event).data(data)
}

fn truncate_text(text: &str, max_chars: usize) -> String {
    let char_count = text.chars().count();
    if char_count <= max_chars {
        return text.to_string();
    }
    let truncated: String = text.chars().take(max_chars.saturating_sub(3)).collect();
    format!("{truncated}...")
}

/// Connect every configured MCP server for the status endpoints, bounded in
/// time. Each server's connect already carries its own timeout
/// (`McpTimeouts::connect_timeout`, 10s by default); this outer bound keeps
/// a pathological config (many hung servers across sequential batches) from
/// stalling a GET for their aggregate duration. On timeout the pool reports
/// whatever it managed to register.
async fn connect_all_bounded(pool: &McpPool) -> Vec<(String, anyhow::Error)> {
    const MCP_STATUS_CONNECT_BUDGET: Duration = Duration::from_secs(30);
    tokio::time::timeout(MCP_STATUS_CONNECT_BUDGET, pool.connect_all())
        .await
        .unwrap_or_default()
}

fn collect_workspace_status(workspace: &std::path::Path) -> WorkspaceStatusResponse {
    let mut status = WorkspaceStatusResponse {
        workspace: workspace.to_path_buf(),
        git_repo: false,
        branch: None,
        staged: 0,
        unstaged: 0,
        untracked: 0,
        ahead: None,
        behind: None,
    };

    let Some(repo_check) = run_git(workspace, &["rev-parse", "--is-inside-work-tree"]) else {
        return status;
    };
    if repo_check.trim() != "true" {
        return status;
    }

    status.git_repo = true;
    status.branch = run_git(workspace, &["rev-parse", "--abbrev-ref", "HEAD"])
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    if let Some(porcelain) = run_git(workspace, &["status", "--porcelain=v1"]) {
        for line in porcelain.lines() {
            if line.starts_with("??") {
                status.untracked += 1;
                continue;
            }
            let chars: Vec<char> = line.chars().collect();
            if chars.len() >= 2 {
                if chars[0] != ' ' {
                    status.staged += 1;
                }
                if chars[1] != ' ' {
                    status.unstaged += 1;
                }
            }
        }
    }

    if let Some(counts) = run_git(
        workspace,
        &["rev-list", "--left-right", "--count", "@{upstream}...HEAD"],
    ) {
        let mut parts = counts.split_whitespace();
        if let (Some(behind), Some(ahead)) = (parts.next(), parts.next()) {
            status.behind = behind.parse::<u32>().ok();
            status.ahead = ahead.parse::<u32>().ok();
        }
    }

    status
}

fn run_git(workspace: &std::path::Path, args: &[&str]) -> Option<String> {
    let output = codesmith_agent_runtime::dependencies::Git::output(args, workspace).ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout).ok()
}

fn resolve_skills_dir(config: &Config, workspace: &std::path::Path) -> PathBuf {
    // Canonicalize the workspace once so the symlink-containment check below
    // compares like-for-like. If the workspace can't be canonicalized at all
    // (e.g. it doesn't exist on disk yet) fall back to the configured global
    // skills dir rather than risk constructing paths from a non-existent root.
    let canonical_workspace = match fs::canonicalize(workspace) {
        Ok(path) => path,
        Err(_) => return config.skills_dir(),
    };
    for candidate in [
        canonical_workspace.join(".agents").join("skills"),
        canonical_workspace.join("skills"),
    ] {
        // Re-canonicalize the candidate so a `.agents/skills` symlink to e.g.
        // `/etc` cannot promote arbitrary filesystem locations into the
        // skills directory. The candidate must still resolve under the
        // canonicalized workspace root after symlink expansion.
        if let Ok(canon) = fs::canonicalize(&candidate)
            && canon.starts_with(&canonical_workspace)
            && canon.is_dir()
        {
            return canon;
        }
    }
    config.skills_dir()
}

fn skills_search_directories(workspace: &FsPath, skills_dir: &FsPath) -> Vec<PathBuf> {
    let mut directories = codesmith_agent_runtime::skills::skills_directories(workspace);
    if skills_dir.is_dir() && !directories.iter().any(|path| path == skills_dir) {
        directories.push(skills_dir.to_path_buf());
    }
    directories
}

/// Skills discovery walks every skills directory and parses SKILL.md
/// frontmatter — synchronous filesystem work, so it rides the blocking pool
/// (same convention as `workspace_status`; the server may run with as few
/// as 2 workers).
async fn discover_skills_blocking(
    state: &RuntimeApiState,
) -> Result<
    (
        codesmith_agent_runtime::skills::SkillRegistry,
        Vec<PathBuf>,
        PathBuf,
    ),
    ApiError,
> {
    let config = state.config.clone();
    let workspace = state.workspace.clone();
    tokio::task::spawn_blocking(move || {
        let skills_dir = resolve_skills_dir(&config, &workspace);
        let (registry, directories) = discover_skills_for_runtime_api(&workspace, &skills_dir);
        (registry, directories, skills_dir)
    })
    .await
    .map_err(|e| ApiError::internal(format!("skills discovery task failed: {e}")))
}

fn discover_skills_for_runtime_api(
    workspace: &FsPath,
    skills_dir: &FsPath,
) -> (codesmith_agent_runtime::skills::SkillRegistry, Vec<PathBuf>) {
    let directories = skills_search_directories(workspace, skills_dir);
    let registry = codesmith_agent_runtime::skills::discover_from_directories(directories.clone());
    (registry, directories)
}

fn skill_entry_is_bundled(
    skill: &codesmith_agent_runtime::skills::Skill,
    skills_dir: &FsPath,
) -> bool {
    if !codesmith_agent_runtime::skills::is_bundled_skill_name(&skill.name) {
        return false;
    }

    let expected_path = skills_dir.join(&skill.name).join("SKILL.md");
    paths_refer_to_same_file(&skill.path, &expected_path)
}

fn paths_refer_to_same_file(left: &FsPath, right: &FsPath) -> bool {
    match (fs::canonicalize(left), fs::canonicalize(right)) {
        (Ok(left), Ok(right)) => left == right,
        _ => left == right,
    }
}

fn format_skill_search_paths(directories: &[PathBuf]) -> String {
    if directories.is_empty() {
        return "<none>".to_string();
    }
    directories
        .iter()
        .map(|path| path.display().to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

fn load_mcp_config_or_default(path: &std::path::Path) -> Result<McpConfig, ApiError> {
    codesmith_agent_runtime::mcp::load_config(path)
        .map_err(|e| ApiError::internal(format!("Failed to load MCP config: {e:#}")))
}

#[derive(Debug, Deserialize)]
struct UsageQuery {
    /// ISO-8601 lower bound (inclusive). When omitted, no lower bound.
    since: Option<String>,
    /// ISO-8601 upper bound (inclusive). When omitted, no upper bound.
    until: Option<String>,
    /// Bucket key. One of `day` (default), `model`, `provider`, `thread`.
    group_by: Option<String>,
}

fn parse_iso8601(raw: &str, field: &str) -> Result<chrono::DateTime<Utc>, ApiError> {
    chrono::DateTime::parse_from_rfc3339(raw)
        .map(|dt| dt.with_timezone(&Utc))
        .map_err(|e| ApiError::bad_request(format!("Invalid {field} (expected RFC 3339): {e}")))
}

async fn get_usage(
    State(state): State<RuntimeApiState>,
    Query(query): Query<UsageQuery>,
) -> Result<Json<Value>, ApiError> {
    let since = match query.since.as_deref() {
        Some(raw) => Some(parse_iso8601(raw, "since")?),
        None => None,
    };
    let until = match query.until.as_deref() {
        Some(raw) => Some(parse_iso8601(raw, "until")?),
        None => None,
    };
    if let (Some(s), Some(u)) = (since, until)
        && s > u
    {
        return Err(ApiError::bad_request("since must be <= until".to_string()));
    }
    let group_by = match query.group_by.as_deref().unwrap_or("day") {
        "day" => UsageGroupBy::Day,
        "model" => UsageGroupBy::Model,
        "provider" => UsageGroupBy::Provider,
        "thread" => UsageGroupBy::Thread,
        other => {
            return Err(ApiError::bad_request(format!(
                "Unsupported group_by '{other}': expected one of day, model, provider, thread"
            )));
        }
    };

    let aggregation = state
        .runtime_threads
        .aggregate_usage(since, until, group_by)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(Json(json!(aggregation)))
}

const MOBILE_HTML: &str = include_str!("runtime_mobile.html");

/// Built-in dev origins always allowed by the runtime API (whalescale#255).
const DEFAULT_CORS_ORIGINS: &[&str] = &[
    "http://localhost:3000",
    "http://127.0.0.1:3000",
    "http://localhost:1420",
    "http://127.0.0.1:1420",
    "tauri://localhost",
];

fn cors_layer(extra_origins: &[String]) -> CorsLayer {
    let mut origins: Vec<HeaderValue> = DEFAULT_CORS_ORIGINS
        .iter()
        .filter_map(|o| HeaderValue::from_str(o).ok())
        .collect();
    for raw in extra_origins {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        match HeaderValue::from_str(trimmed) {
            Ok(value) if !origins.contains(&value) => origins.push(value),
            Ok(_) => {}
            Err(err) => tracing::warn!(
                "Ignoring invalid CORS origin '{trimmed}': {err}; expected scheme://host[:port]"
            ),
        }
    }
    CorsLayer::new()
        .allow_origin(origins)
        .allow_methods([
            Method::GET,
            Method::POST,
            Method::PATCH,
            Method::DELETE,
            Method::OPTIONS,
        ])
        .allow_headers(Any)
}

fn map_task_err(err: anyhow::Error) -> ApiError {
    let message = err.to_string();
    if message.contains("not found") {
        ApiError::not_found(message)
    } else {
        ApiError::bad_request(message)
    }
}

/// Run one `AutomationManager` call on the blocking pool: the manager is
/// `std::fs` and fsync all the way down, and the lock is taken there, so
/// neither a runtime worker nor the scheduler tick waits on a disk write.
async fn automation_call<T, F>(
    automations: &SharedAutomationManager,
    call: F,
) -> Result<T, anyhow::Error>
where
    F: FnOnce(&AutomationManager) -> anyhow::Result<T> + Send + 'static,
    T: Send + 'static,
{
    let automations = Arc::clone(automations);
    tokio::task::spawn_blocking(move || call(&automations.blocking_lock()))
        .await
        .map_err(|e| anyhow::anyhow!("automation task failed: {e}"))?
}

fn map_automation_err(err: anyhow::Error) -> ApiError {
    let message = err.to_string();
    if message.contains("Failed to read automation")
        || message.contains("No such file or directory")
    {
        ApiError::not_found(message)
    } else {
        ApiError::bad_request(message)
    }
}

fn map_thread_err(err: anyhow::Error) -> ApiError {
    let message = err.to_string();
    if message.contains("not found") {
        ApiError::not_found(message)
    } else if message.contains("already has an active turn")
        || message.contains("No active turn")
        || message.contains("is not active")
    {
        ApiError {
            status: StatusCode::CONFLICT,
            message,
        }
    } else {
        ApiError::bad_request(message)
    }
}

#[derive(Debug, Clone)]
struct ApiError {
    status: StatusCode,
    message: String,
}

impl ApiError {
    fn bad_request(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            message: message.into(),
        }
    }

    fn not_found(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::NOT_FOUND,
            message: message.into(),
        }
    }

    fn unavailable(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::SERVICE_UNAVAILABLE,
            message: message.into(),
        }
    }

    fn internal(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: message.into(),
        }
    }
}

/// `axum::Json` whose *rejections* are the API's error shape. The plain
/// text axum emits by default for a malformed body broke `| jq .` on every
/// bad request (IT round 1, BUG-SERVE-01); the response side is unchanged.
struct Json<T>(T);

impl<S, T> FromRequest<S> for Json<T>
where
    S: Send + Sync,
    T: serde::de::DeserializeOwned + Send + Sync + 'static,
{
    type Rejection = ApiError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        match axum::Json::<T>::from_request(req, state).await {
            Ok(axum::Json(value)) => Ok(Self(value)),
            // Each rejection keeps its own status (400 malformed JSON, 413
            // over the body ceiling, 415 wrong content type); only the body
            // changes shape.
            Err(rejection) => Err(ApiError {
                status: rejection.status(),
                message: rejection.body_text(),
            }),
        }
    }
}

impl<T> From<T> for Json<T> {
    fn from(value: T) -> Self {
        Self(value)
    }
}

// The same surface axum's own `Json` has, so handlers and tests that read
// through one see no difference.
impl<T> std::fmt::Debug for Json<T>
where
    T: std::fmt::Debug,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Json").field(&self.0).finish()
    }
}

impl<T> std::ops::Deref for Json<T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<T> std::ops::DerefMut for Json<T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl<T> IntoResponse for Json<T>
where
    T: serde::Serialize,
{
    fn into_response(self) -> Response {
        axum::Json(self.0).into_response()
    }
}

/// `/` is where a browser lands first; with mobile on it is the control
/// page (a 404 there read as "the page is missing" — IT round 1,
/// SERVE-07), and 404 otherwise, as before. The redirect is temporary: it
/// depends on `--mobile`, and a permanent one stays cached in the browser
/// after mobile is turned off, pointing at the 404.
async fn root(State(state): State<RuntimeApiState>) -> Response {
    if state.mobile_enabled {
        Redirect::temporary("/mobile").into_response()
    } else {
        ApiError::not_found("no such route").into_response()
    }
}

/// Every unrouted path answers in the API's error shape — the default 404
/// came with an empty body, so a client piping through `jq` saw nothing (IT
/// round 1, BUG-SERVE-01).
async fn api_not_found() -> ApiError {
    ApiError::not_found("no such route")
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (
            self.status,
            Json(json!({
                "error": {
                    "message": self.message,
                    "status": self.status.as_u16(),
                }
            })),
        )
            .into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DEFAULT_TEXT_MODEL;
    use crate::core::events::{Event as EngineEvent, TurnOutcomeStatus};
    use crate::models::Usage;
    use crate::runtime_threads::RuntimeEventRecord;
    use crate::runtime_threads::tests::ScratchHome;
    use anyhow::{Context, bail};
    use codesmith_agent_runtime::ops::Op;
    use futures_util::StreamExt;
    use std::fs;
    use std::sync::Arc;
    use tokio::sync::{Mutex, mpsc};
    use tokio::time::sleep;
    use uuid::Uuid;

    struct MockExecutor;

    #[async_trait::async_trait]
    impl crate::task_manager::TaskExecutor for MockExecutor {
        async fn execute(
            &self,
            _task: crate::task_manager::ExecutionTask,
            events: mpsc::UnboundedSender<crate::task_manager::TaskExecutionEvent>,
            cancel: tokio_util::sync::CancellationToken,
        ) -> crate::task_manager::TaskExecutionResult {
            let _ = events.send(crate::task_manager::TaskExecutionEvent::Status {
                message: "started".to_string(),
            });
            sleep(Duration::from_millis(100)).await;
            if cancel.is_cancelled() {
                return crate::task_manager::TaskExecutionResult {
                    status: crate::task_manager::TaskStatus::Canceled,
                    result_text: None,
                    error: None,
                };
            }
            crate::task_manager::TaskExecutionResult {
                status: crate::task_manager::TaskStatus::Completed,
                result_text: Some("ok".to_string()),
                error: None,
            }
        }
    }

    fn saved_session_with_blocks(blocks: Vec<crate::models::ContentBlock>) -> SavedSession {
        SavedSession {
            last_tool_catalog: None,
            last_base_url: None,
            fact_ledger: None,
            schema_version: 1,
            metadata: SessionMetadata {
                id: "session-1".to_string(),
                title: "test session".to_string(),
                created_at: Utc::now(),
                updated_at: Utc::now(),
                message_count: 1,
                total_tokens: 0,
                model: "test-model".to_string(),
                reported_model: None,
                workspace: PathBuf::from("."),
                mode: None,
                archived: false,
                cost: Default::default(),
                parent_session_id: None,
                forked_from_message_count: None,
                cumulative_turn_secs: 0,
                turn_usages: Vec::new(),
            },
            messages: vec![crate::models::Message {
                role: "assistant".to_string(),
                content: blocks,
            }],
            system_prompt: None,
            context_references: Vec::new(),
            artifacts: Vec::new(),
            failed_attempts: Vec::new(),
            approvals: Vec::new(),
            journal_bytes: None,
        }
    }

    #[test]
    fn session_detail_tool_use_preserves_caller_metadata() {
        let detail = session_to_detail(saved_session_with_blocks(vec![
            crate::models::ContentBlock::ToolUse {
                id: "tool-1".to_string(),
                name: "task_shell_start".to_string(),
                input: json!({ "cmd": "cargo test" }),
                caller: Some(crate::models::ToolCaller {
                    caller_type: "subagent".to_string(),
                    tool_id: Some("parent-tool".to_string()),
                }),
            },
        ]));

        let block = &detail.messages[0]["content"][0];
        assert_eq!(block["type"].as_str(), Some("tool_use"));
        assert_eq!(block["caller"]["type"].as_str(), Some("subagent"));
        assert_eq!(block["caller"]["tool_id"].as_str(), Some("parent-tool"));
    }

    #[test]
    fn session_detail_tool_result_keeps_fallback_content_with_blocks() {
        let detail = session_to_detail(saved_session_with_blocks(vec![
            crate::models::ContentBlock::ToolResult {
                tool_use_id: "tool-1".to_string(),
                content: "fallback text".to_string(),
                is_error: Some(false),
                content_blocks: Some(vec![json!({
                    "type": "text",
                    "text": "structured text"
                })]),
            },
        ]));

        let block = &detail.messages[0]["content"][0];
        assert_eq!(block["type"].as_str(), Some("tool_result"));
        assert_eq!(block["content"].as_str(), Some("fallback text"));
        assert_eq!(
            block["content_blocks"][0]["text"].as_str(),
            Some("structured text")
        );
        assert_eq!(block["is_error"].as_bool(), Some(false));
    }

    #[test]
    fn runtime_auth_generates_token_by_default() {
        let auth = resolve_runtime_auth(None, None, false);
        assert!(auth.generated);
        let token = auth.token.expect("generated token");
        assert!(token.starts_with("dst_"));
        assert!(token.len() > 32);
    }

    #[test]
    fn runtime_auth_requires_explicit_insecure_for_no_token() {
        let auth = resolve_runtime_auth(None, None, true);
        assert_eq!(
            auth,
            ResolvedRuntimeAuth {
                token: None,
                generated: false,
            }
        );
    }

    #[test]
    fn runtime_auth_prefers_cli_token_over_env_token() {
        let auth = resolve_runtime_auth(
            Some(" cli-token ".to_string()),
            Some("env-token".to_string()),
            false,
        );
        assert_eq!(
            auth,
            ResolvedRuntimeAuth {
                token: Some("cli-token".to_string()),
                generated: false,
            }
        );
    }

    #[test]
    fn runtime_auth_ignores_blank_configured_tokens() {
        let auth = resolve_runtime_auth(Some(" ".to_string()), Some("\t".to_string()), false);
        assert!(auth.generated);
        assert!(auth.token.is_some());
    }

    #[test]
    fn url_query_component_percent_encodes_token() {
        assert_eq!(
            url_query_component("abc ABC+/?:=&%"),
            "abc%20ABC%2B%2F%3F%3A%3D%26%25"
        );
    }

    #[test]
    fn token_from_query_decodes_percent_encoded_token() {
        assert_eq!(
            token_from_query(Some("since_seq=0&token=abc%20ABC%2B%2F%3F%3A%3D%26%25")),
            Some("abc ABC+/?:=&%".to_string())
        );
        assert_eq!(token_from_query(Some("token=bad%ZZ")), None);
    }

    #[test]
    fn constant_time_eq_compares_without_early_exit() {
        assert!(constant_time_eq(b"", b""));
        assert!(constant_time_eq(b"same-token", b"same-token"));
        assert!(!constant_time_eq(b"same-token", b"same-tokem"));
        assert!(!constant_time_eq(b"same-token", b"same-token-extra"));
        assert!(!constant_time_eq(b"", b"a"));
    }

    /// A client that goes straight to the loopback server. `Client::new()`
    /// honours the system and environment proxies, and a local proxy that
    /// does not exempt 127.0.0.1 answers every route test with its own error
    /// instead of the route's.
    fn loopback_client() -> reqwest::Client {
        reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("a proxy-free client")
    }

    /// The thread manager config every harness here uses. The data dir is
    /// pinned: `from_task_data_dir` follows the `CODESMITH_RUNTIME_DIR`
    /// override, and with that exported one "temp" store is a real one.
    fn isolated_manager_config(root: &std::path::Path) -> RuntimeThreadManagerConfig {
        let mut config = RuntimeThreadManagerConfig::from_task_data_dir(root.join("runtime"));
        config.data_dir = root.join("runtime");
        config
    }

    async fn spawn_test_server_with_root(
        root: PathBuf,
        sessions_dir: PathBuf,
    ) -> Result<(
        SocketAddr,
        SharedRuntimeThreadManager,
        tokio::task::JoinHandle<()>,
    )> {
        spawn_test_server_with_root_and_token(root, sessions_dir, None).await
    }

    async fn spawn_test_server_with_root_and_token(
        root: PathBuf,
        sessions_dir: PathBuf,
        runtime_token: Option<String>,
    ) -> Result<(
        SocketAddr,
        SharedRuntimeThreadManager,
        tokio::task::JoinHandle<()>,
    )> {
        spawn_test_server_with_root_token_and_mobile(root, sessions_dir, runtime_token, false).await
    }

    async fn spawn_test_server_with_root_token_and_mobile(
        root: PathBuf,
        sessions_dir: PathBuf,
        runtime_token: Option<String>,
        mobile_enabled: bool,
    ) -> Result<(
        SocketAddr,
        SharedRuntimeThreadManager,
        tokio::task::JoinHandle<()>,
    )> {
        spawn_test_server_with_config(root, sessions_dir, runtime_token, mobile_enabled, None).await
    }

    /// The full harness with an injected base `Config` (`None` = default);
    /// the capacity override is applied to injected configs too.
    async fn spawn_test_server_with_config(
        root: PathBuf,
        sessions_dir: PathBuf,
        runtime_token: Option<String>,
        mobile_enabled: bool,
        base_config: Option<Config>,
    ) -> Result<(
        SocketAddr,
        SharedRuntimeThreadManager,
        tokio::task::JoinHandle<()>,
    )> {
        spawn_test_server_full(
            root,
            sessions_dir,
            runtime_token,
            mobile_enabled,
            base_config,
            None,
        )
        .await
    }

    /// Every knob: the base `Config` and the state store (`None` = no
    /// `~/.codesmith/state.db`, as a process that could not open it).
    async fn spawn_test_server_full(
        root: PathBuf,
        sessions_dir: PathBuf,
        runtime_token: Option<String>,
        mobile_enabled: bool,
        base_config: Option<Config>,
        state_store: Option<std::sync::Arc<codesmith_state::StateStore>>,
    ) -> Result<(
        SocketAddr,
        SharedRuntimeThreadManager,
        tokio::task::JoinHandle<()>,
    )> {
        fs::create_dir_all(&sessions_dir)?;
        let manager = TaskManager::start_with_executor(
            TaskManagerConfig {
                data_dir: root.join("tasks"),
                worker_count: 1,
                default_workspace: PathBuf::from("."),
                default_model: DEFAULT_TEXT_MODEL.to_string(),
                default_mode: "agent".to_string(),
                trust_mode: false,
                max_subagents: 2,
            },
            Arc::new(MockExecutor),
        )
        .await
        .unwrap();
        let mut config = base_config.unwrap_or_default();
        config.capacity = Some(crate::config::CapacityConfig {
            enabled: Some(false),
            low_risk_max: None,
            medium_risk_max: None,
            severe_min_slack: None,
            severe_violation_ratio: None,
            refresh_cooldown_turns: None,
            replan_cooldown_turns: None,
            max_replay_per_turn: None,
            min_turns_before_guardrail: None,
            profile_window: None,
            deepseek_v3_2_chat_prior: None,
            deepseek_v3_2_reasoner_prior: None,
            deepseek_v4_pro_prior: None,
            deepseek_v4_flash_prior: None,
            fallback_default_prior: None,
        });
        let sessions = std::sync::Arc::new(codesmith_session::store::FileSessionStore::new(
            sessions_dir.clone(),
        )?);
        let runtime_threads: SharedRuntimeThreadManager = Arc::new(
            RuntimeThreadManager::open(
                config.clone(),
                PathBuf::from("."),
                isolated_manager_config(&root),
            )?
            .with_session_store(sessions.clone()),
        );
        runtime_threads.attach_task_manager(manager.clone());
        let automations = Arc::new(Mutex::new(AutomationManager::open(
            root.join("automations"),
        )?));
        runtime_threads.attach_automation_manager(automations.clone());

        let auth_required = runtime_token.is_some();
        let state = RuntimeApiState {
            config,
            // No workspace index in the default fixture: the index-backed
            // paths fall back exactly as they did before the field existed.
            state_store,
            workspace: PathBuf::from("."),
            task_manager: manager,
            runtime_threads: runtime_threads.clone(),
            cors_origins: Vec::new(),
            sessions,
            mcp_config_path: root.join("mcp.json"),
            automations,
            runtime_token,
            skill_state: Arc::new(Mutex::new(
                SkillStateStore::load_from(root.join("skills_state.toml")).unwrap_or_default(),
            )),
            auth_required,
            bind_host: "127.0.0.1".to_string(),
            bind_port: 0,
            mobile_enabled,
        };
        let app = build_router(state);
        // A denied bind fails the test. It used to answer `Ok(None)`, and every
        // caller turned that into a pass: under a sandbox that forbids sockets
        // the whole route suite reported green without running an assertion.
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .context("the runtime-API route tests need to bind 127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Ok((addr, runtime_threads, handle))
    }

    async fn spawn_test_server() -> Result<(
        SocketAddr,
        SharedRuntimeThreadManager,
        tokio::task::JoinHandle<()>,
    )> {
        let root = std::env::temp_dir().join(format!("deepseek-runtime-api-{}", Uuid::new_v4()));
        let sessions_dir = root.join("sessions");
        spawn_test_server_with_root(root, sessions_dir).await
    }

    /// The workspace model preferences: `PUT` stores one row under the
    /// canonical path (ids trimmed, neither set = removal, answered `null`),
    /// `GET` lists what is stored, a thread created in that workspace without
    /// a model is born on it while another workspace keeps the default, and a
    /// process without a state store answers 503 instead of pretending.
    #[tokio::test]
    async fn workspace_models_round_trip_and_seed_thread_creation() -> Result<()> {
        let root =
            std::env::temp_dir().join(format!("deepseek-runtime-api-ws-models-{}", Uuid::new_v4()));
        let workspace = root.join("ws");
        fs::create_dir_all(&workspace)?;
        let canonical = fs::canonicalize(&workspace)?;
        let store = std::sync::Arc::new(codesmith_state::StateStore::open(Some(
            root.join("state.db"),
        ))?);
        let (addr, _threads, _handle) = spawn_test_server_full(
            root.clone(),
            root.join("sessions"),
            None,
            false,
            None,
            Some(store),
        )
        .await?;
        let client = loopback_client();

        let put: Value = client
            .put(format!("http://{addr}/v1/workspace/models"))
            .json(
                &json!({ "workspace": workspace, "main_model": " alpha ", "worker_model": "beta" }),
            )
            .send()
            .await?
            .json()
            .await?;
        assert_eq!(
            put["workspace"],
            canonical.to_string_lossy().as_ref(),
            "{put}"
        );
        assert_eq!(put["main_model"], "alpha", "{put}");
        assert_eq!(put["worker_model"], "beta", "{put}");

        let list: Value = client
            .get(format!("http://{addr}/v1/workspace/models"))
            .send()
            .await?
            .json()
            .await?;
        assert_eq!(list.as_array().map(Vec::len), Some(1), "{list}");

        // A thread the workspace creates without naming a model is born on
        // the preference; another workspace keeps the config default.
        let born: Value = client
            .post(format!("http://{addr}/v1/threads"))
            .json(&json!({ "workspace": workspace }))
            .send()
            .await?
            .json()
            .await?;
        assert_eq!(born["model"], "alpha", "{born}");
        assert_eq!(born["worker_model"], "beta", "{born}");
        let other: Value = client
            .post(format!("http://{addr}/v1/threads"))
            .json(&json!({ "workspace": root.join("elsewhere") }))
            .send()
            .await?
            .json()
            .await?;
        assert_ne!(other["model"], "alpha", "{other}");
        assert!(other.get("worker_model").is_none(), "{other}");

        // Clearing both removes the row.
        let cleared: Value = client
            .put(format!("http://{addr}/v1/workspace/models"))
            .json(&json!({ "workspace": workspace, "main_model": null, "worker_model": "" }))
            .send()
            .await?
            .json()
            .await?;
        assert!(cleared.is_null(), "{cleared}");
        let list: Value = client
            .get(format!("http://{addr}/v1/workspace/models"))
            .send()
            .await?
            .json()
            .await?;
        assert_eq!(list, json!([]), "{list}");

        // Without a state store the endpoints say so rather than answer an
        // empty catalog.
        let (bare, _threads, _handle) = spawn_test_server().await?;
        let resp = client
            .get(format!("http://{bare}/v1/workspace/models"))
            .send()
            .await?;
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    async fn read_first_sse_frame(resp: reqwest::Response) -> Result<String> {
        let mut stream = resp.bytes_stream();
        let mut buf = Vec::new();
        loop {
            let next = tokio::time::timeout(Duration::from_secs(2), stream.next())
                .await
                .context("timed out waiting for SSE frame")?
                .context("SSE stream ended unexpectedly")??;
            buf.extend_from_slice(&next);

            let text = String::from_utf8_lossy(&buf);
            if let Some(idx) = text.find("\n\n").or_else(|| text.find("\r\n\r\n")) {
                return Ok(text[..idx].to_string());
            }

            if buf.len() > 64 * 1024 {
                bail!("SSE frame exceeded 64KB without delimiter");
            }
        }
    }

    fn parse_sse_frame(frame: &str) -> Result<(String, serde_json::Value)> {
        let mut event_name: Option<String> = None;
        let mut data_lines = Vec::new();
        for line in frame.lines() {
            if let Some(rest) = line.strip_prefix("event:") {
                event_name = Some(rest.trim().to_string());
            } else if let Some(rest) = line.strip_prefix("data:") {
                data_lines.push(rest.trim_start().to_string());
            }
        }
        let event_name = event_name.context("missing SSE event field")?;
        let payload = if data_lines.is_empty() {
            json!({})
        } else {
            serde_json::from_str(&data_lines.join("\n"))
                .with_context(|| format!("invalid SSE data payload: {}", data_lines.join("\n")))?
        };
        Ok((event_name, payload))
    }

    async fn wait_for_terminal_turn_status(
        client: &reqwest::Client,
        addr: SocketAddr,
        thread_id: &str,
        turn_id: &str,
        timeout: Duration,
    ) -> Result<String> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let detail: serde_json::Value = client
                .get(format!("http://{addr}/v1/threads/{thread_id}"))
                .send()
                .await
                .unwrap()
                .error_for_status()?
                .json()
                .await
                .unwrap();
            let status = detail["turns"]
                .as_array()
                .and_then(|turns| turns.iter().find(|turn| turn["id"] == turn_id))
                .and_then(|turn| turn.get("status"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            if matches!(
                status.as_str(),
                "completed" | "failed" | "interrupted" | "canceled"
            ) {
                return Ok(status);
            }
            if tokio::time::Instant::now() >= deadline {
                bail!("timed out waiting for terminal turn status for {turn_id}");
            }
            sleep(Duration::from_millis(25)).await;
        }
    }

    #[tokio::test]
    async fn health_and_tasks_endpoints_work() -> Result<()> {
        let (addr, _runtime_threads, handle) = spawn_test_server().await?;
        let client = loopback_client();

        let health: serde_json::Value = client
            .get(format!("http://{addr}/health"))
            .send()
            .await
            .unwrap()
            .error_for_status()?
            .json()
            .await
            .unwrap();
        assert_eq!(health["status"], "ok");

        let created: serde_json::Value = client
            .post(format!("http://{addr}/v1/tasks"))
            .json(&json!({ "prompt": "hello task" }))
            .send()
            .await
            .unwrap()
            .error_for_status()?
            .json()
            .await
            .unwrap();
        let id = created["id"].as_str().expect("task id").to_string();

        let listed: serde_json::Value = client
            .get(format!("http://{addr}/v1/tasks"))
            .send()
            .await
            .unwrap()
            .error_for_status()?
            .json()
            .await
            .unwrap();
        assert!(
            listed["tasks"]
                .as_array()
                .is_some_and(|tasks| !tasks.is_empty())
        );

        let detail: serde_json::Value = client
            .get(format!("http://{addr}/v1/tasks/{id}"))
            .send()
            .await
            .unwrap()
            .error_for_status()?
            .json()
            .await
            .unwrap();
        assert_eq!(detail["id"], id);

        let _cancelled: serde_json::Value = client
            .post(format!("http://{addr}/v1/tasks/{id}/cancel"))
            .send()
            .await
            .unwrap()
            .error_for_status()?
            .json()
            .await
            .unwrap();

        handle.abort();
        Ok(())
    }

    #[tokio::test]
    async fn thread_goal_route_creates_pauses_and_clears_a_goal() -> Result<()> {
        let (addr, _runtime_threads, handle) = spawn_test_server().await?;
        let client = loopback_client();
        let created: serde_json::Value = client
            .post(format!("http://{addr}/v1/threads"))
            .json(&json!({}))
            .send()
            .await
            .unwrap()
            .error_for_status()?
            .json()
            .await
            .unwrap();
        let id = created["id"].as_str().expect("thread id").to_string();
        let goal_url = format!("http://{addr}/v1/threads/{id}/goal");

        // Peeking must not load an engine: an unfollowed thread answers
        // `loaded:false` and lets the client fall back to its journal.
        let peek: serde_json::Value = client
            .get(&goal_url)
            .send()
            .await
            .unwrap()
            .error_for_status()?
            .json()
            .await
            .unwrap();
        assert_eq!(peek["loaded"], false);
        assert!(peek["goal"].is_null());

        // An explicit edit loads the engine (journal seed first) and creates
        // the goal through the same shared state the round driver reads.
        let edited: serde_json::Value = client
            .post(&goal_url)
            .json(&json!({ "action": "edit", "objective": "ship it", "token_budget": 300 }))
            .send()
            .await
            .unwrap()
            .error_for_status()?
            .json()
            .await
            .unwrap();
        assert_eq!(edited["goal"]["objective"], "ship it");
        assert_eq!(edited["goal"]["status"], "active");
        assert_eq!(edited["goal"]["token_budget"], 300);
        assert_eq!(edited["goal"]["max_goal_rounds"], 25);

        let peek: serde_json::Value = client
            .get(&goal_url)
            .send()
            .await
            .unwrap()
            .error_for_status()?
            .json()
            .await
            .unwrap();
        assert_eq!(peek["loaded"], true);
        assert_eq!(peek["goal"]["objective"], "ship it");

        let paused: serde_json::Value = client
            .post(&goal_url)
            .json(&json!({ "action": "pause" }))
            .send()
            .await
            .unwrap()
            .error_for_status()?
            .json()
            .await
            .unwrap();
        assert_eq!(paused["goal"]["status"], "paused");

        let resumed: serde_json::Value = client
            .post(&goal_url)
            .json(&json!({ "action": "resume" }))
            .send()
            .await
            .unwrap()
            .error_for_status()?
            .json()
            .await
            .unwrap();
        assert_eq!(resumed["goal"]["status"], "active");

        let cleared: serde_json::Value = client
            .post(&goal_url)
            .json(&json!({ "action": "clear" }))
            .send()
            .await
            .unwrap()
            .error_for_status()?
            .json()
            .await
            .unwrap();
        assert!(cleared["goal"].is_null());

        handle.abort();
        Ok(())
    }

    #[tokio::test]
    async fn runtime_token_guard_protects_v1_routes() -> Result<()> {
        let root = std::env::temp_dir().join(format!("deepseek-runtime-api-{}", Uuid::new_v4()));
        let sessions_dir = root.join("sessions");
        let token = "local-test-token".to_string();
        let (addr, _runtime_threads, handle) =
            spawn_test_server_with_root_and_token(root, sessions_dir, Some(token.clone())).await?;
        let client = loopback_client();

        let health = client
            .get(format!("http://{addr}/health"))
            .send()
            .await
            .unwrap()
            .error_for_status()?;
        assert_eq!(health.status(), StatusCode::OK);

        let unauthorized = client
            .get(format!("http://{addr}/v1/threads/summary"))
            .send()
            .await
            .unwrap();
        assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);

        let bearer = client
            .get(format!("http://{addr}/v1/threads/summary"))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap()
            .error_for_status()?;
        assert_eq!(bearer.status(), StatusCode::OK);

        // Query-string tokens must be rejected on /v1/* routes: they leak
        // into server/proxy access logs and are re-sent by reconnecting
        // stream clients.
        let query_token = client
            .get(format!("http://{addr}/v1/threads/summary?token={token}"))
            .send()
            .await
            .unwrap();
        assert_eq!(query_token.status(), StatusCode::UNAUTHORIZED);

        handle.abort();
        Ok(())
    }

    #[tokio::test]
    async fn workspace_and_automation_endpoints_work() -> Result<()> {
        let (addr, _runtime_threads, handle) = spawn_test_server().await?;
        let client = loopback_client();

        let workspace: serde_json::Value = client
            .get(format!("http://{addr}/v1/workspace/status"))
            .send()
            .await
            .unwrap()
            .error_for_status()?
            .json()
            .await
            .unwrap();
        assert!(workspace.get("workspace").is_some());

        let created: serde_json::Value = client
            .post(format!("http://{addr}/v1/automations"))
            .json(&json!({
                "name": "Smoke automation",
                "prompt": "automation smoke test",
                "rrule": "FREQ=HOURLY;INTERVAL=2",
                "status": "active"
            }))
            .send()
            .await
            .unwrap()
            .error_for_status()?
            .json()
            .await
            .unwrap();
        let automation_id = created["id"]
            .as_str()
            .context("missing automation id")?
            .to_string();

        let listed: serde_json::Value = client
            .get(format!("http://{addr}/v1/automations"))
            .send()
            .await
            .unwrap()
            .error_for_status()?
            .json()
            .await
            .unwrap();
        assert!(
            listed
                .as_array()
                .is_some_and(|items| items.iter().any(|item| item["id"] == automation_id))
        );

        let run_now: serde_json::Value = client
            .post(format!("http://{addr}/v1/automations/{automation_id}/run"))
            .send()
            .await
            .unwrap()
            .error_for_status()?
            .json()
            .await
            .unwrap();
        assert_eq!(run_now["automation_id"], automation_id);

        let paused: serde_json::Value = client
            .post(format!(
                "http://{addr}/v1/automations/{automation_id}/pause"
            ))
            .send()
            .await
            .unwrap()
            .error_for_status()?
            .json()
            .await
            .unwrap();
        assert_eq!(paused["status"], "paused");

        let resumed: serde_json::Value = client
            .post(format!(
                "http://{addr}/v1/automations/{automation_id}/resume"
            ))
            .send()
            .await
            .unwrap()
            .error_for_status()?
            .json()
            .await
            .unwrap();
        assert_eq!(resumed["status"], "active");

        let updated: serde_json::Value = client
            .patch(format!("http://{addr}/v1/automations/{automation_id}"))
            .json(&json!({
                "name": "Smoke automation edited",
                "rrule": "FREQ=WEEKLY;BYDAY=MO,WE;BYHOUR=10;BYMINUTE=15"
            }))
            .send()
            .await
            .unwrap()
            .error_for_status()?
            .json()
            .await
            .unwrap();
        assert_eq!(updated["name"], "Smoke automation edited");

        let runs: serde_json::Value = client
            .get(format!(
                "http://{addr}/v1/automations/{automation_id}/runs?limit=5"
            ))
            .send()
            .await
            .unwrap()
            .error_for_status()?
            .json()
            .await
            .unwrap();
        assert!(
            runs.as_array().is_some_and(|items| !items.is_empty()),
            "expected at least one run entry"
        );

        let _deleted: serde_json::Value = client
            .delete(format!("http://{addr}/v1/automations/{automation_id}"))
            .send()
            .await
            .unwrap()
            .error_for_status()?
            .json()
            .await
            .unwrap();

        let missing_status = client
            .get(format!("http://{addr}/v1/automations/{automation_id}"))
            .send()
            .await
            .unwrap()
            .status();
        assert_eq!(missing_status, StatusCode::NOT_FOUND);

        handle.abort();
        Ok(())
    }

    #[tokio::test]
    async fn stream_requires_prompt() -> Result<()> {
        let (addr, _runtime_threads, handle) = spawn_test_server().await?;
        let client = loopback_client();

        let resp = client
            .post(format!("http://{addr}/v1/stream"))
            .json(&json!({ "prompt": "" }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        handle.abort();
        Ok(())
    }

    #[tokio::test]
    async fn thread_endpoints_expose_lifecycle_contract() -> Result<()> {
        let (addr, runtime_threads, handle) = spawn_test_server().await?;
        let client = loopback_client();

        let created: serde_json::Value = client
            .post(format!("http://{addr}/v1/threads"))
            .json(&json!({}))
            .send()
            .await
            .unwrap()
            .error_for_status()?
            .json()
            .await
            .unwrap();
        let thread_id = created["id"]
            .as_str()
            .context("missing thread id")?
            .to_string();

        let archived: serde_json::Value = client
            .patch(format!("http://{addr}/v1/threads/{thread_id}"))
            .json(&json!({ "archived": true }))
            .send()
            .await
            .unwrap()
            .error_for_status()?
            .json()
            .await
            .unwrap();
        assert_eq!(archived["id"], thread_id);
        assert_eq!(archived["archived"], true);

        let listed: serde_json::Value = client
            .get(format!("http://{addr}/v1/threads"))
            .send()
            .await
            .unwrap()
            .error_for_status()?
            .json()
            .await
            .unwrap();
        assert!(
            listed
                .as_array()
                .is_some_and(|threads| threads.iter().all(|t| t["id"] != thread_id))
        );

        let listed_all: serde_json::Value = client
            .get(format!(
                "http://{addr}/v1/threads/summary?include_archived=true&limit=100"
            ))
            .send()
            .await
            .unwrap()
            .error_for_status()?
            .json()
            .await
            .unwrap();
        assert!(
            listed_all
                .as_array()
                .is_some_and(|threads| threads.iter().any(|t| t["id"] == thread_id))
        );

        let unarchived: serde_json::Value = client
            .patch(format!("http://{addr}/v1/threads/{thread_id}"))
            .json(&json!({ "archived": false }))
            .send()
            .await
            .unwrap()
            .error_for_status()?
            .json()
            .await
            .unwrap();
        assert_eq!(unarchived["archived"], false);

        let invalid_patch = client
            .patch(format!("http://{addr}/v1/threads/{thread_id}"))
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(invalid_patch.status(), StatusCode::BAD_REQUEST);

        let missing_patch = client
            .patch(format!("http://{addr}/v1/threads/thr_missing"))
            .json(&json!({ "archived": true }))
            .send()
            .await
            .unwrap();
        assert_eq!(missing_patch.status(), StatusCode::NOT_FOUND);

        let detail: serde_json::Value = client
            .get(format!("http://{addr}/v1/threads/{thread_id}"))
            .send()
            .await
            .unwrap()
            .error_for_status()?
            .json()
            .await
            .unwrap();
        assert_eq!(detail["thread"]["id"], thread_id);

        let resumed: serde_json::Value = client
            .post(format!("http://{addr}/v1/threads/{thread_id}/resume"))
            .send()
            .await
            .unwrap()
            .error_for_status()?
            .json()
            .await
            .unwrap();
        assert_eq!(resumed["id"], thread_id);

        let forked: serde_json::Value = client
            .post(format!("http://{addr}/v1/threads/{thread_id}/fork"))
            .send()
            .await
            .unwrap()
            .error_for_status()?
            .json()
            .await
            .unwrap();
        let forked_id = forked["id"].as_str().context("missing forked id")?;
        assert_ne!(forked_id, thread_id);

        // Install a mock engine so the turn completes without calling the real API.
        // The mock handles both SendMessage and CompactContext ops so the
        // compact endpoint tested later also works.
        let harness = crate::core::engine::mock_engine_handle();
        runtime_threads
            .install_test_engine(&thread_id, harness.handle.clone())
            .await
            .unwrap();
        let mut rx_op = harness.rx_op;
        let tx_event = harness.tx_event;
        tokio::spawn(async move {
            while let Some(op) = rx_op.recv().await {
                match op {
                    Op::SendMessage { .. } => {
                        let _ = tx_event
                            .send(EngineEvent::TurnStarted {
                                turn_id: "mock_lifecycle".to_string(),
                                synthesized: false,
                            })
                            .await;
                        let _ = tx_event
                            .send(EngineEvent::MessageStarted { index: 0 })
                            .await;
                        let _ = tx_event
                            .send(EngineEvent::MessageDelta {
                                index: 0,
                                content: "mock reply".to_string(),
                            })
                            .await;
                        let _ = tx_event
                            .send(EngineEvent::MessageComplete { index: 0 })
                            .await;
                        let _ = tx_event
                            .send(EngineEvent::TurnComplete {
                                usage: Usage {
                                    input_tokens: 10,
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
                    }
                    Op::CompactContext => {
                        let _ = tx_event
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
                            .await;
                    }
                    _ => {}
                }
            }
        });

        let turn_start: serde_json::Value = client
            .post(format!("http://{addr}/v1/threads/{thread_id}/turns"))
            .json(&json!({ "prompt": "thread endpoint test" }))
            .send()
            .await
            .unwrap()
            .error_for_status()?
            .json()
            .await
            .unwrap();
        let turn_id = turn_start["turn"]["id"]
            .as_str()
            .context("missing turn id")?
            .to_string();

        let _ = wait_for_terminal_turn_status(
            &client,
            addr,
            &thread_id,
            &turn_id,
            Duration::from_secs(2),
        )
        .await
        .unwrap();

        let steer_resp = client
            .post(format!(
                "http://{addr}/v1/threads/{thread_id}/turns/{turn_id}/steer"
            ))
            .json(&json!({ "prompt": "late steer" }))
            .send()
            .await
            .unwrap();
        assert_eq!(steer_resp.status(), StatusCode::CONFLICT);

        let interrupt_resp = client
            .post(format!(
                "http://{addr}/v1/threads/{thread_id}/turns/{turn_id}/interrupt"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(interrupt_resp.status(), StatusCode::CONFLICT);

        let compact_start: serde_json::Value = client
            .post(format!("http://{addr}/v1/threads/{thread_id}/compact"))
            .json(&json!({ "reason": "test manual compact" }))
            .send()
            .await
            .unwrap()
            .error_for_status()?
            .json()
            .await
            .unwrap();
        assert_eq!(compact_start["thread"]["id"], thread_id);

        let events_resp = client
            .get(format!(
                "http://{addr}/v1/threads/{thread_id}/events?since_seq=0"
            ))
            .send()
            .await
            .unwrap()
            .error_for_status()?;
        let content_type = events_resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string();
        assert!(content_type.starts_with("text/event-stream"));
        let chunk_text = read_first_sse_frame(events_resp).await.unwrap();
        assert!(
            chunk_text.contains("event:"),
            "expected SSE event chunk, got: {chunk_text}"
        );
        let (event_name, payload) = parse_sse_frame(&chunk_text)?;
        assert_eq!(event_name, "thread.started");
        assert!(
            event_name.starts_with("item.")
                || event_name.starts_with("turn.")
                || event_name.starts_with("thread.")
                || event_name == "turn.completed"
                || event_name == "turn.started"
                || event_name == "thread.started",
            "unexpected first event name: {event_name}"
        );
        assert_eq!(payload["event"], payload["kind"]);
        assert!(payload.get("turn_id").is_some());
        assert!(payload.get("item_id").is_some());
        assert!(payload["turn_id"].is_null());
        assert!(payload["item_id"].is_null());
        assert_eq!(payload["thread_id"], thread_id);
        assert!(
            payload["schema_version"]
                .as_u64()
                .is_some_and(|version| version >= 1)
        );
        assert!(payload.get("seq").and_then(Value::as_u64).is_some());
        assert!(payload["payload"].is_object() || payload["payload"].is_array());

        handle.abort();
        Ok(())
    }

    #[tokio::test]
    async fn events_endpoint_respects_since_seq_cursor() -> Result<()> {
        let (addr, runtime_threads, handle) = spawn_test_server().await?;
        let client = loopback_client();

        let created: serde_json::Value = client
            .post(format!("http://{addr}/v1/threads"))
            .json(&json!({}))
            .send()
            .await
            .unwrap()
            .error_for_status()?
            .json()
            .await
            .unwrap();
        let thread_id = created["id"]
            .as_str()
            .context("missing thread id")?
            .to_string();

        // Install a mock engine so the turn completes without calling the real API.
        let harness = crate::core::engine::mock_engine_handle();
        runtime_threads
            .install_test_engine(&thread_id, harness.handle.clone())
            .await
            .unwrap();
        let mut rx_op = harness.rx_op;
        let tx_event = harness.tx_event;
        tokio::spawn(async move {
            if !matches!(rx_op.recv().await, Some(Op::SendMessage { .. })) {
                return;
            }
            let _ = tx_event
                .send(EngineEvent::TurnStarted {
                    turn_id: "mock_cursor".to_string(),
                    synthesized: false,
                })
                .await;
            let _ = tx_event
                .send(EngineEvent::MessageStarted { index: 0 })
                .await;
            let _ = tx_event
                .send(EngineEvent::MessageComplete { index: 0 })
                .await;
            let _ = tx_event
                .send(EngineEvent::TurnComplete {
                    usage: Usage {
                        input_tokens: 5,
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
        });

        let started: serde_json::Value = client
            .post(format!("http://{addr}/v1/threads/{thread_id}/turns"))
            .json(&json!({ "prompt": "cursor replay test" }))
            .send()
            .await
            .unwrap()
            .error_for_status()?
            .json()
            .await
            .unwrap();
        let turn_id = started["turn"]["id"]
            .as_str()
            .context("missing turn id")?
            .to_string();

        let _ = wait_for_terminal_turn_status(
            &client,
            addr,
            &thread_id,
            &turn_id,
            Duration::from_secs(2),
        )
        .await
        .unwrap();

        let resp_a = client
            .get(format!(
                "http://{addr}/v1/threads/{thread_id}/events?since_seq=0"
            ))
            .send()
            .await
            .unwrap()
            .error_for_status()?;
        let frame_a = read_first_sse_frame(resp_a).await.unwrap();
        let (event_a, payload_a) = parse_sse_frame(&frame_a)?;
        assert_eq!(event_a, "thread.started");
        assert!(payload_a.get("turn_id").is_some());
        assert!(payload_a.get("item_id").is_some());
        assert!(payload_a["turn_id"].is_null());
        assert!(payload_a["item_id"].is_null());
        assert!(payload_a.get("schema_version").is_some());
        assert_eq!(payload_a["event"], payload_a["kind"]);
        assert_eq!(payload_a["thread_id"], thread_id);
        let seq_a = payload_a
            .get("seq")
            .and_then(Value::as_u64)
            .context("missing seq in first replay frame")?;

        let resp_b = client
            .get(format!(
                "http://{addr}/v1/threads/{thread_id}/events?since_seq={seq_a}"
            ))
            .send()
            .await
            .unwrap()
            .error_for_status()?;
        let frame_b = read_first_sse_frame(resp_b).await.unwrap();
        let (_event_b, payload_b) = parse_sse_frame(&frame_b)?;
        assert!(payload_b.get("schema_version").is_some());
        assert_eq!(payload_b["event"], payload_b["kind"]);
        assert_eq!(payload_b["thread_id"], thread_id);
        let seq_b = payload_b
            .get("seq")
            .and_then(Value::as_u64)
            .context("missing seq in second replay frame")?;
        assert!(
            seq_b > seq_a,
            "expected seq after cursor: {seq_b} <= {seq_a}"
        );

        handle.abort();
        Ok(())
    }

    #[tokio::test]
    async fn steer_and_interrupt_endpoints_work_on_active_turn() -> Result<()> {
        // The attachment intake stores under the home it names: a scratch
        // home keeps the test image out of the user's `~/.codesmith`.
        let home = ScratchHome::mount();
        let (addr, runtime_threads, handle) = spawn_test_server().await?;
        let client = loopback_client();

        let created: serde_json::Value = client
            .post(format!("http://{addr}/v1/threads"))
            .json(&json!({}))
            .send()
            .await
            .unwrap()
            .error_for_status()?
            .json()
            .await
            .unwrap();
        let thread_id = created["id"]
            .as_str()
            .context("missing thread id")?
            .to_string();

        let harness = crate::core::engine::mock_engine_handle();
        runtime_threads
            .install_test_engine(&thread_id, harness.handle.clone())
            .await
            .unwrap();
        let mut rx_op = harness.rx_op;
        let mut rx_steer = harness.rx_steer;
        let tx_event = harness.tx_event;
        let cancel_token = harness.cancel_token;
        tokio::spawn(async move {
            if !matches!(rx_op.recv().await, Some(Op::SendMessage { .. })) {
                return;
            }
            let _ = tx_event
                .send(EngineEvent::TurnStarted {
                    turn_id: "engine_turn_api".to_string(),
                    synthesized: false,
                })
                .await;
            let _ = tx_event
                .send(EngineEvent::MessageStarted { index: 0 })
                .await;
            if let Some(steer) = rx_steer.recv().await {
                let _ = tx_event
                    .send(EngineEvent::MessageDelta {
                        index: 0,
                        content: format!("steer:{}", steer.text),
                    })
                    .await;
            }
            cancel_token.cancelled().await;
            sleep(Duration::from_millis(60)).await;
            let _ = tx_event
                .send(EngineEvent::TurnComplete {
                    usage: Usage {
                        input_tokens: 2,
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
        });

        let turn_start: serde_json::Value = client
            .post(format!("http://{addr}/v1/threads/{thread_id}/turns"))
            .json(&json!({ "prompt": "active controls" }))
            .send()
            .await
            .unwrap()
            .error_for_status()?
            .json()
            .await
            .unwrap();
        let turn_id = turn_start["turn"]["id"]
            .as_str()
            .context("missing turn id")?
            .to_string();

        // The steer carries one attachment: admitted through the same
        // intake as a turn's opening message, so the endpoint accepts
        // `attachments` on the wire.
        use base64::Engine as _;
        let png_data = base64::engine::general_purpose::STANDARD
            .encode([b"\x89PNG\r\n\x1a\n".as_slice(), &[0; 16]].concat());
        let steer_resp: serde_json::Value = client
            .post(format!(
                "http://{addr}/v1/threads/{thread_id}/turns/{turn_id}/steer"
            ))
            .json(&json!({
                "prompt": "please steer",
                "attachments": [{
                    "data": png_data,
                    "name": "shot.png",
                    "media_type": "image/png",
                }],
            }))
            .send()
            .await
            .unwrap()
            .error_for_status()?
            .json()
            .await
            .unwrap();
        assert_eq!(steer_resp["id"], turn_id);
        assert_eq!(steer_resp["steer_count"], 1);
        // ...and it was stored — once — under the scratch home.
        let stored: Vec<_> = fs::read_dir(home.path().join("attachments"))?
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(
            stored.len(),
            1,
            "the steer's image in the scratch home: {stored:?}"
        );

        let interrupt_resp: serde_json::Value = client
            .post(format!(
                "http://{addr}/v1/threads/{thread_id}/turns/{turn_id}/interrupt"
            ))
            .send()
            .await
            .unwrap()
            .error_for_status()?
            .json()
            .await
            .unwrap();
        assert_eq!(interrupt_resp["id"], turn_id);

        let terminal = wait_for_terminal_turn_status(
            &client,
            addr,
            &thread_id,
            &turn_id,
            Duration::from_secs(3),
        )
        .await
        .unwrap();
        assert_eq!(terminal, "interrupted");

        let events = runtime_threads.events_since(&thread_id, None)?;
        assert!(events.iter().any(|ev| ev.event == "turn.steered"));
        // The steer's user item carries the attachment descriptors, so a
        // client renders the settled message like any attachment-carrying
        // user item.
        assert!(events.iter().any(|ev| {
            ev.event == "item.completed"
                && ev.payload.pointer("/item/kind").and_then(Value::as_str) == Some("user_message")
                && ev.payload.pointer("/item/metadata/attachments").is_some()
        }));
        assert!(
            events
                .iter()
                .any(|ev| ev.event == "turn.interrupt_requested")
        );
        assert!(events.iter().any(|ev| {
            ev.event == "turn.completed"
                && ev
                    .payload
                    .get("turn")
                    .and_then(|turn| turn.get("status"))
                    .and_then(Value::as_str)
                    == Some("interrupted")
        }));

        handle.abort();
        Ok(())
    }

    #[tokio::test]
    async fn stream_compat_mapping_handles_expected_runtime_events() -> Result<()> {
        let agent_delta = RuntimeEventRecord {
            schema_version: 1,
            seq: 1,
            timestamp: chrono::Utc::now(),
            thread_id: "thr_test".to_string(),
            turn_id: Some("turn_test".to_string()),
            item_id: Some("item_test".to_string()),
            event: "item.delta".to_string(),
            payload: json!({
                "kind": "agent_message",
                "delta": "hello",
            }),
        };
        let mapped = map_compat_stream_event(&agent_delta).context("missing mapped SSE event")?;
        let stream = async_stream::stream! {
            yield Ok::<_, Infallible>(mapped);
        };
        let body = axum::body::to_bytes(Sse::new(stream).into_response().into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains("event: message.delta"));
        assert!(text.contains("\"content\":\"hello\""));

        let tool_start = RuntimeEventRecord {
            schema_version: 1,
            seq: 2,
            timestamp: chrono::Utc::now(),
            thread_id: "thr_test".to_string(),
            turn_id: Some("turn_test".to_string()),
            item_id: Some("item_tool".to_string()),
            event: "item.started".to_string(),
            payload: json!({
                "tool": { "id": "tool_1", "name": "exec_shell", "input": { "cmd": "pwd" } }
            }),
        };
        let mapped = map_compat_stream_event(&tool_start).context("missing tool.started event")?;
        let stream = async_stream::stream! {
            yield Ok::<_, Infallible>(mapped);
        };
        let body = axum::body::to_bytes(Sse::new(stream).into_response().into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains("event: tool.started"));

        let tool_done = RuntimeEventRecord {
            schema_version: 1,
            seq: 3,
            timestamp: chrono::Utc::now(),
            thread_id: "thr_test".to_string(),
            turn_id: Some("turn_test".to_string()),
            item_id: Some("item_tool".to_string()),
            event: "item.completed".to_string(),
            payload: json!({
                "item": {
                    "id": "item_tool",
                    "kind": "tool_call",
                    "summary": "ok",
                    "detail": "done"
                }
            }),
        };
        let mapped = map_compat_stream_event(&tool_done).context("missing tool.completed event")?;
        let stream = async_stream::stream! {
            yield Ok::<_, Infallible>(mapped);
        };
        let body = axum::body::to_bytes(Sse::new(stream).into_response().into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains("event: tool.completed"));
        assert!(text.contains("\"success\":true"));

        let unknown = RuntimeEventRecord {
            schema_version: 1,
            seq: 4,
            timestamp: chrono::Utc::now(),
            thread_id: "thr_test".to_string(),
            turn_id: Some("turn_test".to_string()),
            item_id: None,
            event: "item.delta".to_string(),
            payload: json!({
                "kind": "context_compaction",
                "delta": "ignored",
            }),
        };
        assert!(map_compat_stream_event(&unknown).is_none());
        Ok(())
    }

    /// A mock turn writes the thread's journal, and the thread's SSE endpoint
    /// replays it. `/v1/stream` itself has no success-path test: its handler
    /// creates the thread and starts the turn in one request, so no mock
    /// engine can be installed first and a real one would need a provider.
    #[tokio::test]
    async fn thread_events_endpoint_answers_sse_after_a_mock_turn() -> Result<()> {
        let (addr, runtime_threads, handle) = spawn_test_server().await?;
        let client = loopback_client();

        // Create a thread and install a mock engine so the turn doesn't call the real API.
        let created: serde_json::Value = client
            .post(format!("http://{addr}/v1/threads"))
            .json(&json!({}))
            .send()
            .await
            .unwrap()
            .error_for_status()?
            .json()
            .await
            .unwrap();
        let thread_id = created["id"]
            .as_str()
            .context("missing thread id")?
            .to_string();

        let harness = crate::core::engine::mock_engine_handle();
        runtime_threads
            .install_test_engine(&thread_id, harness.handle.clone())
            .await
            .unwrap();
        let mut rx_op = harness.rx_op;
        let tx_event = harness.tx_event;
        tokio::spawn(async move {
            if !matches!(rx_op.recv().await, Some(Op::SendMessage { .. })) {
                return;
            }
            let _ = tx_event
                .send(EngineEvent::TurnStarted {
                    turn_id: "mock_stream".to_string(),
                    synthesized: false,
                })
                .await;
            let _ = tx_event
                .send(EngineEvent::MessageStarted { index: 0 })
                .await;
            let _ = tx_event
                .send(EngineEvent::MessageDelta {
                    index: 0,
                    content: "streamed".to_string(),
                })
                .await;
            let _ = tx_event
                .send(EngineEvent::MessageComplete { index: 0 })
                .await;
            let _ = tx_event
                .send(EngineEvent::TurnComplete {
                    usage: Usage {
                        input_tokens: 4,
                        output_tokens: 2,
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
        });

        // Start the turn and wait for it to settle.
        let turn_start: serde_json::Value = client
            .post(format!("http://{addr}/v1/threads/{thread_id}/turns"))
            .json(&json!({ "prompt": "compatibility stream" }))
            .send()
            .await
            .unwrap()
            .error_for_status()?
            .json()
            .await
            .unwrap();
        let turn_id = turn_start["turn"]["id"]
            .as_str()
            .context("missing turn id")?
            .to_string();

        let _ = wait_for_terminal_turn_status(
            &client,
            addr,
            &thread_id,
            &turn_id,
            Duration::from_secs(2),
        )
        .await
        .unwrap();

        // Verify that the persisted events include the expected turn lifecycle events.
        let events = runtime_threads.events_since(&thread_id, None)?;
        assert!(
            events.iter().any(|ev| ev.event == "turn.started"),
            "expected turn.started event"
        );
        assert!(
            events.iter().any(|ev| ev.event == "turn.completed"),
            "expected turn.completed event"
        );

        // Verify the SSE endpoint returns event-stream content type.
        let events_resp = client
            .get(format!(
                "http://{addr}/v1/threads/{thread_id}/events?since_seq=0"
            ))
            .send()
            .await
            .unwrap()
            .error_for_status()?;
        let content_type = events_resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string();
        assert!(content_type.starts_with("text/event-stream"));

        handle.abort();
        Ok(())
    }

    #[tokio::test]
    async fn session_get_returns_404_for_missing_id() -> Result<()> {
        let (addr, _runtime_threads, handle) = spawn_test_server().await?;
        let client = loopback_client();

        let resp = client
            .get(format!("http://{addr}/v1/sessions/nonexistent_id"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);

        handle.abort();
        Ok(())
    }

    /// The body ceiling follows the attachment budget, and a full-budget
    /// message has to pass it: 16 MiB of files ride as 22,369,624 base64
    /// characters, which the fixed 16 MiB ceiling answered with a bare 413.
    /// One byte past the budget is the intake's refusal, naming it; one byte
    /// past the ceiling is the router's 413.
    #[tokio::test]
    async fn a_full_attachment_budget_passes_the_request_body_ceiling() -> Result<()> {
        use base64::Engine as _;

        // The intake stores what it admits: a scoped home, never the real one.
        let _env = codesmith_agent_runtime::test_support::HermeticEnv::new();
        assert_eq!(MAX_REQUEST_BODY_BYTES, 24 * MIB);
        let (addr, _runtime_threads, handle) = spawn_test_server().await?;
        let client = loopback_client();
        let turns = format!("http://{addr}/v1/threads/{}/turns", Uuid::new_v4());

        // Two files, each under the store's per-file cap.
        let (big, rest) = (
            10 * MIB,
            crate::media::MAX_MESSAGE_ATTACHMENT_BYTES - 10 * MIB,
        );
        let encode = |len: usize| base64::engine::general_purpose::STANDARD.encode(vec![0u8; len]);
        let message = |second: usize| {
            json!({"prompt": "see attached", "attachments": [
                {"data": encode(big), "name": "a.bin"},
                {"data": encode(second), "name": "b.bin"},
            ]})
        };

        let full = client.post(&turns).json(&message(rest)).send().await?;
        assert_ne!(
            full.status(),
            StatusCode::PAYLOAD_TOO_LARGE,
            "a message at the budget must pass the body ceiling"
        );

        let over_budget = client.post(&turns).json(&message(rest + 1)).send().await?;
        let status = over_budget.status();
        let text = over_budget.text().await?;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{text}");
        assert!(
            text.contains("16 MiB"),
            "the refusal names the budget: {text}"
        );

        let over_ceiling = client
            .post(&turns)
            .header(header::CONTENT_TYPE, "application/json")
            .body(vec![b'x'; MAX_REQUEST_BODY_BYTES + 1])
            .send()
            .await?;
        assert_eq!(over_ceiling.status(), StatusCode::PAYLOAD_TOO_LARGE);

        handle.abort();
        Ok(())
    }

    #[tokio::test]
    async fn session_endpoints_reject_invalid_id() -> Result<()> {
        let (addr, _runtime_threads, handle) = spawn_test_server().await?;
        let client = loopback_client();

        let get_resp = client
            .get(format!("http://{addr}/v1/sessions/invalid%20id"))
            .send()
            .await
            .unwrap();
        assert_eq!(get_resp.status(), StatusCode::BAD_REQUEST);

        let resume_resp = client
            .post(format!(
                "http://{addr}/v1/sessions/invalid%20id/resume-thread"
            ))
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(resume_resp.status(), StatusCode::BAD_REQUEST);

        let delete_resp = client
            .delete(format!("http://{addr}/v1/sessions/invalid%20id"))
            .send()
            .await
            .unwrap();
        assert_eq!(delete_resp.status(), StatusCode::BAD_REQUEST);

        handle.abort();
        Ok(())
    }

    #[tokio::test]
    async fn session_resume_thread_returns_404_for_missing_session() -> Result<()> {
        let (addr, _runtime_threads, handle) = spawn_test_server().await?;
        let client = loopback_client();

        let resp = client
            .post(format!(
                "http://{addr}/v1/sessions/nonexistent_session/resume-thread"
            ))
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);

        handle.abort();
        Ok(())
    }

    /// The preset center's catalog mirrors the Models page: a route the
    /// store lists no row for still offers config.toml's single
    /// `[providers.<route>] model`, so a provider configured before the
    /// catalog existed (the CLI's, or a hand-edited file) is selectable —
    /// where the store alone left every picker on "no models cataloged". A
    /// cataloged route is the store's alone, a route naming no model adds
    /// nothing, and the listing keeps the store's order.
    #[test]
    fn read_model_catalog_mirrors_config_models_for_uncataloged_routes() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let store = codesmith_state::StateStore::open(Some(tmp.path().join("state.db")))?;
        let config: Config = toml::from_str(
            r#"
            provider = "anthropic"

            [providers.anthropic]
            model = "glm-5.3-flash"
            display_model = "GLM-5.3-Flash"
            context_window = 1_000_000
            vision = true

            [providers.openai]
            model = "gpt-4o"

            [providers.ollama]

            [[providers.custom]]
            id = "acme"
            base_url = "https://acme.example/v1"
            model = "acme-1"
            "#,
        )?;
        let stored = |model_id: &str| codesmith_state::AvailableModel {
            provider: String::new(),
            model_id: model_id.to_string(),
            display_name: None,
            context_window: None,
            vision: false,
            position: 0,
            updated_at: 0,
        };
        // The Models page cataloged openai; anthropic, ollama and acme it
        // never did — anthropic and acme name a model in config.toml, ollama
        // does not.
        store.replace_available_models("openai", &[stored("gpt-5-mini"), stored("gpt-5")])?;

        // A fn, not a closure: the borrowed pairs outlive the call.
        fn listed(rows: &[codesmith_state::AvailableModel]) -> Vec<(&str, &str)> {
            rows.iter()
                .map(|row| (row.provider.as_str(), row.model_id.as_str()))
                .collect()
        }
        let rows = read_model_catalog(Some(&store), &config);
        assert_eq!(
            listed(&rows),
            vec![
                ("acme", "acme-1"),
                ("anthropic", "glm-5.3-flash"),
                ("openai", "gpt-5-mini"),
                ("openai", "gpt-5"),
            ],
            "the mirrors join in provider order; a cataloged route keeps its stored rows alone"
        );
        let glm = &rows[1];
        assert_eq!(glm.display_name.as_deref(), Some("GLM-5.3-Flash"));
        assert_eq!(glm.context_window, Some(1_000_000));
        assert!(glm.vision);
        // Without a store — unreadable, or a process that opened none — the
        // mirrors are the whole catalog, and openai falls back to its
        // config.toml model like every other route.
        let rows = read_model_catalog(None, &config);
        assert_eq!(
            listed(&rows),
            vec![
                ("acme", "acme-1"),
                ("anthropic", "glm-5.3-flash"),
                ("openai", "gpt-4o")
            ]
        );
        Ok(())
    }

    /// The available-models catalog: a route's rows land in the store, show
    /// up in `GET /v1/models/catalog` and in that route's `/v1/models` rows
    /// (a cataloged model is routable like a registry row), and a route that
    /// is neither a builtin slug nor a declared custom id is refused.
    #[tokio::test]
    async fn models_catalog_round_trips_and_joins_the_picker_rows() -> Result<()> {
        let root = std::env::temp_dir().join(format!("models-catalog-{}", Uuid::new_v4()));
        let sessions_dir = root.join("sessions");
        let mut state = direct_state(root.clone(), sessions_dir).await?;
        state.state_store = Some(Arc::new(codesmith_state::StateStore::open(Some(
            root.join("state.db"),
        ))?));
        let row =
            |model_id: &str, display_name: Option<&str>, context_window: Option<i64>| CatalogRow {
                model_id: model_id.to_string(),
                display_name: display_name.map(str::to_string),
                context_window,
                vision: false,
            };

        // Before any write the catalog is empty.
        assert!(
            models_catalog(State(state.clone()))
                .await
                .expect("catalog read")
                .0
                .is_empty()
        );

        // An undeclared route — one neither the running fold nor config.toml
        // names — is refused before the store is touched.
        let undeclared = replace_models_catalog(
            State(state.clone()),
            Path(format!("acme-{}", Uuid::new_v4())),
            Json(vec![row("acme-1", None, None)]),
        )
        .await;
        assert_eq!(undeclared.unwrap_err().status, StatusCode::BAD_REQUEST);
        // A builtin slug takes the rows; position is the list order.
        let written = replace_models_catalog(
            State(state.clone()),
            Path("deepseek".to_string()),
            Json(vec![
                row("deepseek-v4-pro", Some("Pro"), Some(999_001)),
                CatalogRow {
                    vision: true,
                    ..row("deepseek-v4-turbo", None, None)
                },
            ]),
        )
        .await
        .expect("catalog write")
        .0;
        assert_eq!(written.len(), 2);
        assert_eq!((written[0].position, written[1].position), (0, 1));
        assert_eq!(written[0].display_name.as_deref(), Some("Pro"));
        assert!(written[1].vision);
        // A repeated id is refused and leaves the catalog as it was.
        let twice = replace_models_catalog(
            State(state.clone()),
            Path("deepseek".to_string()),
            Json(vec![row("x", None, None), row("x", None, None)]),
        )
        .await;
        assert_eq!(twice.unwrap_err().status, StatusCode::BAD_REQUEST);
        assert_eq!(
            models_catalog(State(state.clone()))
                .await
                .expect("catalog read")
                .0
                .len(),
            2
        );

        // The route's picker rows carry the catalog beside the registry: the
        // catalog's window wins for its row, and an id the registry does not
        // know is listed; another route's rows do not leak in.
        let rows = list_models(
            State(state.clone()),
            Query(ListModelsQuery {
                provider: Some("deepseek".into()),
            }),
        )
        .await
        .expect("picker rows")
        .0;
        let pro = rows
            .iter()
            .find(|entry| entry.id == "deepseek-v4-pro")
            .expect("the registry row");
        assert_eq!(
            pro.context_window,
            Some(999_001),
            "the catalog's window wins for its row"
        );
        assert!(
            rows.iter()
                .any(|entry| entry.id == "deepseek-v4-turbo" && entry.provider == "deepseek"),
            "{rows:?}"
        );
        let other = list_models(
            State(state.clone()),
            Query(ListModelsQuery {
                provider: Some("openai".into()),
            }),
        )
        .await
        .expect("other route's picker rows")
        .0;
        assert!(!other.iter().any(|entry| entry.id == "deepseek-v4-turbo"));

        fs::remove_dir_all(&root).ok();
        Ok(())
    }

    /// Found in the desktop review: `GET /v1/models` answers only the
    /// active provider's rows, so the desktop's model settings — asking for
    /// a builtin they are not switched to — got an empty catalog. A named
    /// `provider` answers that route's registry rows; the unscoped catalog is
    /// unchanged.
    #[tokio::test]
    async fn models_catalog_answers_a_named_provider() -> Result<()> {
        let root = std::env::temp_dir().join(format!("models-named-provider-{}", Uuid::new_v4()));
        let sessions_dir = root.join("sessions");
        let config = Config {
            provider: Some("anthropic".into()),
            ..Config::default()
        };
        let (addr, _runtime_threads, handle) = spawn_test_server_with_config(
            root.clone(),
            sessions_dir.clone(),
            None,
            false,
            Some(config),
        )
        .await?;
        let client = loopback_client();
        let named: Vec<serde_json::Value> = client
            .get(format!("http://{addr}/v1/models?provider=deepseek"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(
            !named.is_empty(),
            "the registry knows DeepSeek rows: {named:?}"
        );
        assert!(
            named
                .iter()
                .all(|model| model["provider"] == json!("deepseek")),
            "{named:?}"
        );
        assert!(
            named.iter().all(|model| model["default"] == json!(false)),
            "the default row belongs to the active provider: {named:?}"
        );
        // The unscoped catalog still answers the active provider alone.
        let scoped: Vec<serde_json::Value> = client
            .get(format!("http://{addr}/v1/models"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(
            scoped
                .iter()
                .all(|model| model["provider"] == json!("anthropic")),
            "{scoped:?}"
        );

        handle.abort();
        Ok(())
    }

    /// A provider-scoped model the static registry does not know (the user's
    /// configured provider, e.g. anthropic + claude-sonnet-4-5) must be the
    /// catalog's default and carry its own row — the desktop bridge's model
    /// seat reads exactly this catalog, and before the fix it offered the
    /// wrong default with no row for the configured model at all.
    #[tokio::test]
    async fn models_catalog_defaults_to_the_configured_provider_model() -> Result<()> {
        let root = std::env::temp_dir().join(format!("deepseek-models-default-{}", Uuid::new_v4()));
        let sessions_dir = root.join("sessions");
        let config = Config {
            provider: Some("anthropic".into()),
            providers: Some(crate::config::ProvidersConfig {
                anthropic: crate::config::ProviderConfig {
                    model: Some("claude-sonnet-4-5".into()),
                    ..Default::default()
                },
                ..Default::default()
            }),
            ..Config::default()
        };
        let (addr, _runtime_threads, handle) = spawn_test_server_with_config(
            root.clone(),
            sessions_dir.clone(),
            None,
            false,
            Some(config),
        )
        .await?;
        let client = loopback_client();
        let models: Vec<serde_json::Value> = client
            .get(format!("http://{addr}/v1/models"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let configured = models
            .iter()
            .find(|model| model["id"] == json!("claude-sonnet-4-5"))
            .cloned()
            .expect("the configured provider model must be listed");
        assert_eq!(configured["provider"], json!("anthropic"));
        assert_eq!(configured["default"], json!(true));
        assert_eq!(
            models
                .iter()
                .filter(|model| model["default"] == json!(true))
                .count(),
            1,
            "exactly one default: {models:?}"
        );
        // The catalog is scoped to the active provider: no other builtin's
        // rows (they would be offered with no key or base URL to serve
        // them). The static registry has no anthropic rows, so the
        // configured default is the catalog's only entry.
        assert!(
            models
                .iter()
                .all(|model| model["provider"] == json!("anthropic")),
            "catalog must not list other providers' models: {models:?}"
        );
        // A thread created without an explicit model takes the same
        // configured default (the desktop bridge's session/create posts no
        // model).
        let thread: serde_json::Value = client
            .post(format!("http://{addr}/v1/threads"))
            .json(&serde_json::json!({}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(
            thread["model"],
            json!("claude-sonnet-4-5"),
            "thread default model: {thread}"
        );
        handle.abort();
        Ok(())
    }

    #[tokio::test]
    async fn summary_reports_a_live_turn_in_wire_vocabulary() -> Result<()> {
        use crate::runtime_threads::{RuntimeThreadStore, RuntimeTurnStatus, TurnRecord};
        let root = std::env::temp_dir().join(format!("deepseek-summary-status-{}", Uuid::new_v4()));
        let sessions_dir = root.join("sessions");
        fs::create_dir_all(&sessions_dir)?;

        let (addr, runtime_threads, handle) =
            spawn_test_server_with_root(root.clone(), sessions_dir.clone()).await?;
        let client = loopback_client();

        let thread = runtime_threads
            .create_thread(CreateThreadRequest {
                worker_model: None,
                model: Some(DEFAULT_TEXT_MODEL.to_string()),
                workspace: Some(root.clone()),
                mode: Some("agent".to_string()),
                allow_shell: None,
                trust_mode: None,
                auto_approve: None,
                archived: false,
                system_prompt: None,
                task_id: None,
            })
            .await?;

        // The summary reads the persisted record: write it through the
        // store's own serializer, exactly as a live turn lands.
        let now = Utc::now();
        RuntimeThreadStore::open(root.join("runtime"))?.save_turn(&TurnRecord {
            // The store's current record version (CURRENT_RUNTIME_SCHEMA_VERSION).
            schema_version: 2,
            id: format!("turn_{}", &Uuid::new_v4().to_string()[..8]),
            thread_id: thread.id.clone(),
            status: RuntimeTurnStatus::InProgress,
            input_summary: "working".to_string(),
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
        })?;

        let summaries: serde_json::Value = client
            .get(format!("http://{addr}/v1/threads/summary?limit=500"))
            .send()
            .await
            .unwrap()
            .error_for_status()?
            .json()
            .await
            .unwrap();
        let row = summaries
            .as_array()
            .and_then(|rows| rows.iter().find(|row| row["id"] == thread.id))
            .expect("the runtime thread in the summary list");
        assert_eq!(
            row["latest_turn_status"], "in_progress",
            "a live turn must read in the wire vocabulary, not Debug's: {row}"
        );
        assert_eq!(
            row["workspace"],
            json!(root.to_string_lossy()),
            "the summary carries the thread's own workspace: {row}"
        );

        handle.abort();
        Ok(())
    }

    /// Found in the desktop once list rows carry the runtime's title: a
    /// thread whose latest turn was `/compact` read as its internal reason.
    /// The bridge's title projection skips a host-originated turn (one with
    /// no user message); the list row reads the same turn.
    #[tokio::test]
    async fn summary_title_skips_a_host_originated_latest_turn() -> Result<()> {
        use crate::runtime_threads::{
            RuntimeThreadStore, RuntimeTurnStatus, TurnItemKind, TurnItemLifecycleStatus,
            TurnItemRecord, TurnRecord,
        };
        let root = std::env::temp_dir().join(format!("deepseek-summary-title-{}", Uuid::new_v4()));
        let sessions_dir = root.join("sessions");
        fs::create_dir_all(&sessions_dir)?;
        let (addr, runtime_threads, handle) =
            spawn_test_server_with_root(root.clone(), sessions_dir.clone()).await?;
        let client = loopback_client();
        let thread = runtime_threads
            .create_thread(CreateThreadRequest {
                worker_model: None,
                model: Some(DEFAULT_TEXT_MODEL.to_string()),
                workspace: Some(root.clone()),
                mode: Some("agent".to_string()),
                allow_shell: None,
                trust_mode: None,
                auto_approve: None,
                archived: false,
                system_prompt: None,
                task_id: None,
            })
            .await?;
        let store = RuntimeThreadStore::open(root.join("runtime"))?;
        let now = Utc::now();
        let turn = |summary: &str, at: chrono::DateTime<Utc>| TurnRecord {
            schema_version: 2,
            id: format!("turn_{}", &Uuid::new_v4().to_string()[..8]),
            thread_id: thread.id.clone(),
            status: RuntimeTurnStatus::Completed,
            input_summary: summary.to_string(),
            created_at: at,
            started_at: Some(at),
            ended_at: Some(at),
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
        let item = |turn_id: &str, kind: TurnItemKind| TurnItemRecord {
            schema_version: 2,
            id: format!("item_{}", &Uuid::new_v4().to_string()[..8]),
            turn_id: turn_id.to_string(),
            kind,
            status: TurnItemLifecycleStatus::Completed,
            summary: String::new(),
            detail: None,
            metadata: None,
            artifact_refs: Vec::new(),
            started_at: Some(now),
            ended_at: Some(now),
        };
        // The prompted turn, then the compaction the user ran afterwards.
        let prompted = turn("fix the dashboard", now);
        store.save_item(&item(&prompted.id, TurnItemKind::UserMessage))?;
        store.save_turn(&prompted)?;
        let compaction = turn(
            "Manual context compaction",
            now + chrono::Duration::seconds(1),
        );
        store.save_item(&item(&compaction.id, TurnItemKind::ContextCompaction))?;
        store.save_turn(&compaction)?;

        let summaries: serde_json::Value = client
            .get(format!("http://{addr}/v1/threads/summary?limit=500"))
            .send()
            .await
            .unwrap()
            .error_for_status()?
            .json()
            .await
            .unwrap();
        let row = summaries
            .as_array()
            .and_then(|rows| rows.iter().find(|row| row["id"] == thread.id))
            .expect("the runtime thread in the summary list");
        assert_eq!(
            row["title"], "fix the dashboard",
            "the latest prompted turn names the thread, not the compaction: {row}"
        );

        handle.abort();
        Ok(())
    }

    /// The thread and session listings take saved-session metadata from the
    /// session catalog: the first listing scans the store once and mirrors
    /// it, the ones after read the catalog (no snapshot parsed), and a
    /// snapshot rewritten since is picked up by the rebuild the freshness
    /// check triggers — so the rows never go stale.
    #[tokio::test]
    async fn thread_and_session_listings_serve_saved_sessions_from_the_catalog() -> Result<()> {
        let root =
            std::env::temp_dir().join(format!("codesmith-catalog-listings-{}", Uuid::new_v4()));
        let sessions_dir = root.join("sessions");
        let mut state = direct_state(root.clone(), sessions_dir.clone()).await?;
        let catalog = Arc::new(codesmith_state::StateStore::open(Some(
            root.join("state.db"),
        ))?);
        state.state_store = Some(catalog.clone());
        let mut session = codesmith_session::store::create_saved_session_with_id_and_mode(
            "sess_cataloged".to_string(),
            &[],
            DEFAULT_TEXT_MODEL,
            &root,
            0,
            None,
            Some("agent"),
        );
        session.metadata.title = "cataloged".to_string();
        state.sessions.save_session(&session)?;
        assert!(catalog.session_catalog()?.is_none(), "nothing indexed yet");

        // First listing: the store is scanned once and mirrored.
        let Json(listed) = list_sessions(
            State(state.clone()),
            Query(SessionsQuery {
                search: None,
                limit: None,
            }),
        )
        .await
        .map_err(|err| anyhow::anyhow!(err.message))?;
        assert_eq!(listed.sessions.len(), 1);
        assert_eq!(listed.sessions[0].title, "cataloged");
        assert_eq!(catalog.session_catalog()?.expect("mirrored").len(), 1);

        // A snapshot rewritten behind the catalog's back: the next listing
        // finds the catalog stale and rebuilds it, so the thread row (the
        // same metadata, overlaid) carries the new title.
        std::thread::sleep(Duration::from_millis(5));
        let mut retitled = session.clone();
        retitled.metadata.title = "retitled".to_string();
        state.sessions.save_session(&retitled)?;
        let Json(threads) = list_threads(
            State(state.clone()),
            Query(ThreadsQuery {
                limit: None,
                include_archived: None,
                archived_only: None,
            }),
        )
        .await
        .map_err(|err| anyhow::anyhow!(err.message))?;
        assert_eq!(
            threads.len(),
            1,
            "a saved session lists without a runtime thread of its own"
        );
        assert_eq!(threads[0].title.as_deref(), Some("retitled"));
        assert!(crate::session_catalog::is_fresh(&state.sessions, &catalog)?);
        let Json(listed) = list_sessions(
            State(state.clone()),
            Query(SessionsQuery {
                search: None,
                limit: None,
            }),
        )
        .await
        .map_err(|err| anyhow::anyhow!(err.message))?;
        assert_eq!(listed.sessions[0].title, "retitled");
        Ok(())
    }

    /// The index is rebuilt by whichever listing found it stale, so it must
    /// hold every row, archived included: an `archived_only` rebuild used to
    /// write an archived-only index, and the next default listing — finding
    /// it fresh — answered empty. And a thread created after the reconcile
    /// must be listed: only session files were stamped, so a runtime-only
    /// thread (no session file yet) never invalidated the index.
    #[tokio::test]
    async fn summary_index_answers_every_filter_and_sees_a_new_thread() -> Result<()> {
        /// The listing's ids as a set: order is the client's concern.
        async fn summary_ids(
            state: &RuntimeApiState,
            query: &ThreadSummaryQuery,
        ) -> Result<std::collections::BTreeSet<String>> {
            let Json(rows) = list_threads_summary(State(state.clone()), Query(query.clone()))
                .await
                .map_err(|err| anyhow::anyhow!(err.message))?;
            Ok(rows.into_iter().map(|row| row.id).collect())
        }
        let archived_only = ThreadSummaryQuery {
            limit: None,
            search: None,
            include_archived: None,
            archived_only: Some(true),
        };
        let default_filter = ThreadSummaryQuery {
            limit: None,
            search: None,
            include_archived: None,
            archived_only: None,
        };
        let include_archived = ThreadSummaryQuery {
            limit: None,
            search: None,
            include_archived: Some(true),
            archived_only: None,
        };

        let root = std::env::temp_dir().join(format!("codesmith-summary-index-{}", Uuid::new_v4()));
        let sessions_dir = root.join("sessions");
        let mut state = direct_state(root.clone(), sessions_dir.clone()).await?;
        state.state_store = Some(Arc::new(codesmith_state::StateStore::open(Some(
            root.join("state.db"),
        ))?));
        let new_thread = || CreateThreadRequest {
            worker_model: None,
            model: None,
            workspace: Some(root.clone()),
            mode: Some("agent".to_string()),
            allow_shell: None,
            trust_mode: None,
            auto_approve: None,
            archived: false,
            system_prompt: None,
            task_id: None,
        };
        let active = state.runtime_threads.create_thread(new_thread()).await?;
        let archived = state
            .runtime_threads
            .update_thread(
                &state.runtime_threads.create_thread(new_thread()).await?.id,
                UpdateThreadRequest {
                    archived: Some(true),
                    ..Default::default()
                },
            )
            .await?;
        // Session-backed rows (the session is canonical for the archive flag,
        // so it carries the thread's), every record predating the reconcile,
        // so the listing after the rebuild reads the index rather than
        // rescanning.
        for thread in [&active, &archived] {
            let mut session = codesmith_session::store::create_saved_session_with_id_and_mode(
                thread.id.clone(),
                &[],
                DEFAULT_TEXT_MODEL,
                &root,
                0,
                None,
                Some("agent"),
            );
            session.metadata.archived = thread.archived;
            state.sessions.save_session(&session)?;
        }
        let past = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000);
        let mut stamped = vec![sessions_dir];
        stamped.extend(state.runtime_threads.store().summary_stamp_dirs());
        for dir in stamped {
            for entry in fs::read_dir(&dir)? {
                let path = entry?.path();
                if path.extension().is_some_and(|ext| ext == "json") {
                    fs::OpenOptions::new()
                        .write(true)
                        .open(&path)?
                        .set_modified(past)?;
                }
            }
        }

        // A never-written index is rebuilt by the archived-only listing…
        assert_eq!(
            summary_ids(&state, &archived_only).await?,
            std::collections::BTreeSet::from([archived.id.clone()])
        );
        // …and the next default listing finds it fresh: it must still see the
        // active thread, not the archived-only set the rebuild wrote.
        let (stamps, stamped_ok) = summary_file_stamps(&state).await;
        assert!(
            stamped_ok
                && state
                    .state_store
                    .as_ref()
                    .expect("state index")
                    .workspace_index_is_fresh(&stamps)?,
            "the rebuild must leave a fresh index for the next listing"
        );
        assert_eq!(
            summary_ids(&state, &default_filter).await?,
            std::collections::BTreeSet::from([active.id.clone()])
        );
        // The fresh index answers with each row's own workspace — the field
        // the desktop list used to join a second read for.
        let Json(indexed) =
            list_threads_summary(State(state.clone()), Query(default_filter.clone()))
                .await
                .map_err(|err| anyhow::anyhow!(err.message))?;
        assert!(
            indexed.iter().all(|row| row.workspace == root),
            "an indexed row carries its workspace: {indexed:?}"
        );
        assert_eq!(
            summary_ids(&state, &include_archived).await?,
            std::collections::BTreeSet::from([active.id.clone(), archived.id.clone()])
        );
        // A thread created since the reconcile is a runtime record alone: it
        // must invalidate the index and be listed.
        let created = state.runtime_threads.create_thread(new_thread()).await?;
        assert_eq!(
            summary_ids(&state, &default_filter).await?,
            std::collections::BTreeSet::from([active.id.clone(), created.id.clone()])
        );
        Ok(())
    }

    #[tokio::test]
    async fn session_resume_thread_creates_thread_from_saved_session() -> Result<()> {
        let root = std::env::temp_dir().join(format!("deepseek-session-resume-{}", Uuid::new_v4()));
        let sessions_dir = root.join("sessions");
        fs::create_dir_all(&sessions_dir)?;
        let session = json!({
            "schema_version": 1,
            "metadata": {
                "id": "sess_test_resume",
                "title": "Test resume session",
                "created_at": "2025-01-01T00:00:00Z",
                "updated_at": "2025-01-01T00:10:00Z",
                "message_count": 2,
                "total_tokens": 100,
                "model": "deepseek-v4-pro",
                "workspace": "/tmp/test",
                "mode": "agent"
            },
            "messages": [
                {
                    "role": "user",
                    "content": [{ "type": "text", "text": "Hello, world!" }]
                },
                {
                    "role": "assistant",
                    "content": [{ "type": "text", "text": "Hello! How can I help you?" }]
                }
            ],
            "system_prompt": null
        });
        fs::write(
            sessions_dir.join("sess_test_resume.json"),
            serde_json::to_string_pretty(&session)?,
        )?;

        let (addr, _runtime_threads, handle) =
            spawn_test_server_with_root(root.clone(), sessions_dir.clone()).await?;
        let client = loopback_client();

        let resp = client
            .post(format!(
                "http://{addr}/v1/sessions/sess_test_resume/resume-thread"
            ))
            .json(&json!({ "model": "deepseek-v4-pro" }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        let resumed: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(resumed["session_id"], "sess_test_resume");
        assert_eq!(resumed["message_count"], 2);

        let thread_id = resumed["thread_id"]
            .as_str()
            .context("missing resumed thread id")?;
        // The thread id IS the saved session id, so the desktop row and the
        // CLI's session store address the same conversation.
        assert_eq!(thread_id, "sess_test_resume");
        let detail: serde_json::Value = client
            .get(format!("http://{addr}/v1/threads/{thread_id}"))
            .send()
            .await
            .unwrap()
            .error_for_status()?
            .json()
            .await
            .unwrap();
        assert_eq!(detail["thread"]["id"], thread_id);
        assert_eq!(detail["thread"]["workspace"], "/tmp/test");
        assert_eq!(detail["thread"]["title"], "Test resume session");
        assert_eq!(detail["turns"].as_array().map_or(0, Vec::len), 1);
        assert_eq!(detail["items"].as_array().map_or(0, Vec::len), 2);

        // A retry is idempotent: same thread, same turns — the desktop can
        // re-open a row without growing a duplicate conversation.
        let retry = client
            .post(format!(
                "http://{addr}/v1/sessions/sess_test_resume/resume-thread"
            ))
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(retry.status(), StatusCode::CREATED);
        let retry: serde_json::Value = retry.json().await.unwrap();
        assert_eq!(retry["thread_id"], thread_id);
        let detail: serde_json::Value = client
            .get(format!("http://{addr}/v1/threads/{thread_id}"))
            .send()
            .await
            .unwrap()
            .error_for_status()?
            .json()
            .await
            .unwrap();
        assert_eq!(detail["turns"].as_array().map_or(0, Vec::len), 1);
        assert_eq!(detail["items"].as_array().map_or(0, Vec::len), 2);

        handle.abort();
        Ok(())
    }

    #[tokio::test]
    async fn saved_sessions_list_and_project_without_an_import_pass() -> Result<()> {
        let root = std::env::temp_dir().join(format!("deepseek-session-list-{}", Uuid::new_v4()));
        let sessions_dir = root.join("sessions");
        fs::create_dir_all(&sessions_dir)?;
        let store = codesmith_session::store::FileSessionStore::new(sessions_dir.clone())?;
        let messages = vec![
            crate::models::Message {
                role: "user".to_string(),
                content: vec![crate::models::ContentBlock::Text {
                    text: "hello".to_string(),
                    cache_control: None,
                }],
            },
            crate::models::Message {
                role: "assistant".to_string(),
                content: vec![crate::models::ContentBlock::Text {
                    text: "hi".to_string(),
                    cache_control: None,
                }],
            },
        ];
        let mut session = codesmith_session::store::create_saved_session_with_id_and_mode(
            "sess_listed".to_string(),
            &messages,
            "deepseek-v4-pro",
            sessions_dir.as_path(),
            10,
            None,
            Some("plan"),
        );
        // A session created in another directory keeps its own workspace.
        session.metadata.title = "Terminal chat".to_string();
        session.metadata.workspace = PathBuf::from("/tmp/legacy-listed");
        store.save_session(&session)?;

        let (addr, runtime_threads, handle) =
            spawn_test_server_with_root(root.clone(), sessions_dir.clone()).await?;
        let client = loopback_client();

        // The list is the saved-session store: the terminal conversation is
        // there without the server writing a thread/turn/item copy.
        let threads: serde_json::Value = client
            .get(format!("http://{addr}/v1/threads?limit=500"))
            .send()
            .await
            .unwrap()
            .error_for_status()?
            .json()
            .await
            .unwrap();
        let row = threads
            .as_array()
            .and_then(|rows| rows.iter().find(|row| row["id"] == "sess_listed"))
            .expect("saved session in the thread list");
        assert_eq!(row["title"], "Terminal chat");
        assert_eq!(row["mode"], "plan");
        assert_eq!(row["workspace"], "/tmp/legacy-listed");
        assert!(
            !runtime_threads.has_thread("sess_listed")?,
            "listing must not copy the session into the runtime store"
        );

        let summaries: serde_json::Value = client
            .get(format!("http://{addr}/v1/threads/summary?limit=500"))
            .send()
            .await
            .unwrap()
            .error_for_status()?
            .json()
            .await
            .unwrap();
        let summary = summaries
            .as_array()
            .and_then(|rows| rows.iter().find(|row| row["id"] == "sess_listed"))
            .expect("saved session in the summary list");
        assert_eq!(summary["title"], "Terminal chat");
        assert_eq!(summary["latest_turn_status"], "completed");
        assert!(
            summary["latest_turn_id"].is_string(),
            "a saved conversation is not a blank row"
        );
        assert_eq!(
            summary["workspace"], "/tmp/legacy-listed",
            "the summary is the one read a sidebar row needs"
        );

        // Detail projects the session's turns/items on read, still with no
        // runtime record.
        let detail: serde_json::Value = client
            .get(format!("http://{addr}/v1/threads/sess_listed"))
            .send()
            .await
            .unwrap()
            .error_for_status()?
            .json()
            .await
            .unwrap();
        assert_eq!(detail["thread"]["title"], "Terminal chat");
        assert_eq!(detail["thread"]["mode"], "plan");
        assert_eq!(detail["turns"].as_array().map_or(0, Vec::len), 1);
        assert_eq!(detail["items"].as_array().map_or(0, Vec::len), 2);
        assert!(!runtime_threads.has_thread("sess_listed")?);

        // A PATCH is a write: it materializes the runtime record and mirrors
        // the metadata onto the canonical session file.
        let patched = client
            .patch(format!("http://{addr}/v1/threads/sess_listed"))
            .json(&json!({ "title": "Renamed in UI" }))
            .send()
            .await
            .unwrap();
        assert_eq!(patched.status(), StatusCode::OK);
        assert!(runtime_threads.has_thread("sess_listed")?);
        assert_eq!(
            store.load_session("sess_listed")?.metadata.title,
            "Renamed in UI"
        );

        // The write did not copy the conversation into turn/item files: the
        // detail keeps projecting the session.
        let detail: serde_json::Value = client
            .get(format!("http://{addr}/v1/threads/sess_listed"))
            .send()
            .await
            .unwrap()
            .error_for_status()?
            .json()
            .await
            .unwrap();
        assert_eq!(detail["thread"]["title"], "Renamed in UI");
        assert_eq!(detail["turns"].as_array().map_or(0, Vec::len), 1);

        // Archive is conversation metadata too: it lands in the session file
        // and the default list filters the row; `archived_only` brings it
        // back.
        let archived = client
            .patch(format!("http://{addr}/v1/threads/sess_listed"))
            .json(&json!({ "archived": true }))
            .send()
            .await
            .unwrap();
        assert_eq!(archived.status(), StatusCode::OK);
        assert!(store.load_session("sess_listed")?.metadata.archived);
        let listed: serde_json::Value = client
            .get(format!("http://{addr}/v1/threads?limit=500"))
            .send()
            .await
            .unwrap()
            .error_for_status()?
            .json()
            .await
            .unwrap();
        assert!(
            !listed
                .as_array()
                .is_some_and(|rows| rows.iter().any(|row| row["id"] == "sess_listed")),
            "an archived session leaves the default list"
        );
        let archived_only: serde_json::Value = client
            .get(format!(
                "http://{addr}/v1/threads?archived_only=true&limit=500"
            ))
            .send()
            .await
            .unwrap()
            .error_for_status()?
            .json()
            .await
            .unwrap();
        assert!(
            archived_only
                .as_array()
                .is_some_and(|rows| rows.iter().any(|row| row["id"] == "sess_listed")),
            "the archived view returns it"
        );

        handle.abort();
        Ok(())
    }

    #[tokio::test]
    async fn session_delete_returns_404_for_missing_id() -> Result<()> {
        let (addr, _runtime_threads, handle) = spawn_test_server().await?;
        let client = loopback_client();
        let resp = client
            .delete(format!("http://{addr}/v1/sessions/nonexistent-id"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        handle.abort();
        Ok(())
    }

    /// #561 / whalescale#255 — extra CORS origins from `RuntimeApiOptions`
    /// are added on top of the built-in defaults and propagate through to the
    /// `Access-Control-Allow-Origin` response header for preflight requests.
    /// Built-in defaults must keep working unchanged.
    #[tokio::test]
    async fn cors_layer_appends_extra_origins_and_keeps_defaults() -> Result<()> {
        // The cors_layer fn is the layer factory — exercise it through a
        // Router with a single trivial route so we can issue OPTIONS preflights
        // and observe the response headers.
        let extra = vec!["http://localhost:5173".to_string()];
        let layer = cors_layer(&extra);
        let router: Router = Router::new()
            .route("/probe", get(|| async { "ok" }))
            .layer(layer);

        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        let client = loopback_client();

        // The user-supplied origin is allowed.
        let resp = client
            .request(reqwest::Method::OPTIONS, format!("http://{addr}/probe"))
            .header("Origin", "http://localhost:5173")
            .header("Access-Control-Request-Method", "GET")
            .send()
            .await
            .unwrap();
        assert_eq!(
            resp.headers()
                .get("access-control-allow-origin")
                .and_then(|v| v.to_str().ok()),
            Some("http://localhost:5173")
        );

        // A built-in default origin still works.
        let resp = client
            .request(reqwest::Method::OPTIONS, format!("http://{addr}/probe"))
            .header("Origin", "http://localhost:1420")
            .header("Access-Control-Request-Method", "GET")
            .send()
            .await
            .unwrap();
        assert_eq!(
            resp.headers()
                .get("access-control-allow-origin")
                .and_then(|v| v.to_str().ok()),
            Some("http://localhost:1420")
        );

        // An origin that's neither configured nor a default is rejected
        // (CorsLayer omits the Allow-Origin header on mismatch).
        let resp = client
            .request(reqwest::Method::OPTIONS, format!("http://{addr}/probe"))
            .header("Origin", "http://malicious.example")
            .header("Access-Control-Request-Method", "GET")
            .send()
            .await
            .unwrap();
        assert!(
            resp.headers().get("access-control-allow-origin").is_none(),
            "non-allowed origin must not be echoed back"
        );

        // A plain (non-preflight) GET from an allowed origin passes the
        // layer and reaches the route handler.
        let resp = client
            .get(format!("http://{addr}/probe"))
            .header("Origin", "http://localhost:5173")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.text().await.unwrap(), "ok");

        handle.abort();
        Ok(())
    }

    /// #561 — invalid origins (non-ASCII, etc.) are skipped without aborting
    /// the layer build: the valid entries around them and the built-in
    /// defaults still grant their origins.
    #[tokio::test]
    async fn cors_layer_skips_invalid_origins() -> Result<()> {
        let extras = vec![
            "http://valid.example".to_string(),
            // Embedded NUL char makes `HeaderValue::from_str` fail.
            "http://invalid.example\0".to_string(),
            "  ".to_string(), // whitespace-only is dropped
        ];
        assert!(
            HeaderValue::from_str("http://invalid.example\0").is_err(),
            "the fixture must be no header value"
        );
        let router: Router = Router::new()
            .route("/probe", get(|| async { "ok" }))
            .layer(cors_layer(&extras));
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        let client = loopback_client();

        // The valid extra entry survives its invalid neighbours, and so does
        // every built-in default.
        let mut allowed = vec!["http://valid.example"];
        allowed.extend(DEFAULT_CORS_ORIGINS.iter().copied());
        for origin in allowed {
            let resp = client
                .request(reqwest::Method::OPTIONS, format!("http://{addr}/probe"))
                .header("Origin", origin)
                .header("Access-Control-Request-Method", "GET")
                .send()
                .await
                .unwrap();
            assert_eq!(
                resp.headers()
                    .get("access-control-allow-origin")
                    .and_then(|v| v.to_str().ok()),
                Some(origin),
                "{origin} must still be allowed"
            );
        }

        handle.abort();
        Ok(())
    }

    /// #562 / whalescale#256 — `PATCH /v1/threads/{id}` accepts the new
    /// fields (allow_shell, trust_mode, auto_approve, model, mode, title,
    /// system_prompt). Each is independently optional; an empty string clears
    /// `title` / `system_prompt` back to None, and a blank `model` restores
    /// the runtime's default.
    #[tokio::test]
    async fn patch_thread_accepts_extended_field_set() -> Result<()> {
        let (addr, _runtime_threads, handle) = spawn_test_server().await?;
        let client = loopback_client();

        let created: serde_json::Value = client
            .post(format!("http://{addr}/v1/threads"))
            .json(&json!({
                "model": "deepseek-v4-flash",
                "mode": "agent"
            }))
            .send()
            .await
            .unwrap()
            .error_for_status()?
            .json()
            .await
            .unwrap();
        let thread_id = created["id"]
            .as_str()
            .context("missing thread id")?
            .to_string();

        // Patch every new field at once.
        let patched: serde_json::Value = client
            .patch(format!("http://{addr}/v1/threads/{thread_id}"))
            .json(&json!({
                "allow_shell": true,
                "trust_mode": true,
                "auto_approve": true,
                "model": "deepseek-v4-pro",
                "mode": "yolo",
                "title": "Whalescale UI test thread",
                "system_prompt": "You are a useful assistant."
            }))
            .send()
            .await
            .unwrap()
            .error_for_status()?
            .json()
            .await
            .unwrap();

        assert_eq!(patched["allow_shell"], true);
        assert_eq!(patched["trust_mode"], true);
        assert_eq!(patched["auto_approve"], true);
        assert_eq!(patched["model"], "deepseek-v4-pro");
        assert_eq!(patched["mode"], "yolo");
        assert_eq!(patched["title"], "Whalescale UI test thread");
        assert_eq!(patched["system_prompt"], "You are a useful assistant.");

        // Empty string clears title back to None.
        let cleared: serde_json::Value = client
            .patch(format!("http://{addr}/v1/threads/{thread_id}"))
            .json(&json!({ "title": "" }))
            .send()
            .await
            .unwrap()
            .error_for_status()?
            .json()
            .await
            .unwrap();
        assert!(
            cleared["title"].is_null() || !cleared.as_object().unwrap().contains_key("title"),
            "empty title must serialize as None: {cleared:?}"
        );

        // Empty patch (no fields) is still rejected.
        let empty = client
            .patch(format!("http://{addr}/v1/threads/{thread_id}"))
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(empty.status(), StatusCode::BAD_REQUEST);

        // A blank model is not refused either: it restores the runtime's
        // default (the desktop's "follow the global setting").
        let cleared_model: serde_json::Value = client
            .patch(format!("http://{addr}/v1/threads/{thread_id}"))
            .json(&json!({ "model": "  " }))
            .send()
            .await
            .unwrap()
            .error_for_status()?
            .json()
            .await
            .unwrap();
        assert_eq!(cleared_model["model"], DEFAULT_TEXT_MODEL);

        handle.abort();
        Ok(())
    }

    /// #563 / whalescale#260 — `archived_only=true` returns archived-only
    /// (no active threads), distinct from `include_archived=true` which
    /// returns both.
    #[tokio::test]
    async fn list_threads_archived_only_filter_matches_only_archived() -> Result<()> {
        let (addr, _runtime_threads, handle) = spawn_test_server().await?;
        let client = loopback_client();

        // Two threads — keep one active, archive the other.
        let active: serde_json::Value = client
            .post(format!("http://{addr}/v1/threads"))
            .json(&json!({}))
            .send()
            .await
            .unwrap()
            .error_for_status()?
            .json()
            .await
            .unwrap();
        let active_id = active["id"].as_str().unwrap().to_string();

        let archived: serde_json::Value = client
            .post(format!("http://{addr}/v1/threads"))
            .json(&json!({}))
            .send()
            .await
            .unwrap()
            .error_for_status()?
            .json()
            .await
            .unwrap();
        let archived_id = archived["id"].as_str().unwrap().to_string();

        client
            .patch(format!("http://{addr}/v1/threads/{archived_id}"))
            .json(&json!({ "archived": true }))
            .send()
            .await
            .unwrap()
            .error_for_status()?;

        // Default (active only) → only the unarchived one.
        let active_list: serde_json::Value = client
            .get(format!("http://{addr}/v1/threads"))
            .send()
            .await
            .unwrap()
            .error_for_status()?
            .json()
            .await
            .unwrap();
        let ids: Vec<&str> = active_list
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["id"].as_str())
            .collect();
        assert!(ids.contains(&active_id.as_str()));
        assert!(!ids.contains(&archived_id.as_str()));

        // archived_only=true → only the archived one.
        let archived_list: serde_json::Value = client
            .get(format!("http://{addr}/v1/threads?archived_only=true"))
            .send()
            .await
            .unwrap()
            .error_for_status()?
            .json()
            .await
            .unwrap();
        let ids: Vec<&str> = archived_list
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["id"].as_str())
            .collect();
        assert_eq!(ids, vec![archived_id.as_str()]);

        // archived_only=true takes precedence over include_archived=true.
        let archived_list: serde_json::Value = client
            .get(format!(
                "http://{addr}/v1/threads?include_archived=true&archived_only=true"
            ))
            .send()
            .await
            .unwrap()
            .error_for_status()?
            .json()
            .await
            .unwrap();
        let ids: Vec<&str> = archived_list
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["id"].as_str())
            .collect();
        assert_eq!(ids, vec![archived_id.as_str()]);

        // Same filter works on the summary endpoint.
        let summary: serde_json::Value = client
            .get(format!(
                "http://{addr}/v1/threads/summary?archived_only=true&limit=10"
            ))
            .send()
            .await
            .unwrap()
            .error_for_status()?
            .json()
            .await
            .unwrap();
        let summary_ids: Vec<&str> = summary
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["id"].as_str())
            .collect();
        assert_eq!(summary_ids, vec![archived_id.as_str()]);

        handle.abort();
        Ok(())
    }

    /// #564 / whalescale#261 — `GET /v1/usage` aggregates per-turn token +
    /// cost data. With no threads the response is well-formed and totals are
    /// zero with empty buckets (never a 404).
    #[tokio::test]
    async fn usage_endpoint_returns_empty_aggregation_for_fresh_store() -> Result<()> {
        let (addr, _runtime_threads, handle) = spawn_test_server().await?;
        let client = loopback_client();

        let body: serde_json::Value = client
            .get(format!("http://{addr}/v1/usage"))
            .send()
            .await
            .unwrap()
            .error_for_status()?
            .json()
            .await
            .unwrap();
        assert_eq!(body["group_by"], "day");
        assert_eq!(body["totals"]["input_tokens"], 0);
        assert_eq!(body["totals"]["output_tokens"], 0);
        assert_eq!(body["totals"]["turns"], 0);
        assert!(
            body["buckets"].as_array().unwrap().is_empty(),
            "buckets must be empty when no turns exist: {body}"
        );

        // group_by query options are validated.
        let bad_group = client
            .get(format!("http://{addr}/v1/usage?group_by=galaxy"))
            .send()
            .await
            .unwrap();
        assert_eq!(bad_group.status(), StatusCode::BAD_REQUEST);

        // Each accepted group_by value succeeds.
        for gb in ["day", "model", "provider", "thread"] {
            let resp = client
                .get(format!("http://{addr}/v1/usage?group_by={gb}"))
                .send()
                .await
                .unwrap();
            assert!(resp.status().is_success(), "group_by={gb} failed: {resp:?}");
        }

        // Bad ISO-8601 timestamp rejected.
        let bad_since = client
            .get(format!("http://{addr}/v1/usage?since=not-a-date"))
            .send()
            .await
            .unwrap();
        assert_eq!(bad_since.status(), StatusCode::BAD_REQUEST);

        // since > until rejected.
        let inverted = client
            .get(format!(
                "http://{addr}/v1/usage?since=2030-01-02T00:00:00Z&until=2030-01-01T00:00:00Z"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(inverted.status(), StatusCode::BAD_REQUEST);

        handle.abort();
        Ok(())
    }

    #[tokio::test]
    async fn models_endpoint_lists_registry() -> Result<()> {
        let (addr, _runtime_threads, handle) = spawn_test_server().await?;
        let client = loopback_client();
        let models: serde_json::Value = client
            .get(format!("http://{addr}/v1/models"))
            .send()
            .await
            .unwrap()
            .error_for_status()?
            .json()
            .await
            .unwrap();
        assert!(
            models.as_array().is_some_and(|a| !a.is_empty()),
            "registry must list at least one model"
        );
        assert!(models[0]["id"].is_string());
        assert!(models[0]["provider"].is_string());
        assert!(
            models
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["default"] == serde_json::json!(true)),
            "exactly-one default is not asserted, but at least the effective default must be flagged"
        );

        handle.abort();
        Ok(())
    }

    #[tokio::test]
    async fn runtime_info_reports_bind_state() -> Result<()> {
        let (addr, _runtime_threads, handle) = spawn_test_server().await?;
        let client = loopback_client();
        let info: serde_json::Value = client
            .get(format!("http://{addr}/v1/runtime/info"))
            .send()
            .await
            .unwrap()
            .error_for_status()?
            .json()
            .await
            .unwrap();
        assert_eq!(info["bind_host"], "127.0.0.1");
        assert_eq!(info["auth_required"], false);
        assert!(info["version"].is_string());
        // The desktop brand badge reads `commit`: the key is always present
        // (null only when the build resolved no SHA).
        assert!(info.get("commit").is_some(), "commit key present: {info}");

        handle.abort();
        Ok(())
    }

    #[tokio::test]
    async fn mobile_page_is_available_only_when_enabled() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().to_path_buf();
        let sessions_dir = root.join("sessions");
        let (addr, _runtime_threads, handle) = spawn_test_server_with_root_token_and_mobile(
            root.clone(),
            sessions_dir.clone(),
            None,
            false,
        )
        .await?;
        let client = loopback_client();
        let disabled = client
            .get(format!("http://{addr}/mobile"))
            .send()
            .await
            .unwrap();
        assert_eq!(disabled.status(), StatusCode::NOT_FOUND);
        handle.abort();

        let (addr, _runtime_threads, handle) =
            spawn_test_server_with_root_token_and_mobile(root, sessions_dir, None, true).await?;
        let enabled = client
            .get(format!("http://{addr}/mobile"))
            .send()
            .await
            .unwrap()
            .error_for_status()?;
        let html = enabled.text().await.unwrap();
        assert!(html.contains("CodeSmith Mobile"));
        assert!(html.contains("/v1/approvals/"));

        handle.abort();
        Ok(())
    }

    #[tokio::test]
    async fn mobile_page_requires_runtime_token_when_auth_enabled() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().to_path_buf();
        let sessions_dir = root.join("sessions");
        let token = "abc ABC+/?:=&%".to_string();
        let (addr, _runtime_threads, handle) = spawn_test_server_with_root_token_and_mobile(
            root,
            sessions_dir,
            Some(token.clone()),
            true,
        )
        .await?;
        let client = loopback_client();

        let unauthorized = client
            .get(format!("http://{addr}/mobile"))
            .send()
            .await
            .unwrap();
        assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);

        let encoded = url_query_component(&token);
        let query = client
            .get(format!("http://{addr}/mobile?token={encoded}"))
            .send()
            .await
            .unwrap()
            .error_for_status()?;
        assert!(query.text().await.unwrap().contains("CodeSmith Mobile"));

        let bearer = client
            .get(format!("http://{addr}/mobile"))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap()
            .error_for_status()?;
        assert!(bearer.text().await.unwrap().contains("CodeSmith Mobile"));

        handle.abort();
        Ok(())
    }

    #[tokio::test]
    async fn mobile_insecure_mode_allows_page_and_v1_routes_without_token() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().to_path_buf();
        let sessions_dir = root.join("sessions");
        let (addr, _runtime_threads, handle) =
            spawn_test_server_with_root_token_and_mobile(root, sessions_dir, None, true).await?;
        let client = loopback_client();

        let page = client
            .get(format!("http://{addr}/mobile"))
            .send()
            .await
            .unwrap()
            .error_for_status()?;
        assert!(page.text().await.unwrap().contains("CodeSmith Mobile"));

        let summary = client
            .get(format!("http://{addr}/v1/threads/summary"))
            .send()
            .await
            .unwrap()
            .error_for_status()?;
        assert_eq!(summary.status(), StatusCode::OK);

        handle.abort();
        Ok(())
    }

    #[tokio::test]
    async fn decide_approval_404s_when_nothing_pending() -> Result<()> {
        let (addr, _runtime_threads, handle) = spawn_test_server().await?;
        let client = loopback_client();
        let resp = client
            .post(format!("http://{addr}/v1/approvals/no_such_id"))
            .json(&json!({ "decision": "allow" }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);

        handle.abort();
        Ok(())
    }

    #[tokio::test]
    async fn decide_approval_400s_on_bad_decision() -> Result<()> {
        let (addr, _runtime_threads, handle) = spawn_test_server().await?;
        let client = loopback_client();
        let resp = client
            .post(format!("http://{addr}/v1/approvals/whatever"))
            .json(&json!({ "decision": "yolo" }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        handle.abort();
        Ok(())
    }

    #[tokio::test]
    async fn decide_approval_delivers_to_runtime() -> Result<()> {
        let (addr, runtime_threads, handle) = spawn_test_server().await?;
        let client = loopback_client();
        let rx = runtime_threads.register_pending_approval_for_test("ext_id");

        let resp = client
            .post(format!("http://{addr}/v1/approvals/ext_id"))
            .json(&json!({ "decision": "allow", "remember": false }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["ok"], true);
        assert_eq!(body["decision"], "allow");
        assert_eq!(body["delivered"], true);

        let received = tokio::time::timeout(Duration::from_secs(1), rx)
            .await
            .unwrap()?;
        assert_eq!(
            received,
            ExternalApprovalDecision::Allow { remember: false }
        );

        handle.abort();
        Ok(())
    }

    #[tokio::test]
    async fn skills_endpoint_includes_enabled_field() -> Result<()> {
        let (addr, _runtime_threads, handle) = spawn_test_server().await?;
        let client = loopback_client();
        let body: serde_json::Value = client
            .get(format!("http://{addr}/v1/skills"))
            .send()
            .await
            .unwrap()
            .error_for_status()?
            .json()
            .await
            .unwrap();
        if let Some(skills) = body["skills"].as_array() {
            for skill in skills {
                assert!(skill.get("enabled").is_some());
            }
        }

        handle.abort();
        Ok(())
    }

    #[tokio::test]
    async fn skill_toggle_endpoint_404s_for_unknown_skill() -> Result<()> {
        let (addr, _runtime_threads, handle) = spawn_test_server().await?;
        let client = loopback_client();
        let resp = client
            .post(format!("http://{addr}/v1/skills/no-such-skill"))
            .json(&json!({ "enabled": false }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);

        handle.abort();
        Ok(())
    }

    #[test]
    fn resolve_skills_dir_finds_workspace_local_agents_skills() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let workspace = tmp.path();
        let local_skills = workspace.join(".agents").join("skills");
        fs::create_dir_all(&local_skills).expect("create skills dir");

        let config = Config::default();
        let resolved = resolve_skills_dir(&config, workspace);

        let expected = fs::canonicalize(&local_skills).expect("canonical local skills");
        assert_eq!(resolved, expected);
    }

    #[test]
    fn resolve_skills_dir_finds_workspace_local_skills_fallback() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let workspace = tmp.path();
        let local_skills = workspace.join("skills");
        fs::create_dir_all(&local_skills).expect("create skills dir");

        let config = Config::default();
        let resolved = resolve_skills_dir(&config, workspace);

        let expected = fs::canonicalize(&local_skills).expect("canonical local skills");
        assert_eq!(resolved, expected);
    }

    #[test]
    fn skills_search_directories_includes_custom_skills_dir() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let workspace = tmp.path().join("workspace");
        let custom_skills = tmp.path().join("custom-skills");
        fs::create_dir_all(&workspace).expect("create workspace");
        fs::create_dir_all(&custom_skills).expect("create custom skills");

        let directories = skills_search_directories(&workspace, &custom_skills);

        assert!(
            directories.iter().any(|dir| dir == &custom_skills),
            "custom skills_dir must be reported when discovery searches it"
        );
        let message = format_skill_search_paths(&directories);
        assert!(message.contains("custom-skills"));
    }

    #[test]
    fn skill_entry_is_bundled_requires_configured_bundle_path() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let bundled_skills_dir = tmp.path().join("bundled-skills");
        let bundled_skill_path = bundled_skills_dir.join("delegate").join("SKILL.md");
        let override_skill_path = tmp
            .path()
            .join("workspace")
            .join(".agents")
            .join("skills")
            .join("delegate")
            .join("SKILL.md");
        fs::create_dir_all(bundled_skill_path.parent().expect("bundled parent"))
            .expect("create bundled skill dir");
        fs::create_dir_all(override_skill_path.parent().expect("override parent"))
            .expect("create override skill dir");
        fs::write(
            &bundled_skill_path,
            "---\nname: delegate\ndescription: bundled\n---\n",
        )
        .expect("write bundled skill");
        fs::write(
            &override_skill_path,
            "---\nname: delegate\ndescription: override\n---\n",
        )
        .expect("write override skill");

        let mut bundled_skill = codesmith_agent_runtime::skills::Skill::with_defaults(
            "delegate".to_string(),
            String::new(),
            String::new(),
        );
        bundled_skill.path = bundled_skill_path;
        let mut override_skill = codesmith_agent_runtime::skills::Skill::with_defaults(
            "delegate".to_string(),
            String::new(),
            String::new(),
        );
        override_skill.path = override_skill_path;

        assert!(skill_entry_is_bundled(&bundled_skill, &bundled_skills_dir));
        assert!(!skill_entry_is_bundled(
            &override_skill,
            &bundled_skills_dir
        ));
    }

    /// A `skills` symlink that points outside the workspace must NOT be
    /// returned as the resolved skills directory. Containment check ensures
    /// the canonicalized candidate stays under the canonicalized workspace
    /// root, so a malicious or misconfigured symlink can't promote
    /// `/etc` (or any other path) into the skills loader.
    #[cfg(unix)]
    #[test]
    fn resolve_skills_dir_rejects_symlink_escaping_workspace() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let workspace_root = tmp.path().join("workspace");
        let escape_target = tmp.path().join("escape_target");
        fs::create_dir_all(&workspace_root).expect("create workspace");
        fs::create_dir_all(&escape_target).expect("create escape target");

        let dotagents = workspace_root.join(".agents");
        fs::create_dir_all(&dotagents).expect("create .agents");
        let bad_link = dotagents.join("skills");
        std::os::unix::fs::symlink(&escape_target, &bad_link).expect("symlink");

        let config = Config::default();
        let resolved = resolve_skills_dir(&config, &workspace_root);

        let canon_escape = fs::canonicalize(&escape_target).expect("canon escape");
        assert_ne!(
            resolved, canon_escape,
            "symlink escaping workspace must not be resolved as skills dir"
        );
        assert_eq!(
            resolved,
            config.skills_dir(),
            "with no valid in-workspace skills dir, resolution should fall back to config"
        );
    }

    // ── Pure helpers (function-coverage slice, no server bind) ─────────────

    #[test]
    fn runtime_api_options_defaults() {
        let options = RuntimeApiOptions::default();
        assert_eq!(options.host, "127.0.0.1");
        assert_eq!(options.port, 7878);
        assert_eq!(options.workers, 2);
        assert!(options.cors_origins.is_empty());
        assert_eq!(options.auth_token, None);
        assert!(!options.insecure_no_auth);
        assert!(!options.mobile);
        assert!(!options.show_qr);
    }

    #[test]
    fn parse_bind_addr_handles_ips_brackets_and_rejects_hostnames() {
        let v4 = parse_bind_addr("127.0.0.1", 8080).expect("ipv4");
        assert_eq!(v4.ip().to_string(), "127.0.0.1");
        assert_eq!(v4.port(), 8080);

        let bare_v6 = parse_bind_addr("::1", 8787).expect("bare ipv6");
        assert_eq!(bare_v6.ip().to_string(), "::1");

        let bracketed = parse_bind_addr("[::1]", 8787).expect("bracketed ipv6");
        assert_eq!(bracketed.ip().to_string(), "::1");

        assert_eq!(parse_bind_addr("localhost", 8080), None);
        assert_eq!(parse_bind_addr("", 8080), None);
    }

    #[test]
    fn bracketed_host_port_brackets_only_bare_ipv6() {
        assert_eq!(bracketed_host_port("::1", 7878), "[::1]:7878");
        assert_eq!(bracketed_host_port("[::1]", 7878), "[::1]:7878");
        assert_eq!(bracketed_host_port("127.0.0.1", 7878), "127.0.0.1:7878");
    }

    #[test]
    fn truncate_text_appends_ellipsis_only_beyond_the_limit() {
        assert_eq!(truncate_text("abcd", 4), "abcd");
        assert_eq!(truncate_text("abc", 4), "abc");
        assert_eq!(truncate_text("abcde", 4), "a...");
        assert_eq!(truncate_text("ééééé", 3), "..."); // 3-3=0 chars kept
    }

    #[test]
    fn error_mappers_classify_status_codes() {
        assert_eq!(
            map_task_err(anyhow!("task 42 not found")).status,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            map_task_err(anyhow!("bad payload")).status,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            map_thread_err(anyhow!("thread already has an active turn")).status,
            StatusCode::CONFLICT
        );
        assert_eq!(
            map_automation_err(anyhow!("Failed to read automation x")).status,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            ApiError::internal("boom").status,
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }

    #[test]
    fn map_session_store_err_classifies_io_error_kinds() {
        let not_found = anyhow::Error::new(std::io::Error::from(std::io::ErrorKind::NotFound));
        assert_eq!(
            map_session_store_err("s1", &not_found, "read").status,
            StatusCode::NOT_FOUND
        );

        // Wrapped io error: classification walks the error chain.
        let wrapped = not_found.context("reading session store directory");
        assert_eq!(
            map_session_store_err("s2", &wrapped, "read").status,
            StatusCode::NOT_FOUND
        );

        let bad_data = anyhow::Error::new(std::io::Error::from(std::io::ErrorKind::InvalidData));
        assert_eq!(
            map_session_store_err("s3", &bad_data, "parse").status,
            StatusCode::BAD_REQUEST
        );

        let bad_input = anyhow::Error::new(std::io::Error::from(std::io::ErrorKind::InvalidInput));
        assert_eq!(
            map_session_store_err("s4", &bad_input, "open").status,
            StatusCode::BAD_REQUEST
        );

        let other = anyhow::Error::new(std::io::Error::other("disk on fire"));
        assert_eq!(
            map_session_store_err("s5", &other, "read").status,
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }

    #[test]
    fn load_mcp_config_or_default_accepts_missing_and_empty_configs() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = load_mcp_config_or_default(&tmp.path().join("nope.json"));
        assert!(missing.is_ok(), "missing MCP config resolves to default");

        let empty = tmp.path().join("mcp.json");
        fs::write(&empty, "{}").unwrap();
        let config = load_mcp_config_or_default(&empty).expect("empty object parses");
        assert!(config.servers.is_empty());
    }

    #[test]
    fn request_has_runtime_token_accepts_both_header_forms() {
        let expected = "sekrit";
        let bearer = Request::builder()
            .header(header::AUTHORIZATION, "Bearer sekrit")
            .body(axum::body::Body::empty())
            .expect("request");
        assert!(request_has_runtime_token(&bearer, expected));

        let custom = Request::builder()
            .header("x-codesmith-runtime-token", "sekrit")
            .body(axum::body::Body::empty())
            .expect("request");
        assert!(request_has_runtime_token(&custom, expected));

        let wrong = Request::builder()
            .header(header::AUTHORIZATION, "Bearer nope")
            .body(axum::body::Body::empty())
            .expect("request");
        assert!(!request_has_runtime_token(&wrong, expected));

        let bare = Request::builder()
            .body(axum::body::Body::empty())
            .expect("request");
        assert!(!request_has_runtime_token(&bare, expected));
    }

    #[test]
    fn parse_sse_frame_helper_parses_event_and_data() {
        let (event, payload) =
            parse_sse_frame("event: turn.completed\ndata: {\"a\":1}").expect("frame");
        assert_eq!(event, "turn.completed");
        assert_eq!(payload, json!({ "a": 1 }));

        // Multi-line data joins with newlines before parsing.
        let (_, joined) = parse_sse_frame("event: x\ndata: {\"a\":\ndata: 1}").expect("frame");
        assert_eq!(joined, json!({ "a": 1 }));

        // No data lines parse to an empty object.
        let (_, empty) = parse_sse_frame("event: x").expect("frame");
        assert_eq!(empty, json!({}));

        assert!(parse_sse_frame("data: {}").is_err(), "missing event field");
        assert!(
            parse_sse_frame("event: x\ndata: not-json").is_err(),
            "invalid data payload"
        );
    }

    /// `None` is a legitimate answer (no default route, no socket
    /// permission); an answer must be an address a client can be sent to.
    #[test]
    fn detect_lan_ip_never_answers_the_wildcard_address() {
        // UDP connect only selects the outbound interface; no packet leaves.
        if let Some(ip) = detect_lan_ip() {
            let ip: std::net::Ipv4Addr = ip
                .parse()
                .unwrap_or_else(|_| panic!("detect_lan_ip answered {ip:?}, not an IPv4 address"));
            assert_ne!(
                ip,
                std::net::Ipv4Addr::UNSPECIFIED,
                "the LAN URL would print 0.0.0.0"
            );
        }
    }

    /// Smoke only. The function prints, and a test cannot read `println!`
    /// output back without a production-side extraction, so the rendered
    /// lines are NOT asserted: this shows the loopback, token and QR paths
    /// return, no more.
    #[test]
    fn print_mobile_urls_smoke_tests_loopback_token_and_qr_branches() {
        let addr: SocketAddr = "127.0.0.1:8787".parse().unwrap();
        print_mobile_urls(addr, Some("tok en+"), true, false);
        print_mobile_urls(addr, Some("tok"), true, true);
        print_mobile_urls(addr, None, false, false);
    }

    fn compat_record(event: &str, payload: Value) -> RuntimeEventRecord {
        RuntimeEventRecord {
            schema_version: 1,
            seq: 1,
            timestamp: Utc::now(),
            thread_id: "thr".to_string(),
            turn_id: Some("turn".to_string()),
            item_id: None,
            event: event.to_string(),
            payload,
        }
    }

    /// `/v1/stream` follows the turn through a lagging receiver: more than
    /// a channel's worth of events while unpolled is reported, and the turn
    /// is still followed — it used to end the stream with `error` + `done`
    /// while the turn ran on.
    #[tokio::test]
    async fn turn_stream_follows_a_lagging_receiver() -> Result<()> {
        use tokio::sync::broadcast;

        let (tx, live) = broadcast::channel::<RuntimeEventRecord>(2);
        // A kind the compat mapper drops: only the lag notice and the
        // completion below reach the stream.
        for seq in 0..5 {
            let mut record = compat_record(
                "item.delta",
                json!({ "kind": "context_compaction", "delta": "x" }),
            );
            record.seq = seq;
            let _ = tx.send(record);
        }
        let followed = follow_turn_events(live, "thr".to_string(), "turn".to_string(), 0);
        let mut followed = std::pin::pin!(followed);
        let first = followed
            .next()
            .await
            .expect("a lag notice")
            .expect("infallible");
        assert!(format!("{first:?}").contains("lagged"), "{first:?}");

        // A later seq than everything the receiver kept: the dedup below
        // drops anything at or before the last delivered seq.
        let mut completed = compat_record(
            "turn.completed",
            json!({ "turn": { "status": "completed" } }),
        );
        completed.seq = 9;
        let _ = tx.send(completed);
        let mut rest = Vec::new();
        while let Some(event) = followed.next().await {
            let event = event.expect("infallible");
            let rendered = format!("{event:?}");
            assert!(!rendered.contains("\"error\""), "{rendered}");
            rest.push(rendered);
        }
        // Sending it drops one of the two events the small ring still held:
        // that lag is reported too, then the completion ends the stream.
        assert_eq!(
            rest.iter()
                .filter(|event| event.contains("turn.completed"))
                .count(),
            1,
            "exactly one completion: {rest:?}"
        );
        assert!(
            rest.iter()
                .all(|event| event.contains("lagged") || event.contains("turn.completed")),
            "{rest:?}"
        );
        Ok(())
    }

    #[test]
    fn map_compat_stream_event_covers_remaining_event_arms() {
        // tool_call delta → tool.progress with the delta output.
        let tool_delta = compat_record(
            "item.delta",
            json!({ "kind": "tool_call", "delta": "running" }),
        );
        assert!(map_compat_stream_event(&tool_delta).is_some());

        // Other delta kinds map to nothing.
        assert!(
            map_compat_stream_event(&compat_record(
                "item.delta",
                json!({ "kind": "context_compaction", "delta": "x" })
            ))
            .is_none()
        );

        // item.started without a tool payload maps to nothing.
        assert!(map_compat_stream_event(&compat_record("item.started", json!({}))).is_none());

        // status item with detail → status message.
        let status = compat_record(
            "item.completed",
            json!({ "item": { "kind": "status", "detail": "working" } }),
        );
        assert!(map_compat_stream_event(&status).is_some());

        // status item without detail falls back to the summary.
        let status_summary = compat_record(
            "item.completed",
            json!({ "item": { "kind": "status", "summary": "summarized" } }),
        );
        assert!(map_compat_stream_event(&status_summary).is_some());

        // error item with detail and with summary fallback.
        assert!(
            map_compat_stream_event(&compat_record(
                "item.failed",
                json!({ "item": { "kind": "error", "detail": "boom" } })
            ))
            .is_some()
        );
        assert!(
            map_compat_stream_event(&compat_record(
                "item.failed",
                json!({ "item": { "kind": "error", "summary": "soft boom" } })
            ))
            .is_some()
        );

        // command_execution item without detail uses the summary (the
        // unwrap_or_else fallback in the tool.completed arm).
        let summary_only = compat_record(
            "item.completed",
            json!({ "item": { "kind": "command_execution", "summary": "ls" } }),
        );
        assert!(map_compat_stream_event(&summary_only).is_some());

        // Unmapped item kinds inside completed map to nothing.
        assert!(
            map_compat_stream_event(&compat_record(
                "item.completed",
                json!({ "item": { "kind": "note" } })
            ))
            .is_none()
        );

        // Approval / sandbox events pass the payload through.
        for event in [
            "approval.required",
            "approval.decided",
            "approval.timeout",
            "sandbox.denied",
        ] {
            assert!(
                map_compat_stream_event(&compat_record(event, json!({ "x": 1 }))).is_some(),
                "{event} must map"
            );
        }

        // turn.completed extracts the nested usage object.
        let completed = compat_record(
            "turn.completed",
            json!({ "turn": { "usage": { "input_tokens": 4 } } }),
        );
        assert!(map_compat_stream_event(&completed).is_some());
        // turn.completed without a turn payload still maps (null usage).
        assert!(map_compat_stream_event(&compat_record("turn.completed", json!({}))).is_some());

        // Unknown event names map to nothing.
        assert!(map_compat_stream_event(&compat_record("who.knows", json!({}))).is_none());
    }

    // ── Handlers called directly with constructed state (no bind) ─────────

    /// A RuntimeApiState over a tempdir root — the same construction the
    /// bind-based harness uses, minus the listener.
    async fn direct_state(root: PathBuf, sessions_dir: PathBuf) -> Result<RuntimeApiState> {
        fs::create_dir_all(&sessions_dir)?;
        let manager = TaskManager::start_with_executor(
            TaskManagerConfig {
                data_dir: root.join("tasks"),
                worker_count: 1,
                default_workspace: root.clone(),
                default_model: DEFAULT_TEXT_MODEL.to_string(),
                default_mode: "agent".to_string(),
                trust_mode: false,
                max_subagents: 2,
            },
            Arc::new(MockExecutor),
        )
        .await
        .unwrap();
        let mut config = Config::default();
        config.capacity = Some(crate::config::CapacityConfig {
            enabled: Some(false),
            low_risk_max: None,
            medium_risk_max: None,
            severe_min_slack: None,
            severe_violation_ratio: None,
            refresh_cooldown_turns: None,
            replan_cooldown_turns: None,
            max_replay_per_turn: None,
            min_turns_before_guardrail: None,
            profile_window: None,
            deepseek_v3_2_chat_prior: None,
            deepseek_v3_2_reasoner_prior: None,
            deepseek_v4_pro_prior: None,
            deepseek_v4_flash_prior: None,
            fallback_default_prior: None,
        });
        let sessions = std::sync::Arc::new(codesmith_session::store::FileSessionStore::new(
            sessions_dir,
        )?);
        let runtime_threads: SharedRuntimeThreadManager = Arc::new(
            RuntimeThreadManager::open(
                config.clone(),
                root.clone(),
                isolated_manager_config(&root),
            )?
            .with_session_store(sessions.clone()),
        );
        runtime_threads.attach_task_manager(manager.clone());
        let automations = Arc::new(Mutex::new(AutomationManager::open(
            root.join("automations"),
        )?));
        runtime_threads.attach_automation_manager(automations.clone());

        Ok(RuntimeApiState {
            config,
            state_store: None,
            workspace: root.clone(),
            task_manager: manager,
            runtime_threads,
            cors_origins: Vec::new(),
            sessions,
            mcp_config_path: root.join("mcp.json"),
            automations,
            runtime_token: None,
            skill_state: Arc::new(Mutex::new(
                SkillStateStore::load_from(root.join("skills_state.toml")).unwrap_or_default(),
            )),
            auth_required: false,
            bind_host: "127.0.0.1".to_string(),
            bind_port: 7878,
            mobile_enabled: false,
        })
    }

    fn root() -> PathBuf {
        std::env::temp_dir().join(format!("codesmith-runtime-api-direct-{}", Uuid::new_v4()))
    }

    /// With `CODESMITH_RUNTIME_DIR` exported, the harnesses still keep their
    /// thread store under the test's own root.
    #[test]
    fn harness_thread_store_ignores_the_runtime_dir_override() {
        use codesmith_agent_runtime::test_support::{EnvVarGuard, lock_test_env};

        let _env_lock = lock_test_env();
        let elsewhere = tempfile::tempdir().unwrap();
        let _override = EnvVarGuard::set("CODESMITH_RUNTIME_DIR", elsewhere.path());
        let root = root();

        // The production constructor follows the override...
        assert_eq!(
            RuntimeThreadManagerConfig::from_task_data_dir(root.join("runtime")).data_dir,
            elsewhere.path()
        );
        // ...and the harness does not.
        assert_eq!(
            isolated_manager_config(&root).data_dir,
            root.join("runtime")
        );
    }

    #[tokio::test]
    async fn health_and_runtime_info_handlers_answer_directly() {
        let health_json = health().await;
        assert_eq!(health_json.status, "ok");
        assert_eq!(health_json.service, "deepseek-runtime-api");

        let root = root();
        let state = direct_state(root.clone(), root.join("sessions"))
            .await
            .expect("state");
        let info = runtime_info(State(state)).await;
        assert_eq!(info.bind_host, "127.0.0.1");
        assert_eq!(info.port, 7878);
        assert!(!info.auth_required);
    }

    #[tokio::test]
    async fn read_only_handlers_serve_an_empty_store() -> Result<()> {
        // A scoped home, never the real one: unguarded, skills discovery
        // reads `~/.codesmith/skills`.
        let _env = codesmith_agent_runtime::test_support::HermeticEnv::new();
        // Discovery also walks `~/.agents/skills` and `~/.claude/skills`
        // through `dirs::home_dir`, which `CODESMITH_HOME` does not cover.
        let home = tempfile::tempdir().unwrap();
        let _home_guard =
            codesmith_agent_runtime::test_support::EnvVarGuard::set("HOME", home.path());
        let root = root();
        let state = direct_state(root.clone(), root.join("sessions"))
            .await
            .unwrap();

        // Sessions list + missing detail.
        let sessions = list_sessions(
            State(state.clone()),
            Query(SessionsQuery {
                limit: Some(10),
                search: None,
            }),
        )
        .await
        .unwrap();
        assert!(sessions.sessions.is_empty());
        let missing = get_session(State(state.clone()), Path("nope".to_string())).await;
        assert_eq!(
            missing.expect_err("missing session").status,
            StatusCode::NOT_FOUND
        );

        // Threads: create, list, summary, detail.
        let created = create_thread(
            State(state.clone()),
            Json(serde_json::from_value(json!({}))?),
        )
        .await
        .unwrap();
        assert_eq!(created.1.model, DEFAULT_TEXT_MODEL);
        let thread_id = created.1.id.clone();

        let threads = list_threads(
            State(state.clone()),
            Query(ThreadsQuery {
                limit: Some(50),
                include_archived: Some(true),
                archived_only: None,
            }),
        )
        .await
        .unwrap();
        assert_eq!(threads.0.len(), 1);

        let summary = list_threads_summary(
            State(state.clone()),
            Query(ThreadSummaryQuery {
                limit: Some(50),
                search: Some("zzz-no-match".to_string()),
                include_archived: None,
                archived_only: Some(false),
            }),
        )
        .await
        .unwrap();
        assert!(summary.0.is_empty());

        let detail = get_thread(State(state.clone()), Path(thread_id.clone()))
            .await
            .unwrap();
        assert_eq!(detail.0.thread.id, thread_id);

        // Sub-agent catalog is read-only and empty for a fresh thread.
        let catalog = list_subagent_catalog(State(state.clone()), Path(thread_id.clone()))
            .await
            .unwrap();
        assert!(catalog.0.is_empty());

        // Skills: empty registry, unknown skill toggle → 404.
        let skills = list_skills(State(state.clone())).await.unwrap();
        // `install_system_skills` puts the bundle in the skills dir at CLI
        // startup; this state was built without it, so the store is empty.
        assert!(skills.skills.is_empty(), "a fresh store lists no skills");
        let toggle = set_skill_enabled(
            State(state.clone()),
            Path("nope-skill".to_string()),
            Json(SetSkillEnabledRequest { enabled: true }),
        )
        .await;
        assert_eq!(
            toggle.expect_err("unknown skill").status,
            StatusCode::NOT_FOUND
        );

        // MCP endpoints over a missing config: default, zero servers/tools.
        let servers = list_mcp_servers(State(state.clone())).await.unwrap();
        assert!(servers.servers.is_empty());
        let tools = list_mcp_tools(State(state.clone()), Query(McpToolsQuery { server: None }))
            .await
            .unwrap();
        assert!(tools.tools.is_empty());

        // Usage aggregation across every group_by, plus validation errors.
        for group in ["day", "model", "provider", "thread"] {
            let usage = get_usage(
                State(state.clone()),
                Query(UsageQuery {
                    since: Some("2026-01-01T00:00:00Z".to_string()),
                    until: Some("2026-01-02T00:00:00Z".to_string()),
                    group_by: Some(group.to_string()),
                }),
            )
            .await
            .unwrap();
            assert!(usage.0.is_object());
        }
        let bad_group = get_usage(
            State(state.clone()),
            Query(UsageQuery {
                since: None,
                until: None,
                group_by: Some("bogus".to_string()),
            }),
        )
        .await;
        assert_eq!(
            bad_group.expect_err("bad group_by").status,
            StatusCode::BAD_REQUEST
        );
        let bad_since = get_usage(
            State(state.clone()),
            Query(UsageQuery {
                since: Some("not-a-date".to_string()),
                until: None,
                group_by: None,
            }),
        )
        .await;
        assert_eq!(
            bad_since.expect_err("bad since").status,
            StatusCode::BAD_REQUEST
        );
        let inverted = get_usage(
            State(state.clone()),
            Query(UsageQuery {
                since: Some("2026-01-02T00:00:00Z".to_string()),
                until: Some("2026-01-01T00:00:00Z".to_string()),
                group_by: None,
            }),
        )
        .await;
        assert_eq!(
            inverted.expect_err("since > until").status,
            StatusCode::BAD_REQUEST
        );

        // Tasks: empty prompt refused, list empty, unknown task 404.
        let empty_task = create_task(
            State(state.clone()),
            Json(serde_json::from_value(json!({ "prompt": "  " }))?),
        )
        .await;
        assert_eq!(
            empty_task.expect_err("empty prompt").status,
            StatusCode::BAD_REQUEST
        );
        let tasks = list_tasks(State(state.clone()), Query(TasksQuery { limit: None }))
            .await
            .unwrap();
        assert!(tasks.tasks.is_empty());
        let missing_task = get_task(State(state.clone()), Path("t-nope".to_string())).await;
        assert_eq!(
            missing_task.expect_err("missing task").status,
            StatusCode::NOT_FOUND
        );

        // Workspace status over a non-git tempdir.
        let status = workspace_status(State(state.clone())).await.unwrap();
        assert!(!status.git_repo);
        assert_eq!(status.workspace, root);

        Ok(())
    }

    #[tokio::test]
    async fn mutation_handlers_reject_unknown_ids_with_mapped_errors() -> Result<()> {
        let root = root();
        let state = direct_state(root.clone(), root.join("sessions"))
            .await
            .unwrap();

        // Sub-agent input extraction: text, message, and content-array forms
        // all yield text; none of it delivers to a bogus child.
        for body in [
            json!({ "text": "hi" }),
            json!({ "message": "hi" }),
            json!({ "content": [ { "type": "text", "text": "a" }, { "type": "x" } ] }),
        ] {
            let err = send_subagent_input(
                State(state.clone()),
                Path("child-nope".to_string()),
                Json(body),
            )
            .await
            .expect_err("unknown child");
            assert_eq!(err.status, StatusCode::NOT_FOUND);
        }
        let no_text = send_subagent_input(
            State(state.clone()),
            Path("child-nope".to_string()),
            Json(json!({ "text": "   " })),
        )
        .await;
        assert_eq!(
            no_text.expect_err("blank text").status,
            StatusCode::BAD_REQUEST
        );

        // Cancelling an absent/terminal child is an accepted no-op.
        let cancelled = cancel_subagent(State(state.clone()), Path("child-nope".to_string()))
            .await
            .unwrap();
        assert_eq!(cancelled.0["accepted"], json!(true));

        // User-input delivery to an unknown thread maps to an error.
        let input = submit_user_input(
            State(state.clone()),
            Path(("thread-nope".to_string(), "input-nope".to_string())),
            Json(SubmitUserInputBody { answers: vec![] }),
        )
        .await;
        assert!(input.is_err());

        // Queue mutations on unknown threads map to errors.
        let enqueue = enqueue_thread_item(
            State(state.clone()),
            Path("thread-nope".to_string()),
            Json(serde_json::from_value(json!({ "prompt": "hi" }))?),
        )
        .await;
        assert_eq!(
            enqueue.expect_err("unknown thread").status,
            StatusCode::NOT_FOUND
        );
        let edit = edit_thread_queue_item(
            State(state.clone()),
            Path(("thread-nope".to_string(), "item-nope".to_string())),
            Json(serde_json::from_value(json!({ "prompt": "hi" }))?),
        )
        .await;
        assert!(edit.is_err());
        let remove = remove_thread_queue_item(
            State(state.clone()),
            Path(("thread-nope".to_string(), "item-nope".to_string())),
        )
        .await;
        assert!(remove.is_err());
        let steer = steer_thread_queue_item(
            State(state.clone()),
            Path(("thread-nope".to_string(), "item-nope".to_string())),
        )
        .await;
        assert!(steer.is_err());

        Ok(())
    }

    #[tokio::test]
    async fn automation_handlers_list_create_and_read() -> Result<()> {
        let root = root();
        let state = direct_state(root.clone(), root.join("sessions"))
            .await
            .unwrap();

        let listed = list_automations(State(state.clone())).await.unwrap();
        assert!(listed.0.is_empty());

        let create_req: CreateAutomationRequest = serde_json::from_value(json!({
            "name": "nightly",
            "prompt": "run the checks",
            "rrule": "FREQ=HOURLY;INTERVAL=24",
        }))?;
        let created = create_automation(State(state.clone()), Json(create_req))
            .await
            .unwrap();
        let id = created.1.id.clone();
        assert_eq!(created.1.name, "nightly");

        let listed = list_automations(State(state.clone())).await.unwrap();
        assert_eq!(listed.0.len(), 1);

        let fetched = get_automation(State(state.clone()), Path(id.clone()))
            .await
            .unwrap();
        assert_eq!(fetched.0.id, id);
        let missing = get_automation(State(state.clone()), Path("nope".to_string())).await;
        assert!(missing.is_err());

        Ok(())
    }
}
