//! Long-lived Python REPL runtime.
//!
//! One Python subprocess lives for the duration of an RLM turn (or an
//! inline `repl` block sequence in the agent loop). Code blocks are sent
//! over stdin framed by `__RLM_RUN__`/`__RLM_END__` sentinels; the bootstrap
//! `exec()`s them into the same global namespace so variables, imports,
//! and even open file handles persist naturally across rounds.
//!
//! Sub-LLM helpers (`sub_query`, `sub_query_batch`, `sub_rlm`, plus legacy
//! `llm_query`, `llm_query_batched`, `rlm_query`, `rlm_query_batched`) are
//! wired through a stdin/stdout RPC protocol:
//! Python emits `__RLM_REQ_<sid>__::{json}` on stdout, Rust dispatches the
//! request and writes `__RLM_RESP_<sid>__::{json}` back on stdin. No HTTP
//! sidecar, no temp ports — the same pipes carry both control and data.
//!
//! The session id (`<sid>`) is a UUID generated per spawn, so user output
//! that happens to contain "REQ" or "FINAL" can't be confused with control
//! messages.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout};
use uuid::Uuid;

use crate::dependencies::ExternalTool;
use codesmith_sandbox::child_env;

// ---------------------------------------------------------------------------
// Public types
// ---------------------------------------------------------------------------

/// Result of executing one code block.
#[derive(Debug, Clone)]
pub struct ReplRound {
    /// Stdout shown to the model as metadata next round.
    pub stdout: String,
    /// Full stdout (with sentinels stripped, but otherwise raw).
    pub full_stdout: String,
    /// Stderr from this round (if any).
    pub stderr: String,
    /// `True` if the user code raised an unhandled Python exception.
    pub has_error: bool,
    /// Captured `finalize(value, confidence=...)` payload, if any.
    pub final_value: Option<String>,
    /// Captured final value before string fallback. Structured `finalize`
    /// payloads use this so `handle_read` can expose JSON instead of a Python
    /// repr string.
    pub final_json: Option<Value>,
    /// Optional confidence supplied to `finalize(...)`.
    pub final_confidence: Option<Value>,
    /// Number of `sub_query`/`sub_rlm` RPCs the round issued.
    pub rpc_count: u32,
    /// Wall-clock duration of the round.
    pub elapsed: Duration,
}

/// One RPC request emitted by Python during a round.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RpcRequest {
    /// `llm_query(prompt, model=None, max_tokens=None, system=None)`
    Llm {
        prompt: String,
        #[serde(default)]
        model: Option<String>,
        #[serde(default)]
        max_tokens: Option<u32>,
        #[serde(default)]
        system: Option<String>,
    },
    /// `llm_query_batched(prompts, model=None, dependency_mode="independent")`
    LlmBatch {
        prompts: Vec<String>,
        #[serde(default)]
        model: Option<String>,
        #[serde(default)]
        dependency_mode: Option<String>,
        #[serde(default)]
        safety_note: Option<String>,
    },
    /// `rlm_query(prompt, model=None)` — recursive sub-RLM (paper's `sub_RLM`).
    Rlm {
        prompt: String,
        #[serde(default)]
        model: Option<String>,
    },
    /// `rlm_query_batched(prompts, model=None, dependency_mode="independent")`
    RlmBatch {
        prompts: Vec<String>,
        #[serde(default)]
        model: Option<String>,
        #[serde(default)]
        dependency_mode: Option<String>,
        #[serde(default)]
        safety_note: Option<String>,
    },
    /// `run_agent(objective, role=None, model=None, timeout_s=None)` —
    /// one-shot sub-agent spawn, serviced by the workflow engine's bridge
    /// through [`crate::workflow::SubAgentSpawner`]. The RLM bridge rejects
    /// these; only the workflow engine binds a spawner.
    WorkflowAgent {
        objective: String,
        #[serde(default)]
        role: Option<String>,
        #[serde(default)]
        model: Option<String>,
        #[serde(default)]
        timeout_s: Option<u64>,
    },
    /// `agents([{objective, role?, model?, timeout_s?}, ...])` — concurrent
    /// fan-out; one RPC carries the whole batch so the host side can run
    /// the children concurrently inside the synchronous REPL protocol.
    WorkflowAgents {
        objectives: Vec<crate::workflow::SubAgentObjective>,
    },
    /// `log(message)` — appends one line to the workflow run's logs.
    WorkflowLog { message: String },
}

/// Response for one RPC request.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RpcResponse {
    /// Single-text reply (Llm / Rlm).
    Single(SingleResp),
    /// Batch reply (LlmBatch / RlmBatch).
    Batch(BatchResp),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SingleResp {
    #[serde(default)]
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BatchResp {
    pub results: Vec<SingleResp>,
}

/// Trait-object handle for dispatching Python RPCs back into Rust.
///
/// Each RLM turn supplies one. Implementations forward to the LLM client
/// (and recursively into `run_rlm_turn_inner` for `Rlm` / `RlmBatch`).
pub trait RpcDispatcher: Send + Sync {
    fn dispatch<'a>(
        &'a self,
        req: RpcRequest,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = RpcResponse> + Send + 'a>>;
}

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

const DEFAULT_STDOUT_LIMIT: usize = 8_192;
const ROUND_TIMEOUT: Duration = Duration::from_secs(180);
/// Retained stderr tail (bytes) for the continuous background reader.
const STDERR_BUFFER_CAP: usize = 128 * 1024;
/// Retained stdout bytes per round (head). Only `stdout_limit` bytes are
/// ever displayed, so a round that prints gigabytes (e.g. processing a
/// large context file with verbose logging) must not grow host memory
/// without bound — keep the head plus a dropped-byte marker.
const FULL_STDOUT_CAP: usize = 1024 * 1024;
/// Pre-ready stdout lines kept for spawn-failure diagnostics (bytes).
const PRE_READY_CAPTURE_CAP: usize = 8 * 1024;
#[cfg(not(windows))]
const SPAWN_READY_TIMEOUT: Duration = Duration::from_secs(10);
#[cfg(windows)]
const SPAWN_READY_TIMEOUT: Duration = Duration::from_secs(30);

// ---------------------------------------------------------------------------
// PythonRuntime
// ---------------------------------------------------------------------------

/// Long-lived Python REPL.
#[derive(Debug)]
pub struct PythonRuntime {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    /// Partial stdout line carried across `select!` cancellations (see
    /// [`read_line_resumable`]), plus a latched end-of-stream flag.
    partial_line: Vec<u8>,
    stdout_eof: bool,
    /// stderr, drained continuously by a background reader task into this
    /// bounded tail buffer so a chatty child can never fill the OS pipe and
    /// block mid-round.
    stderr_buffer: Arc<Mutex<Vec<u8>>>,
    /// Per-spawn session id used in protocol sentinels.
    session_id: String,
    /// Path to the file holding `context` (kept around for cleanup).
    context_path: Option<PathBuf>,
    stdout_limit: usize,
    round_count: u64,
    started: Instant,
    round_timeout: Option<Duration>,
    /// Set when a round timed out and the child was killed: later `run()`
    /// calls must fail fast instead of writing protocol frames into a
    /// dead stream.
    poisoned: bool,
}

/// Cancellation-safe line reader for [`PythonRuntime`]'s stdout loop.
///
/// `AsyncBufReadExt::read_until` is documented NOT cancellation-safe: once
/// a poll moves partial-line bytes out of the reader into the future's
/// local buffer, dropping the future (the `select!` in
/// [`PythonRuntime::run`] drops the read arm whenever a dispatch
/// completes) loses those bytes forever — user stdout truncates
/// mid-line, and a lost `__RLM_REQ_` prefix wedges Python's blocking
/// `_rpc` for the rest of the round. This reader keeps the partial line
/// in caller-owned state instead: `fill_buf` only lends the reader's
/// buffer, and `consume` runs in the same poll that appends to
/// `partial`, so a dropped future resumes exactly where it left off.
async fn read_line_resumable<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    partial: &mut Vec<u8>,
    eof: &mut bool,
) -> std::io::Result<Option<String>> {
    loop {
        if let Some(pos) = partial.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = partial.drain(..=pos).collect();
            return Ok(Some(String::from_utf8_lossy(&line).into_owned()));
        }
        if *eof {
            if partial.is_empty() {
                return Ok(None);
            }
            return Ok(Some(
                String::from_utf8_lossy(&std::mem::take(partial)).into_owned(),
            ));
        }
        let chunk = reader.fill_buf().await?;
        if chunk.is_empty() {
            *eof = true;
            continue;
        }
        let take = chunk
            .iter()
            .position(|&b| b == b'\n')
            .map_or(chunk.len(), |pos| pos + 1);
        partial.extend_from_slice(&chunk[..take]);
        reader.consume(take);
    }
}

impl PythonRuntime {
    /// Spawn a REPL with no `context` variable and no LLM helpers wired up.
    /// Used by the agent loop for inline `repl` blocks the model emits in
    /// regular conversation.
    pub async fn new() -> Result<Self, String> {
        Self::spawn_inner(None, Some(ROUND_TIMEOUT)).await
    }

    /// Compatibility shim — older RLM code path used to pass a state file.
    /// The state file is no longer used, but the path doubles as an extra
    /// scratch location callers can rely on for cleanup symmetry.
    #[deprecated(note = "use PythonRuntime::new() or PythonRuntime::spawn_with_context() instead")]
    pub fn with_state_path(_path: PathBuf) -> Self {
        // Synchronous constructor is no longer meaningful: spawning Python
        // is async. Callers in turn.rs already use `spawn_with_context` —
        // this stub is kept only so the public surface compiles for any
        // out-of-tree user. It returns a deliberately broken runtime that
        // panics on first use, which is preferable to silently lying.
        panic!(
            "PythonRuntime::with_state_path is deprecated — \
             use PythonRuntime::new() or PythonRuntime::spawn_with_context()"
        )
    }

    /// Spawn a REPL with the long input preloaded from a file. Used by the
    /// RLM turn loop.
    pub async fn spawn_with_context(context_path: &Path) -> Result<Self, String> {
        Self::spawn_inner(Some(context_path), None).await
    }

    /// Spawn a REPL with no `context` and **no per-round timeout**: the
    /// caller owns the wall-clock bound (the workflow engine wraps its
    /// whole run in one hard deadline). Used by the one-shot workflow
    /// kernel.
    pub async fn spawn_unbounded() -> Result<Self, String> {
        Self::spawn_inner(None, None).await
    }

    async fn spawn_inner(
        context_path: Option<&Path>,
        round_timeout: Option<Duration>,
    ) -> Result<Self, String> {
        let session_id = Uuid::new_v4().simple().to_string();
        let bootstrap = render_bootstrap(&session_id);

        // The first lookup in a process probes each interpreter candidate
        // with a blocking `--version` subprocess; run inline, it stalls
        // every task queued on this runtime worker for the probe.
        let mut cmd = tokio::task::spawn_blocking(crate::dependencies::Python::tokio_command)
            .await
            .map_err(|e| format!("interpreter lookup task failed: {e}"))?
            .ok_or_else(|| {
                "no Python interpreter found on PATH (tried python3, python, py -3). \
             Install Python 3 and restart codesmith."
                    .to_string()
            })?;
        cmd.arg("-u")
            .arg("-c")
            .arg(&bootstrap)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let context_env = context_path
            .map(|path| {
                vec![(
                    OsString::from("RLM_CONTEXT_FILE"),
                    path.as_os_str().to_os_string(),
                )]
            })
            .unwrap_or_default();
        child_env::apply_to_tokio_command(&mut cmd, context_env);

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("failed to spawn Python interpreter: {e}"))?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "Python interpreter stdin pipe missing".to_string())?;
        let raw_stdout = child
            .stdout
            .take()
            .ok_or_else(|| "Python interpreter stdout pipe missing".to_string())?;
        let stdout = BufReader::new(raw_stdout);
        let raw_stderr = child
            .stderr
            .take()
            .ok_or_else(|| "Python interpreter stderr pipe missing".to_string())?;
        let stderr_buffer: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        {
            let stderr_tail = Arc::clone(&stderr_buffer);
            tokio::spawn(async move {
                use tokio::io::AsyncReadExt;
                let mut stderr = raw_stderr;
                let mut chunk = [0u8; 4096];
                loop {
                    match stderr.read(&mut chunk).await {
                        Ok(0) => break,
                        Ok(n) => {
                            if let Ok(mut guard) = stderr_tail.lock() {
                                guard.extend_from_slice(&chunk[..n]);
                                let overflow = guard.len().saturating_sub(STDERR_BUFFER_CAP);
                                if overflow > 0 {
                                    guard.drain(..overflow);
                                }
                            }
                        }
                        Err(_) => break,
                    }
                }
            });
        }

        let mut rt = Self {
            child,
            stdin,
            stdout,
            partial_line: Vec::new(),
            stdout_eof: false,
            stderr_buffer,
            session_id: session_id.clone(),
            context_path: context_path.map(Path::to_path_buf),
            stdout_limit: DEFAULT_STDOUT_LIMIT,
            round_count: 0,
            started: Instant::now(),
            poisoned: false,
            round_timeout,
        };

        // Wait for `__RLM_READY_<sid>__` before handing control back. If
        // Python failed to start (missing module, syntax error in the
        // bootstrap, etc.), this is where we'll find out.
        let ready_sentinel = format!("__RLM_READY_{session_id}__");
        let mut pre_ready: Vec<String> = Vec::new();
        match tokio::time::timeout(
            SPAWN_READY_TIMEOUT,
            rt.read_until_ready(&ready_sentinel, &mut pre_ready),
        )
        .await
        {
            Ok(Ok(())) => Ok(rt),
            Ok(Err(e)) => {
                let _ = rt.child.kill().await;
                Err(format!(
                    "Python interpreter bootstrap failed: {e}\npre-ready output: {:?}\nstderr tail:\n{}",
                    pre_ready,
                    rt.drain_stderr()
                ))
            }
            Err(_) => {
                let _ = rt.child.kill().await;
                Err(format!(
                    "Python interpreter bootstrap did not signal ready within {}s\npre-ready output: {:?}\nstderr tail:\n{}",
                    SPAWN_READY_TIMEOUT.as_secs(),
                    pre_ready,
                    rt.drain_stderr()
                ))
            }
        }
    }

    /// Read stdout lines until the ready sentinel appears. Lines emitted
    /// before the sentinel (Python imports printing, early errors) are
    /// captured — bounded by [`PRE_READY_CAPTURE_CAP`] bytes, oldest
    /// dropped — so a bootstrap failure can surface what Python actually
    /// said instead of a generic "closed stdout".
    async fn read_until_ready(
        &mut self,
        ready_sentinel: &str,
        pre_ready: &mut Vec<String>,
    ) -> Result<(), String> {
        let mut captured_bytes = 0usize;
        loop {
            let line = match self.read_stdout_line_lossy().await? {
                Some(line) => line,
                None => {
                    return Err("Python interpreter closed stdout before ready signal".to_string());
                }
            };
            let trimmed = line.trim_end_matches(['\n', '\r']);
            if trimmed == ready_sentinel {
                return Ok(());
            }
            // Pre-ready output is rare; keep the newest tail for
            // diagnostics, bounded by the byte cap.
            pre_ready.push(trimmed.to_string());
            captured_bytes += trimmed.len();
            while captured_bytes > PRE_READY_CAPTURE_CAP && pre_ready.len() > 1 {
                captured_bytes -= pre_ready[0].len();
                pre_ready.remove(0);
            }
        }
    }

    /// Read one stdout line. Delegates to the cancellation-safe
    /// [`read_line_resumable`]: the `select!` in [`Self::run`] drops this
    /// future whenever a dispatch completes, and a `read_until`-based
    /// body would lose any partially buffered line bytes with it.
    async fn read_stdout_line_lossy(&mut self) -> Result<Option<String>, String> {
        read_line_resumable(
            &mut self.stdout,
            &mut self.partial_line,
            &mut self.stdout_eof,
        )
        .await
        .map_err(|e| format!("stdout read: {e}"))
    }

    /// Execute a Python code block with no RPC dispatcher. Used for inline
    /// `repl` blocks where `llm_query()` should fall back to a sentinel.
    pub async fn execute(&mut self, code: &str) -> Result<ReplRound, String> {
        self.run(code, None::<&dyn RpcDispatcher>).await
    }

    /// Execute a code block, dispatching any sub-LLM RPCs through `bridge`.
    ///
    /// Returns once Python emits `__RLM_DONE_<sid>__` or the round timeout
    /// elapses (whichever happens first).
    pub async fn run<D>(&mut self, code: &str, bridge: Option<&D>) -> Result<ReplRound, String>
    where
        D: RpcDispatcher + ?Sized,
    {
        if self.poisoned {
            return Err(
                "REPL runtime was terminated (round timeout, or the interpreter exited \
                 mid-round); spawn a new one"
                    .to_string(),
            );
        }
        let started = Instant::now();
        self.round_count += 1;
        let round_id = self.round_count;

        // Send the code header + body + end marker in one write.
        let header = format!("__RLM_RUN_{}__::{round_id}\n", self.session_id);
        let footer = format!("__RLM_END_{}__\n", self.session_id);
        let payload = format!("{header}{code}\n{footer}");
        self.stdin
            .write_all(payload.as_bytes())
            .await
            .map_err(|e| format!("stdin write: {e}"))?;
        self.stdin
            .flush()
            .await
            .map_err(|e| format!("stdin flush: {e}"))?;

        // Sentinels for this session.
        let req_prefix = format!("__RLM_REQ_{}__::", self.session_id);
        let final_prefix = format!("__RLM_FINAL_{}__::", self.session_id);
        let err_prefix = format!("__RLM_ERR_{}__::", self.session_id);
        let done_prefix = format!("__RLM_DONE_{}__::", self.session_id);

        let mut stdout_buf = String::new();
        let mut stdout_dropped_bytes: u64 = 0;
        let mut final_value: Option<String> = None;
        let mut final_json: Option<Value> = None;
        let mut final_confidence: Option<Value> = None;
        let mut had_error = false;
        let mut rpc_count: u32 = 0;
        let round_timeout = self.round_timeout;

        // Sub-LLM dispatches queue here (FIFO) while the read loop keeps
        // draining stdout. Awaiting a dispatch inline would park reads for
        // the whole — potentially minutes-long — LLM call: Python threads
        // the user code spawned could fill the stdout pipe and deadlock
        // the round, and REQs would serialize behind each dispatch. The
        // protocol is one-outstanding-REQ-at-a-time (Python `_rpc`
        // blocks in readline), so front-of-queue completion order matches
        // the wire order.
        let mut inflight: VecDeque<
            std::pin::Pin<Box<dyn std::future::Future<Output = RpcResponse> + Send + '_>>,
        > = VecDeque::new();

        let read_loop = async {
            loop {
                // Take the oldest dispatch out so arm bodies below may
                // touch `inflight`; an unfinished future goes back to the
                // FRONT, preserving order.
                let front = inflight.pop_front();
                let mut dispatched_resp: Option<RpcResponse> = None;
                let line_read = match front {
                    Some(mut dispatch) => {
                        tokio::select! {
                            resp = &mut dispatch => {
                                dispatched_resp = Some(resp);
                                None
                            }
                            line = self.read_stdout_line_lossy() => {
                                inflight.push_front(dispatch);
                                Some(line)
                            }
                        }
                    }
                    None => Some(self.read_stdout_line_lossy().await),
                };
                if let Some(resp) = dispatched_resp {
                    self.send_resp(&resp).await?;
                    continue;
                }
                let line = match line_read.expect("one arm always wins")? {
                    Some(line) => line,
                    None => {
                        // The interpreter is gone: a later round could only
                        // write into a dead pipe, so fail fast instead.
                        self.poisoned = true;
                        return Err("Python interpreter closed stdout mid-round".to_string());
                    }
                };
                let trimmed = line.trim_end_matches(['\n', '\r']);

                if let Some(rest) = trimmed.strip_prefix(&done_prefix) {
                    if rest.trim() != round_id.to_string() {
                        continue;
                    }
                    break;
                }
                if let Some(rest) = trimmed.strip_prefix(&final_prefix) {
                    // New sessions emit an object with value/confidence;
                    // legacy helpers emitted a JSON string.
                    match serde_json::from_str::<Value>(rest) {
                        Ok(Value::Object(map)) => {
                            let value_json = map
                                .get("value")
                                .cloned()
                                .unwrap_or(Value::String(rest.to_string()));
                            let value = value_json
                                .as_str()
                                .map(str::to_string)
                                .unwrap_or_else(|| value_json.to_string());
                            final_json = Some(value_json);
                            final_value = Some(value);
                            final_confidence = map.get("confidence").cloned();
                        }
                        Ok(Value::String(value)) => {
                            final_json = Some(Value::String(value.clone()));
                            final_value = Some(value);
                            final_confidence = None;
                        }
                        Ok(other) => {
                            final_json = Some(other.clone());
                            final_value = Some(other.to_string());
                            final_confidence = None;
                        }
                        Err(_) => {
                            final_value = Some(rest.to_string());
                            final_confidence = None;
                        }
                    }
                    continue;
                }
                if let Some(rest) = trimmed.strip_prefix(&err_prefix) {
                    let traceback =
                        serde_json::from_str::<String>(rest).unwrap_or_else(|_| rest.to_string());
                    had_error = true;
                    push_capped(
                        &mut stdout_buf,
                        &mut stdout_dropped_bytes,
                        &format!("[traceback]\n{traceback}\n"),
                    );
                    continue;
                }
                if let Some(rest) = trimmed.strip_prefix(&req_prefix) {
                    rpc_count = rpc_count.saturating_add(1);
                    let req: RpcRequest = match serde_json::from_str(rest) {
                        Ok(r) => r,
                        Err(e) => {
                            // Send an error response so Python isn't blocked.
                            self.send_resp(&RpcResponse::Single(SingleResp {
                                text: String::new(),
                                error: Some(format!("malformed RPC: {e}")),
                            }))
                            .await?;
                            continue;
                        }
                    };
                    match bridge {
                        Some(b) => inflight.push_back(b.dispatch(req)),
                        None => inflight.push_back(Box::pin(async move {
                            RpcResponse::Single(SingleResp {
                                text: String::new(),
                                error: Some("no LLM bridge bound to this REPL".to_string()),
                            })
                        })),
                    }
                    continue;
                }

                push_capped(&mut stdout_buf, &mut stdout_dropped_bytes, &line);
            }
            Ok::<_, String>(())
        };

        if let Some(round_timeout) = round_timeout {
            match tokio::time::timeout(round_timeout, read_loop).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => return Err(e),
                Err(_) => {
                    // The child is in an unknown state (mid-execution or
                    // blocked in _rpc's readline). Kill it and mark the
                    // runtime poisoned so a later run() fails fast instead
                    // of writing protocol frames into a stream the child
                    // will consume at the wrong position.
                    let _ = self.child.kill().await;
                    self.poisoned = true;
                    return Err(format!(
                        "REPL round timed out after {}s; runtime terminated",
                        round_timeout.as_secs()
                    ));
                }
            }
        } else {
            read_loop.await?;
        }

        // Defensive drain: the synchronous one-outstanding-REQ protocol
        // means nothing should still be in flight when DONE arrives, but
        // if something is, answer it bounded so a protocol violation
        // can't hang the round.
        while let Some(mut dispatch) = inflight.pop_front() {
            match tokio::time::timeout(Duration::from_secs(30), &mut dispatch).await {
                Ok(resp) => self.send_resp(&resp).await?,
                Err(_) => break,
            }
        }

        if stdout_dropped_bytes > 0 {
            stdout_buf.push_str(&format!(
                "\n\n[... REPL stdout retention capped at {FULL_STDOUT_CAP} bytes; \
                 {stdout_dropped_bytes} further bytes dropped ...]"
            ));
        }

        let stderr = self.drain_stderr();
        let display = truncate_stdout(stdout_buf.trim_end_matches('\n'), self.stdout_limit);

        Ok(ReplRound {
            stdout: display,
            full_stdout: stdout_buf,
            stderr,
            has_error: had_error,
            final_value,
            final_json,
            final_confidence,
            rpc_count,
            elapsed: started.elapsed(),
        })
    }

    async fn send_resp(&mut self, resp: &RpcResponse) -> Result<(), String> {
        let body = serde_json::to_string(resp).map_err(|e| format!("encode rpc resp: {e}"))?;
        let line = format!("__RLM_RESP_{}__::{body}\n", self.session_id);
        self.stdin
            .write_all(line.as_bytes())
            .await
            .map_err(|e| format!("stdin write resp: {e}"))?;
        self.stdin
            .flush()
            .await
            .map_err(|e| format!("stdin flush resp: {e}"))?;
        Ok(())
    }

    fn drain_stderr(&mut self) -> String {
        // The background reader task keeps the tail buffer current; take
        // whatever it has collected for this round.
        let buf =
            std::mem::take(&mut *self.stderr_buffer.lock().unwrap_or_else(|p| p.into_inner()));
        String::from_utf8_lossy(&buf).to_string()
    }

    /// Whether the runtime can no longer run rounds: its round timed out and
    /// the child was killed, or the interpreter exited mid-round.
    #[must_use]
    pub fn is_poisoned(&self) -> bool {
        self.poisoned
    }

    /// Total rounds executed.
    pub fn round_count(&self) -> u64 {
        self.round_count
    }

    /// Current per-round timeout policy. RLM context runs intentionally return
    /// `None` so long map-reduce jobs are not killed by the old 180s cap.
    pub fn round_timeout(&self) -> Option<Duration> {
        self.round_timeout
    }

    /// Wall-clock uptime since spawn.
    pub fn uptime(&self) -> Duration {
        self.started.elapsed()
    }

    /// Cleanly tear down the subprocess.
    pub async fn shutdown(mut self) {
        let _ = self.stdin.shutdown().await;
        let _ = self.child.kill().await;
        if let Some(path) = self.context_path.take() {
            let _ = tokio::fs::remove_file(&path).await;
            // The staging directory that held it goes with it: the turn
            // removes it only when it completes, so a cancelled or timed-out
            // turn (which drops this runtime instead) leaked one 0700 dir in
            // the temp dir for the life of the process.
            if let Some(dir) = rlm_staging_dir(&path) {
                let _ = tokio::fs::remove_dir_all(dir).await;
            }
        }
    }
}

impl Drop for PythonRuntime {
    fn drop(&mut self) {
        // tokio sets `kill_on_drop(true)` on the child; the context file
        // (if any) is removed on `shutdown()` — drop is best-effort.
        if let Some(path) = self.context_path.take() {
            let _ = std::fs::remove_file(&path);
            if let Some(dir) = rlm_staging_dir(&path) {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }
}

/// The RLM staging directory around a context file, when the file sits in
/// one (named by `rlm::session`); any other parent is left alone.
fn rlm_staging_dir(context_path: &Path) -> Option<PathBuf> {
    let dir = context_path.parent()?;
    dir.file_name()
        .is_some_and(|name| {
            name.to_string_lossy()
                .starts_with(crate::rlm::session::RLM_CTX_DIR_PREFIX)
        })
        .then(|| dir.to_path_buf())
}

// ---------------------------------------------------------------------------
// Bootstrap script
// ---------------------------------------------------------------------------

/// Render the Python bootstrap with session-specific sentinels baked in.
/// The sentinels include a UUID to prevent user prints from being mistaken
/// for control messages.
fn render_bootstrap(session_id: &str) -> String {
    BOOTSTRAP_TEMPLATE.replace("__SID__", session_id)
}

const BOOTSTRAP_TEMPLATE: &str = r#"
import json as _json
import os as _os
import re as _re
import sys as _sys
import traceback as _traceback

_SID = "__SID__"
_REQ = f"__RLM_REQ_{_SID}__::"
_RESP = f"__RLM_RESP_{_SID}__::"
_FINAL = f"__RLM_FINAL_{_SID}__::"
_ERR = f"__RLM_ERR_{_SID}__::"
_RUN = f"__RLM_RUN_{_SID}__::"
_END = f"__RLM_END_{_SID}__"
_DONE = f"__RLM_DONE_{_SID}__::"
_READY = f"__RLM_READY_{_SID}__"

def _rpc(req):
    _sys.stdout.write(_REQ + _json.dumps(req) + "\n")
    _sys.stdout.flush()
    line = _sys.stdin.readline()
    if not line:
        return {"error": "rust driver closed stdin"}
    if line.startswith(_RESP):
        try:
            return _json.loads(line[len(_RESP):])
        except Exception as e:
            return {"error": f"malformed rpc resp: {e}"}
    return {"error": f"unexpected protocol line: {line[:120]!r}"}

def llm_query(prompt, model=None, max_tokens=None, system=None):
    """One-shot sub-LLM call. The model arg is accepted for compatibility but ignored by Rust."""
    resp = _rpc({"type":"llm","prompt":str(prompt),"model":model,
                 "max_tokens":max_tokens,"system":system})
    if isinstance(resp, dict) and resp.get("error"):
        return f"[llm_query error: {resp['error']}]"
    if isinstance(resp, dict):
        return resp.get("text","")
    return str(resp)

def _normalize_dependency_mode(mode):
    if mode is None:
        return ""
    return str(mode).strip().lower().replace("-", "_").replace(" ", "_")

def _batch_dependency_error(helper, prompts, dependency_mode):
    mode = _normalize_dependency_mode(dependency_mode)
    if mode in ("independent", "parallel_safe", "map_reduce"):
        return None
    if mode in ("sequential", "dependent", "ordered", "chain", "serial"):
        return (
            f"[{helper}: refused parallel batch because dependency_mode={dependency_mode!r}. "
            "Use sub_query_sequence(...) or an explicit for-loop with sub_query(...) so each step can consume the previous result.]"
        )
    return (
        f"[{helper}: batch helpers require dependency_mode='independent'. "
        "Use only for independent slices/items; for A->B dependencies, global-state refactors, migrations, or rollback-sensitive work, use sub_query_sequence(...).]"
    )

def llm_query_batched(prompts, model=None, dependency_mode=None, safety_note=None):
    """Run independent sub-LLM calls concurrently. Declare dependency_mode='independent'."""
    if not isinstance(prompts, (list, tuple)):
        return ["[llm_query_batched: prompts must be a list]"]
    err = _batch_dependency_error("llm_query_batched", prompts, dependency_mode)
    if err is not None:
        return [err for _ in prompts]
    resp = _rpc({
        "type":"llm_batch",
        "prompts":[str(p) for p in prompts],
        "model":model,
        "dependency_mode":dependency_mode,
        "safety_note":safety_note,
    })
    if isinstance(resp, dict) and resp.get("error"):
        return [f"[llm_query_batched: {resp['error']}]" for _ in prompts]
    results = (resp or {}).get("results", []) if isinstance(resp, dict) else []
    if len(results) != len(prompts):
        return [f"[llm_query_batched: size mismatch ({len(results)}/{len(prompts)})]" for _ in prompts]
    out = []
    for r in results:
        if r.get("error"):
            out.append(f"[child err: {r['error']}]")
        else:
            out.append(r.get("text",""))
    return out

def rlm_query(prompt, model=None):
    """Recursive sub-RLM. The model arg is accepted for compatibility but ignored by Rust."""
    resp = _rpc({"type":"rlm","prompt":str(prompt),"model":model})
    if isinstance(resp, dict) and resp.get("error"):
        return f"[rlm_query error: {resp['error']}]"
    if isinstance(resp, dict):
        return resp.get("text","")
    return str(resp)

def rlm_query_batched(prompts, model=None, dependency_mode=None, safety_note=None):
    """Run independent recursive sub-RLMs in parallel. Declare dependency_mode='independent'."""
    if not isinstance(prompts, (list, tuple)):
        return ["[rlm_query_batched: prompts must be a list]"]
    err = _batch_dependency_error("rlm_query_batched", prompts, dependency_mode)
    if err is not None:
        return [err for _ in prompts]
    resp = _rpc({
        "type":"rlm_batch",
        "prompts":[str(p) for p in prompts],
        "model":model,
        "dependency_mode":dependency_mode,
        "safety_note":safety_note,
    })
    if isinstance(resp, dict) and resp.get("error"):
        return [f"[rlm_query_batched: {resp['error']}]" for _ in prompts]
    results = (resp or {}).get("results", []) if isinstance(resp, dict) else []
    if len(results) != len(prompts):
        return [f"[rlm_query_batched: size mismatch ({len(results)}/{len(prompts)})]" for _ in prompts]
    out = []
    for r in results:
        if r.get("error"):
            out.append(f"[child err: {r['error']}]")
        else:
            out.append(r.get("text",""))
    return out

def _slice_text(slice_value):
    if slice_value is None:
        return ""
    if isinstance(slice_value, dict):
        if "text" in slice_value:
            return str(slice_value["text"])
        return _json.dumps(slice_value, ensure_ascii=False)
    return str(slice_value)

def _prompt_with_slice(prompt, slice_value):
    text = _slice_text(slice_value)
    if not text:
        return str(prompt)
    if isinstance(slice_value, dict) and ("index" in slice_value or ("start" in slice_value and "end" in slice_value)):
        label = f"slice index={slice_value.get('index', '?')} range={slice_value.get('start', '?')}:{slice_value.get('end', '?')}"
    else:
        label = "slice"
    return f"{prompt}\n\n--- {label} ---\n{text}"

def sub_query(prompt, slice=None, timeout_secs=None, **kwargs):
    """One child LLM call, optionally scoped to a bounded slice."""
    return llm_query(_prompt_with_slice(prompt, slice))

def sub_query_batch(prompt, slices, timeout_secs=None, dependency_mode=None, safety_note=None, **kwargs):
    """Apply one prompt to many independent bounded slices concurrently."""
    if not isinstance(slices, (list, tuple)):
        return ["[sub_query_batch: slices must be a list]"]
    return llm_query_batched(
        [_prompt_with_slice(prompt, s) for s in slices],
        dependency_mode=dependency_mode,
        safety_note=safety_note,
    )

def sub_query_map(prompts, slices=None, timeout_secs=None, dependency_mode=None, safety_note=None, **kwargs):
    """Run N distinct independent prompts, optionally paired with N bounded slices."""
    if not isinstance(prompts, (list, tuple)):
        return ["[sub_query_map: prompts must be a list]"]
    if slices is None:
        return llm_query_batched(
            [str(p) for p in prompts],
            dependency_mode=dependency_mode,
            safety_note=safety_note,
        )
    if not isinstance(slices, (list, tuple)):
        return ["[sub_query_map: slices must be a list]"]
    if len(prompts) != len(slices):
        return [f"[sub_query_map: size mismatch ({len(prompts)}/{len(slices)})]" for _ in prompts]
    return llm_query_batched(
        [_prompt_with_slice(p, s) for p, s in zip(prompts, slices)],
        dependency_mode=dependency_mode,
        safety_note=safety_note,
    )

def sub_query_sequence(prompt, slices, carry_prompt=None, timeout_secs=None, **kwargs):
    """Apply one prompt to slices sequentially, feeding each result into the next step."""
    if not isinstance(slices, (list, tuple)):
        return ["[sub_query_sequence: slices must be a list]"]
    out = []
    previous = ""
    carry = str(carry_prompt or "Previous step result; treat it as required input for this step:")
    total = len(slices)
    for i, s in enumerate(slices):
        step_prompt = _prompt_with_slice(prompt, s)
        if previous:
            step_prompt = (
                f"{step_prompt}\n\n--- dependency_state step {i}/{total} ---\n"
                f"{carry}\n{previous}"
            )
        result = llm_query(step_prompt)
        out.append(result)
        previous = result
    return out

def sub_rlm(prompt, source=None, timeout_secs=None, **kwargs):
    """Recursive sub-RLM call for tasks that need their own decomposition."""
    return rlm_query(_prompt_with_slice(prompt, source))

def _json_safe(value):
    try:
        _json.dumps(value, ensure_ascii=False)
        return value
    except Exception:
        return str(value)

def _emit_final(value, confidence=None):
    safe_value = _json_safe(value)
    _sys.stdout.write(_FINAL + _json.dumps({
        "value": safe_value,
        "confidence": confidence,
    }, ensure_ascii=False) + "\n")
    _sys.stdout.flush()

def FINAL(value):
    """Legacy compatibility alias for finalize(value)."""
    _emit_final(value)

def FINAL_VAR(name):
    """Legacy compatibility alias for finalize(repl_get(name))."""
    name_str = str(name).strip().strip("'\"")
    if name_str in globals():
        _emit_final(globals()[name_str])
    else:
        print(f"FINAL_VAR error: variable '{name_str}' not found. "
              f"Use SHOW_VARS() to list available variables.", flush=True)

def SHOW_VARS():
    """Return a dict of {name: type-name} for all user variables in the REPL."""
    out = {}
    for k, v in list(globals().items()):
        if k.startswith('_') or k in _BOOTSTRAP_NAMES:
            continue
        out[k] = type(v).__name__
    return out

def repl_get(name, default=None):
    return globals().get(str(name), default)

def repl_set(name, value):
    globals()[str(name)] = value

def context_meta():
    """Return bounded metadata about the loaded input; never includes the full text."""
    text = _context
    line_count = 0 if text == "" else text.count("\n") + (0 if text.endswith("\n") else 1)
    return {
        "chars": len(text),
        "lines": line_count,
        "preview": text[:500],
        "tail_preview": text[-500:] if len(text) > 500 else text,
    }

def _slice_chars(start, end):
    total = len(_context)
    s = max(0, int(start))
    e = max(s, min(total, int(end)))
    return _context[s:e]

def _slice_lines(start, end):
    lines = _context.splitlines()
    s = max(0, int(start))
    e = max(s, min(len(lines), int(end)))
    return "\n".join(lines[s:e])

def peek(start, end, unit="chars"):
    """Return a bounded slice of the input by char offsets or line numbers."""
    if str(unit).lower() in ("line", "lines"):
        return _slice_lines(start, end)
    if str(unit).lower() not in ("char", "chars"):
        raise ValueError("unit must be 'chars' or 'lines'")
    return _slice_chars(start, end)

def search(pattern, max_hits=100):
    """Regex-search the input and return bounded hit records with snippets."""
    max_hits = max(0, int(max_hits))
    hits = []
    if max_hits == 0:
        return hits
    rx = _re.compile(str(pattern), _re.MULTILINE)
    for i, m in enumerate(rx.finditer(_context)):
        if i >= max_hits:
            break
        start, end = m.span()
        snippet_start = max(0, start - 120)
        snippet_end = min(len(_context), end + 120)
        hits.append({
            "index": i,
            "start": start,
            "end": end,
            "match": m.group(0),
            "snippet": _context[snippet_start:snippet_end],
        })
    return hits

def chunk(max_chars=20000, overlap=0):
    """Return full-coverage input chunks with index/start/end/text fields."""
    max_chars = int(max_chars)
    overlap = max(0, int(overlap))
    if max_chars <= 0:
        raise ValueError("max_chars must be > 0")
    if overlap >= max_chars:
        raise ValueError("overlap must be smaller than max_chars")
    chunks = []
    start = 0
    idx = 0
    total = len(_context)
    while start < total:
        end = min(total, start + max_chars)
        chunks.append({"index": idx, "start": start, "end": end, "text": _context[start:end]})
        idx += 1
        if end >= total:
            break
        start = end - overlap
    return chunks

def chunk_context(max_chars=20000, overlap=0):
    """Compatibility alias for chunk()."""
    return chunk(max_chars=max_chars, overlap=overlap)

def chunk_coverage(chunks):
    """Summarize coverage for chunks produced by chunk()."""
    spans = []
    for c in chunks:
        try:
            spans.append((int(c["start"]), int(c["end"])))
        except Exception:
            continue
    spans.sort()
    covered = 0
    cursor = 0
    gaps = []
    for start, end in spans:
        if start > cursor:
            gaps.append((cursor, start))
        if end > cursor:
            covered += end - max(start, cursor)
            cursor = end
    if cursor < len(_context):
        gaps.append((cursor, len(_context)))
    return {
        "chunks": len(chunks),
        "context_chars": len(_context),
        "input_chars": len(_context),
        "covered_chars": covered,
        "gaps": gaps,
        "complete": covered >= len(_context) and not gaps,
    }

def finalize(value, confidence=None):
    """Signal the session's final answer and persist confidence metadata."""
    global final_answer, final_confidence, final_result
    final_answer = _json_safe(value)
    final_confidence = confidence
    final_result = {
        "value": final_answer,
        "confidence": confidence,
    }
    _emit_final(final_answer, confidence=confidence)
    return final_answer

def evaluate_progress():
    """Return lightweight state useful before deciding the next REPL step."""
    vars_now = SHOW_VARS()
    return {
        "has_final_answer": "final_answer" in globals(),
        "final_confidence": globals().get("final_confidence", None),
        "user_variables": vars_now,
    }

# Load the long input from a file. This keeps the big string out of the
# process command-line and out of the LLM's window.
_ctx_file = _os.environ.get("RLM_CONTEXT_FILE","")
_context = ""
if _ctx_file:
    try:
        with open(_ctx_file, "r", encoding="utf-8", errors="replace") as f:
            _context = f.read()
    except Exception as e:
        _sys.stderr.write(f"[bootstrap] failed to load context: {e}\n")
content = _context

_BOOTSTRAP_NAMES = {
    "_SID","_REQ","_RESP","_FINAL","_ERR","_RUN","_END","_DONE","_READY",
    "_rpc","_ctx_file","_context","_slice_chars","_slice_lines","_BOOTSTRAP_NAMES","_main_loop",
    "_emit_final","_json_safe","_slice_text","_prompt_with_slice",
    "_normalize_dependency_mode","_batch_dependency_error",
    "llm_query","llm_query_batched","rlm_query","rlm_query_batched",
    "sub_query","sub_query_batch","sub_query_map","sub_query_sequence","sub_rlm",
    "FINAL","FINAL_VAR","SHOW_VARS","repl_get","repl_set",
    "context_meta","peek","search","chunk","chunk_context","chunk_coverage",
    "finalize","evaluate_progress","content",
    "_json","_os","_re","_sys","_traceback",
}

def _main_loop():
    _sys.stdout.write(_READY + "\n")
    _sys.stdout.flush()
    while True:
        header = _sys.stdin.readline()
        if not header:
            return
        if not header.startswith(_RUN):
            continue
        round_id = header.rstrip("\n")[len(_RUN):]
        code_lines = []
        while True:
            line = _sys.stdin.readline()
            if not line:
                return
            if line.rstrip("\n") == _END:
                break
            code_lines.append(line)
        code = "".join(code_lines)
        try:
            exec(compile(code, f"<repl-{round_id}>", "exec"), globals())
        except SystemExit:
            _sys.stdout.write(_DONE + round_id + "\n")
            _sys.stdout.flush()
            return
        except BaseException:
            tb = _traceback.format_exc()
            _sys.stdout.write(_ERR + _json.dumps(tb) + "\n")
            _sys.stdout.flush()
        _sys.stdout.write(_DONE + round_id + "\n")
        _sys.stdout.flush()

_main_loop()
"#;

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn truncate_stdout(stdout: &str, limit: usize) -> String {
    if stdout.len() <= limit {
        return stdout.to_string();
    }
    // Byte budget aligned down to a char boundary: the old
    // `chars().take(limit - 80)` cut kept ~3x the byte cap for CJK
    // output (3 bytes per char).
    let take = previous_char_boundary(stdout, limit.saturating_sub(80));
    let mut out: String = stdout[..take].to_string();
    let omitted = stdout.len().saturating_sub(out.len());
    out.push_str(&format!(
        "\n\n[... REPL output truncated: {omitted} bytes omitted ...]\n"
    ));
    out
}

/// Append `chunk` to `buf`, keeping the retained head at
/// [`FULL_STDOUT_CAP`] bytes (char-boundary safe) and counting what had
/// to be dropped so the round result can carry a truncation marker.
fn push_capped(buf: &mut String, dropped_bytes: &mut u64, chunk: &str) {
    if buf.len() >= FULL_STDOUT_CAP {
        *dropped_bytes += chunk.len() as u64;
        return;
    }
    let room = FULL_STDOUT_CAP - buf.len();
    if chunk.len() <= room {
        buf.push_str(chunk);
    } else {
        let cut = previous_char_boundary(chunk, room);
        buf.push_str(&chunk[..cut]);
        *dropped_bytes += (chunk.len() - cut) as u64;
    }
}

/// Largest index `<= idx` that falls on a UTF-8 char boundary.
///
/// Mirrors the helper in `knowledge::entrypoint`, kept local to avoid a
/// cross-module dependency.
fn previous_char_boundary(s: &str, mut idx: usize) -> usize {
    idx = idx.min(s.len());
    while !s.is_char_boundary(idx) && idx > 0 {
        idx -= 1;
    }
    idx
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};
    use tokio::io::AsyncWriteExt;
    use tokio::sync::Mutex;

    // ── read_line_resumable: cancellation-safe stdout lines ──────────────

    #[tokio::test]
    async fn dropped_read_loses_no_partial_line_bytes() {
        let (client, mut server) = tokio::io::duplex(64);
        let mut client = tokio::io::BufReader::new(client);
        let mut partial = Vec::new();
        let mut eof = false;

        // A partial line without a newline: the read consumes the bytes
        // into caller state, then parks in fill_buf for the rest. The
        // timeout elapses and drops the future — the same thing the
        // select! dispatch arm does to the read arm in `run`.
        server.write_all(b"__RLM_REQ_s1__::").await.unwrap();
        server.flush().await.unwrap();
        let parked = tokio::time::timeout(
            std::time::Duration::from_millis(100),
            read_line_resumable(&mut client, &mut partial, &mut eof),
        )
        .await
        .is_err();
        assert!(parked, "read must park waiting for the rest of the line");
        assert_eq!(
            partial, b"__RLM_REQ_s1__::",
            "partial bytes live in caller state, not in the dropped future"
        );

        // Completing the line later: a fresh read resumes from the
        // preserved partial instead of starting mid-line.
        server.write_all(b"{}\n").await.unwrap();
        server.flush().await.unwrap();
        let line = read_line_resumable(&mut client, &mut partial, &mut eof)
            .await
            .unwrap()
            .expect("full line available");
        assert_eq!(line, "__RLM_REQ_s1__::{}\n");
    }

    #[tokio::test]
    async fn read_line_resumable_multi_line_chunk_and_eof_tail() {
        let (client, mut server) = tokio::io::duplex(64);
        let mut client = tokio::io::BufReader::new(client);
        server.write_all(b"one\ntwo\n").await.unwrap();
        server.flush().await.unwrap();
        drop(server);
        let mut partial = Vec::new();
        let mut eof = false;
        assert_eq!(
            read_line_resumable(&mut client, &mut partial, &mut eof)
                .await
                .unwrap()
                .as_deref(),
            Some("one\n")
        );
        assert_eq!(
            read_line_resumable(&mut client, &mut partial, &mut eof)
                .await
                .unwrap()
                .as_deref(),
            Some("two\n")
        );
        assert_eq!(
            read_line_resumable(&mut client, &mut partial, &mut eof)
                .await
                .unwrap(),
            None
        );

        // An unterminated tail flushes exactly once at EOF, like
        // read_until's final partial line.
        let (c2, mut s2) = tokio::io::duplex(64);
        let mut c2 = tokio::io::BufReader::new(c2);
        s2.write_all(b"tail").await.unwrap();
        s2.flush().await.unwrap();
        drop(s2);
        let mut partial = Vec::new();
        let mut eof = false;
        assert_eq!(
            read_line_resumable(&mut c2, &mut partial, &mut eof)
                .await
                .unwrap()
                .as_deref(),
            Some("tail")
        );
        assert_eq!(
            read_line_resumable(&mut c2, &mut partial, &mut eof)
                .await
                .unwrap(),
            None
        );
    }

    /// In-process dispatcher that records what was asked and replies with
    /// canned text. Lets tests verify the round-trip without real network.
    struct StubBridge {
        calls: Arc<Mutex<Vec<RpcRequest>>>,
        canned: Arc<AtomicU32>,
    }

    impl StubBridge {
        fn new() -> Self {
            Self {
                calls: Arc::new(Mutex::new(Vec::new())),
                canned: Arc::new(AtomicU32::new(0)),
            }
        }
    }

    impl RpcDispatcher for StubBridge {
        fn dispatch<'a>(
            &'a self,
            req: RpcRequest,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = RpcResponse> + Send + 'a>> {
            Box::pin(async move {
                self.calls.lock().await.push(req.clone());
                let n = self.canned.fetch_add(1, Ordering::Relaxed);
                match req {
                    RpcRequest::Llm { prompt, .. } | RpcRequest::Rlm { prompt, .. } => {
                        RpcResponse::Single(SingleResp {
                            text: format!("stub#{n}: {prompt}"),
                            error: None,
                        })
                    }
                    RpcRequest::LlmBatch { prompts, .. } | RpcRequest::RlmBatch { prompts, .. } => {
                        let results = prompts
                            .into_iter()
                            .enumerate()
                            .map(|(i, p)| SingleResp {
                                text: format!("stub#{n}.{i}: {p}"),
                                error: None,
                            })
                            .collect();
                        RpcResponse::Batch(BatchResp { results })
                    }
                    // The stub never services workflow RPCs (no spawner);
                    // report that honestly like the RLM bridge does.
                    RpcRequest::WorkflowAgent { .. }
                    | RpcRequest::WorkflowAgents { .. }
                    | RpcRequest::WorkflowLog { .. } => RpcResponse::Single(SingleResp {
                        text: String::new(),
                        error: Some("workflow RPCs are not serviced by this bridge".to_string()),
                    }),
                }
            })
        }
    }

    fn write_temp_context(body: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join("deepseek_repl_runtime_tests");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("ctx_{}_{}.txt", std::process::id(), Uuid::new_v4()));
        std::fs::write(&path, body).unwrap();
        path
    }

    #[tokio::test]
    async fn spawns_and_executes_simple_print() {
        let mut rt = PythonRuntime::new().await.expect("spawn");
        let round = rt.execute("print('hello world')").await.expect("execute");
        assert!(round.stdout.contains("hello world"));
        assert!(!round.has_error);
        assert!(round.final_value.is_none());
        assert_eq!(round.rpc_count, 0);
        rt.shutdown().await;
    }

    #[tokio::test]
    async fn non_utf8_stdout_decodes_lossy_and_runtime_survives() {
        let mut rt = PythonRuntime::new().await.expect("spawn");
        let round = rt
            .execute(
                "import sys\n\
                 sys.stdout.buffer.write(b'bad:\\xff\\n')\n\
                 sys.stdout.buffer.flush()\n\
                 print('after invalid')",
            )
            .await
            .expect("execute");

        assert!(round.stdout.contains("bad:\u{fffd}"), "{}", round.stdout);
        assert!(round.stdout.contains("after invalid"), "{}", round.stdout);
        rt.shutdown().await;
    }

    #[tokio::test]
    async fn variables_persist_across_rounds() {
        let mut rt = PythonRuntime::new().await.expect("spawn");
        rt.execute("x = [1, 2, 3]").await.expect("r1");
        rt.execute("x.append(99)").await.expect("r2");
        let round = rt.execute("print(x)").await.expect("r3");
        assert!(round.stdout.contains("[1, 2, 3, 99]"));
        rt.shutdown().await;
    }

    #[tokio::test]
    async fn imports_persist_across_rounds() {
        let mut rt = PythonRuntime::new().await.expect("spawn");
        rt.execute("import math").await.expect("r1");
        let round = rt.execute("print(math.pi)").await.expect("r2");
        assert!(round.stdout.contains("3.14"));
        rt.shutdown().await;
    }

    #[tokio::test]
    async fn context_loads_from_file() {
        let path = write_temp_context("the quick brown fox");
        let mut rt = PythonRuntime::spawn_with_context(&path)
            .await
            .expect("spawn");
        let round = rt
            .execute("print(context_meta()['chars'], peek(0, 5))")
            .await
            .expect("execute");
        assert!(round.stdout.contains("19"));
        assert!(round.stdout.contains("the q"));
        rt.shutdown().await;
    }

    #[tokio::test]
    async fn context_aliases_keep_common_content_name_bounded() {
        let path = write_temp_context("aleph-style");
        let mut rt = PythonRuntime::spawn_with_context(&path)
            .await
            .expect("spawn");
        let round = rt
            .execute("print(content == _context, 'context' in globals(), 'ctx' in globals())")
            .await
            .expect("execute");
        assert!(round.stdout.contains("True False False"));
        rt.shutdown().await;
    }

    #[tokio::test]
    async fn context_chunk_helpers_report_full_coverage() {
        let path = write_temp_context("abcdefghijklmnopqrstuvwxyz");
        let mut rt = PythonRuntime::spawn_with_context(&path)
            .await
            .expect("spawn");
        let round = rt
            .execute(
                "chunks = chunk_context(max_chars=10)\n\
                 coverage = chunk_coverage(chunks)\n\
                 print(len(chunks), coverage['covered_chars'], coverage['complete'])",
            )
            .await
            .expect("execute");
        assert!(round.stdout.contains("3 26 True"), "{}", round.stdout);
        rt.shutdown().await;
    }

    #[tokio::test]
    async fn bounded_input_helpers_work() {
        let path = write_temp_context("alpha\nbeta needle\ngamma needle\nomega");
        let mut rt = PythonRuntime::spawn_with_context(&path)
            .await
            .expect("spawn");
        let round = rt
            .execute(
                "meta = context_meta()\n\
                 hits = search('needle', max_hits=1)\n\
                 print(meta['chars'], meta['lines'])\n\
                 print(peek(6, 17))\n\
                 print(peek(1, 3, unit='lines'))\n\
                 print(len(hits), hits[0]['match'], hits[0]['start'])",
            )
            .await
            .expect("execute");
        let stdout = round.stdout.replace("\r\n", "\n");
        assert!(stdout.contains("36 4"), "{stdout}");
        assert!(stdout.contains("beta needle"), "{stdout}");
        assert!(stdout.contains("beta needle\ngamma needle"), "{stdout}");
        assert!(stdout.contains("1 needle 11"), "{stdout}");
        rt.shutdown().await;
    }

    #[tokio::test]
    async fn new_chunk_helper_reports_full_coverage() {
        let path = write_temp_context("abcdefghijklmnopqrstuvwxyz");
        let mut rt = PythonRuntime::spawn_with_context(&path)
            .await
            .expect("spawn");
        let round = rt
            .execute(
                "chunks = chunk(max_chars=10)\n\
                 coverage = chunk_coverage(chunks)\n\
                 print(len(chunks), coverage['input_chars'], coverage['covered_chars'], coverage['complete'])",
            )
            .await
            .expect("execute");
        assert!(round.stdout.contains("3 26 26 True"), "{}", round.stdout);
        rt.shutdown().await;
    }

    #[tokio::test]
    async fn finalize_helper_is_captured_directly() {
        let mut rt = PythonRuntime::new().await.expect("spawn");
        let round = rt
            .execute("finalize('computed answer', confidence='high')")
            .await
            .expect("execute");
        assert_eq!(round.final_value.as_deref(), Some("computed answer"));
        assert_eq!(
            round.final_json.as_ref().and_then(Value::as_str),
            Some("computed answer")
        );
        assert_eq!(
            round.final_confidence.as_ref().and_then(Value::as_str),
            Some("high")
        );
        rt.shutdown().await;
    }

    #[tokio::test]
    async fn finalize_preserves_json_values_for_handles() {
        let mut rt = PythonRuntime::new().await.expect("spawn");
        let round = rt
            .execute("finalize({'answer': 42, 'items': ['a', 'b']})")
            .await
            .expect("execute");

        assert_eq!(
            round.final_value.as_deref(),
            Some(r#"{"answer":42,"items":["a","b"]}"#)
        );
        assert_eq!(
            round.final_json,
            Some(serde_json::json!({"answer": 42, "items": ["a", "b"]}))
        );
        rt.shutdown().await;
    }

    #[tokio::test]
    async fn sub_query_accepts_timeout_keyword_for_agent_guesses() {
        let bridge = StubBridge::new();
        let mut rt = PythonRuntime::new().await.expect("spawn");
        let round = rt
            .run(
                "answer = sub_query('summarize', timeout_secs=2)\nprint(answer)",
                Some(&bridge),
            )
            .await
            .expect("execute");

        assert!(!round.has_error, "{}", round.stdout);
        assert!(
            round.stdout.contains("stub#0: summarize"),
            "{}",
            round.stdout
        );
        rt.shutdown().await;
    }

    #[tokio::test]
    async fn rlm_context_runtime_has_no_fixed_round_timeout() {
        let path = write_temp_context("long input");
        let rt = PythonRuntime::spawn_with_context(&path)
            .await
            .expect("spawn");
        assert!(
            rt.round_timeout().is_none(),
            "RLM context runs must not inherit the old 180s REPL round timeout"
        );
        rt.shutdown().await;
    }

    #[tokio::test]
    async fn inline_runtime_keeps_bounded_round_timeout() {
        let rt = PythonRuntime::new().await.expect("spawn");
        assert_eq!(rt.round_timeout(), Some(ROUND_TIMEOUT));
        rt.shutdown().await;
    }

    #[tokio::test]
    async fn legacy_final_is_captured() {
        let mut rt = PythonRuntime::new().await.expect("spawn");
        let round = rt
            .execute("FINAL('the answer is 42')")
            .await
            .expect("execute");
        assert_eq!(round.final_value.as_deref(), Some("the answer is 42"));
        rt.shutdown().await;
    }

    #[tokio::test]
    async fn legacy_final_var_is_captured() {
        let mut rt = PythonRuntime::new().await.expect("spawn");
        rt.execute("answer = 'computed'").await.expect("r1");
        let round = rt.execute("FINAL_VAR('answer')").await.expect("r2");
        assert_eq!(round.final_value.as_deref(), Some("computed"));
        rt.shutdown().await;
    }

    #[tokio::test]
    async fn errors_are_reported_without_killing_runtime() {
        let mut rt = PythonRuntime::new().await.expect("spawn");
        let r1 = rt.execute("raise ValueError('boom')").await.expect("r1");
        assert!(r1.has_error);
        assert!(r1.full_stdout.contains("boom") || r1.stdout.contains("boom"));
        // The runtime is still alive — next round should work.
        let r2 = rt.execute("print('still here')").await.expect("r2");
        assert!(r2.stdout.contains("still here"));
        rt.shutdown().await;
    }

    #[tokio::test]
    async fn rpc_dispatcher_round_trips_llm_query() {
        let bridge = StubBridge::new();
        let calls = Arc::clone(&bridge.calls);

        let mut rt = PythonRuntime::new().await.expect("spawn");
        let round = rt
            .run("print(llm_query('hello'))", Some(&bridge))
            .await
            .expect("execute");
        assert!(
            round.stdout.contains("stub#0: hello"),
            "stdout: {:?}",
            round.stdout
        );
        assert_eq!(round.rpc_count, 1);

        let recorded = calls.lock().await;
        assert_eq!(recorded.len(), 1);
        match &recorded[0] {
            RpcRequest::Llm { prompt, .. } => assert_eq!(prompt, "hello"),
            other => panic!("expected Llm request, got {other:?}"),
        }
        drop(recorded);
        rt.shutdown().await;
    }

    #[tokio::test]
    async fn rpc_dispatcher_round_trips_sub_query_alias() {
        let bridge = StubBridge::new();
        let calls = Arc::clone(&bridge.calls);

        let mut rt = PythonRuntime::new().await.expect("spawn");
        let round = rt
            .run("print(sub_query('hello from sub'))", Some(&bridge))
            .await
            .expect("execute");
        assert!(
            round.stdout.contains("stub#0: hello from sub"),
            "stdout: {:?}",
            round.stdout
        );
        assert_eq!(round.rpc_count, 1);

        let recorded = calls.lock().await;
        assert_eq!(recorded.len(), 1);
        match &recorded[0] {
            RpcRequest::Llm { prompt, .. } => assert_eq!(prompt, "hello from sub"),
            other => panic!("expected Llm request, got {other:?}"),
        }
        drop(recorded);
        rt.shutdown().await;
    }

    #[tokio::test]
    async fn rpc_dispatcher_round_trips_batch() {
        let bridge = StubBridge::new();
        let mut rt = PythonRuntime::new().await.expect("spawn");
        let round = rt
            .run(
                "outs = llm_query_batched(['a','b','c'], dependency_mode='independent', safety_note='same independent classification')\n\
                 print('|'.join(outs))",
                Some(&bridge),
            )
            .await
            .expect("execute");
        assert!(round.stdout.contains("stub#0.0: a"));
        assert!(round.stdout.contains("stub#0.1: b"));
        assert!(round.stdout.contains("stub#0.2: c"));
        assert_eq!(round.rpc_count, 1);
        rt.shutdown().await;
    }

    #[tokio::test]
    async fn batched_helpers_require_independence_declaration() {
        let bridge = StubBridge::new();
        let mut rt = PythonRuntime::new().await.expect("spawn");
        let round = rt
            .run(
                "outs = sub_query_batch('summarize', [{'text': 'a'}, {'text': 'b'}])\n\
                 print(outs[0])",
                Some(&bridge),
            )
            .await
            .expect("execute");

        assert!(
            round.stdout.contains("dependency_mode='independent'"),
            "{}",
            round.stdout
        );
        assert_eq!(round.rpc_count, 0);
        rt.shutdown().await;
    }

    #[tokio::test]
    async fn dependent_batch_mode_points_to_sequence_helper() {
        let bridge = StubBridge::new();
        let mut rt = PythonRuntime::new().await.expect("spawn");
        let round = rt
            .run(
                "outs = llm_query_batched(['migrate A', 'migrate B'], dependency_mode='sequential')\n\
                 print(outs[0])",
                Some(&bridge),
            )
            .await
            .expect("execute");

        assert!(
            round.stdout.contains("sub_query_sequence"),
            "{}",
            round.stdout
        );
        assert_eq!(round.rpc_count, 0);
        rt.shutdown().await;
    }

    #[tokio::test]
    async fn sub_query_sequence_feeds_prior_result_into_next_prompt() {
        let bridge = StubBridge::new();
        let calls = Arc::clone(&bridge.calls);

        let mut rt = PythonRuntime::new().await.expect("spawn");
        let round = rt
            .run(
                "outs = sub_query_sequence('process this step', [{'text': 'A'}, {'text': 'B'}])\n\
                 print(len(outs))",
                Some(&bridge),
            )
            .await
            .expect("execute");

        assert!(round.stdout.contains("2"), "{}", round.stdout);
        assert_eq!(round.rpc_count, 2);

        let recorded = calls.lock().await;
        assert_eq!(recorded.len(), 2);
        let second_prompt = match &recorded[1] {
            RpcRequest::Llm { prompt, .. } => prompt,
            other => panic!("expected second Llm request, got {other:?}"),
        };
        assert!(second_prompt.contains("--- dependency_state step 1/2 ---"));
        assert!(second_prompt.contains("stub#0: process this step"));
        drop(recorded);
        rt.shutdown().await;
    }

    #[tokio::test]
    async fn no_dispatcher_returns_unavailable_sentinel() {
        let mut rt = PythonRuntime::new().await.expect("spawn");
        let round = rt.execute("print(llm_query('hi'))").await.expect("execute");
        assert!(
            round.stdout.contains("[llm_query error:") || round.stdout.contains("no LLM bridge"),
            "stdout: {:?}",
            round.stdout
        );
        rt.shutdown().await;
    }

    #[test]
    fn truncate_keeps_short_unchanged() {
        assert_eq!(truncate_stdout("hello", 100), "hello");
    }

    #[test]
    fn truncate_clips_long() {
        let long = "a".repeat(10_000);
        let out = truncate_stdout(&long, 1024);
        assert!(out.len() < 1500);
        assert!(out.contains("truncated"));
    }

    #[test]
    fn truncate_cjk_output_respects_byte_limit() {
        // 3 bytes per char: the old `chars().take(limit - 80)` version
        // kept ~3x the byte cap for CJK output.
        let long = "汉".repeat(4_000); // 12_000 bytes
        let out = truncate_stdout(&long, 1024);
        assert!(
            out.len() <= 1024,
            "truncated CJK output should respect the byte limit, got {} bytes",
            out.len()
        );
        assert!(out.contains("truncated"));
        // Every char before the notice marker is a 3-byte 汉, so a body
        // length divisible by 3 means the cut landed on a char boundary.
        let body_end = out.find("\n\n[").expect("notice marker");
        assert_eq!(
            body_end % 3,
            0,
            "cut must land on a char boundary, body is {body_end} bytes"
        );
    }
}
